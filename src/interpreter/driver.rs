//! Connects structured interpreter requests to the interactive coding runtime.

use std::error::Error;
use std::fmt;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{
    AgentEnvironment, CodingAgent, CodingAgentError, CodingStepOutcome, UserShellInvocation,
};
use crate::semantic::action::{Action, Bash};
use crate::semantic::observation::Observation;
use crate::session::SessionError;

use super::activity::{AgentRun, run_with_agent_events};
use super::host::{DetachedHost, HostError, InterpreterHost};
use super::projection::*;
use super::{
    InterpreterCommand, InterpreterEvent, InterpreterOutcome, InterpreterRequest,
    ShellInput as UserShellCommand,
};
use crate::session::output::RecordedOutput;
use crate::session::transcript::{SessionInput, SessionTranscript, TranscriptEventId};
use crate::store::session::{
    ContentSessionStore, SessionSummary, resolve_session, short_session_id,
};

/// Selects the maximum number of model/tool steps for one user submission.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StepBudget {
    /// Allows the agent to continue until it finishes or is cancelled.
    #[default]
    Unlimited,
    /// Stops the agent after the specified number of model/tool steps.
    Limited(NonZeroUsize),
}

impl StepBudget {
    const fn maximum(self) -> Option<usize> {
        match self {
            Self::Unlimited => None,
            Self::Limited(limit) => Some(limit.get()),
        }
    }
}

/// Reports a failed interpreter operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpreterError {
    /// Wraps a coding-agent failure.
    Agent(CodingAgentError),
    /// Reports exhaustion of the configured model-step bound.
    StepLimit {
        /// Stores the configured maximum number of model/tool steps.
        limit: usize,
    },
    /// Reports failure while creating, validating, or restoring a session.
    Session(SessionError),
    /// Reports failure while starting or waiting for a human shell process.
    UserShell {
        /// Stores the process-boundary diagnostic.
        message: String,
    },
}

impl fmt::Display for InterpreterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(formatter),
            Self::StepLimit { limit } => {
                let noun = if *limit == 1 { "step" } else { "steps" };
                write!(formatter, "model step limit reached after {limit} {noun}")
            }
            Self::Session(error) => error.fmt(formatter),
            Self::UserShell { message } => formatter.write_str(message),
        }
    }
}

impl Error for InterpreterError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Agent(error) => Some(error),
            Self::StepLimit { limit: _limit } => None,
            Self::Session(error) => Some(error),
            Self::UserShell { message: _message } => None,
        }
    }
}

impl From<CodingAgentError> for InterpreterError {
    fn from(error: CodingAgentError) -> Self {
        Self::Agent(error)
    }
}

impl From<SessionError> for InterpreterError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl From<HostError> for InterpreterError {
    fn from(error: HostError) -> Self {
        Self::UserShell {
            message: error.to_string(),
        }
    }
}

/// Handles parsed input without depending on a terminal implementation.
pub trait InterpreterBackend {
    /// Processes one input and emits structured output in display order.
    ///
    /// # Errors
    ///
    /// Returns a backend error when model generation or capability execution
    /// cannot safely continue.
    fn submit(
        &mut self,
        input: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError>;

    /// Requests cooperative cancellation of the active model generation.
    fn cancel(&mut self);
}

type SessionFactory<M, T> = dyn FnMut() -> Result<CodingAgent<M, T>, String>;
static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

enum SessionStoreSelection {
    Active,
    Named(String),
}

/// Runs the terminal workflow against one stateful [`CodingAgent<M, T>`].
pub struct Interpreter<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    agent: CodingAgent<M, T>,
    step_budget: StepBudget,
    cancellation: Arc<AtomicBool>,
    log: SessionTranscript,
    session_factory: Option<Box<SessionFactory<M, T>>>,
    session_store: Option<ContentSessionStore>,
    pending_session_store: Option<PathBuf>,
    pending_session_name: Option<String>,
    host: Box<dyn InterpreterHost>,
}

impl<M, T> Interpreter<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    /// Creates a backend around one interactive coding-agent session.
    ///
    /// An unlimited budget lets the agent run until completion or cancellation.
    /// A limited budget bounds model/tool cycles for each user submission.
    #[must_use]
    pub fn new(agent: CodingAgent<M, T>, step_budget: StepBudget) -> Self {
        Self {
            agent,
            step_budget,
            cancellation: Arc::new(AtomicBool::new(false)),
            log: SessionTranscript::new(),
            session_factory: None,
            session_store: None,
            pending_session_store: None,
            pending_session_name: None,
            host: Box::new(DetachedHost),
        }
    }

    /// Supplies process and paging behavior owned by the enclosing interface.
    #[must_use]
    pub fn with_host(mut self, host: impl InterpreterHost + 'static) -> Self {
        self.host = Box::new(host);
        self
    }

    /// Creates a backend that can fork and switch named in-process sessions.
    #[must_use]
    pub fn with_session_factory(
        agent: CodingAgent<M, T>,
        step_budget: StepBudget,
        factory: impl FnMut() -> Result<CodingAgent<M, T>, String> + 'static,
    ) -> Self {
        let mut backend = Self::new(agent, step_budget);
        backend.session_factory = Some(Box::new(factory));
        backend
    }

    /// Loads the active append-only session from an explicit SQLite store.
    ///
    /// # Errors
    ///
    /// Returns a session error when the store cannot be read or restored.
    pub fn with_session_store(self, path: impl Into<PathBuf>) -> Result<Self, InterpreterError> {
        self.open_session_store(path.into(), SessionStoreSelection::Active)
    }

    /// Configures lazy persistence for a fresh named session.
    #[must_use]
    pub fn with_fresh_session_store(mut self, path: impl Into<PathBuf>) -> Self {
        self.configure_fresh_session_store(path.into(), None);
        self
    }

    pub(crate) fn with_fresh_named_session_store(
        mut self,
        path: impl Into<PathBuf>,
        name: String,
    ) -> Self {
        self.configure_fresh_session_store(path.into(), Some(name));
        self
    }

    fn configure_fresh_session_store(&mut self, path: PathBuf, name: Option<String>) {
        let session = fresh_session_name();
        self.log = SessionTranscript::new();
        self.log.branches.clear();
        self.log.branches.insert(session.clone(), None);
        self.log.active_branch = session;
        self.session_store = None;
        self.pending_session_store = Some(path);
        self.pending_session_name = name;
    }

    /// Opens a named session from an explicit SQLite store.
    ///
    /// # Errors
    ///
    /// Returns a session error when the store is invalid or the requested
    /// session does not exist in the current workspace.
    pub fn with_named_session_store(
        self,
        path: impl Into<PathBuf>,
        session: String,
    ) -> Result<Self, InterpreterError> {
        self.open_session_store(path.into(), SessionStoreSelection::Named(session))
    }

    fn open_session_store(
        mut self,
        path: PathBuf,
        selection: SessionStoreSelection,
    ) -> Result<Self, InterpreterError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            SessionError::new(format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ))
        })?;
        let (mut store, mut log) = match selection {
            SessionStoreSelection::Active => {
                ContentSessionStore::open(&path, self.agent.workspace_root())?
            }
            SessionStoreSelection::Named(session) => {
                if session.trim().is_empty() {
                    return Err(session_error("session id cannot be empty"));
                }
                if !path.exists() {
                    return Err(session_error(format!(
                        "session {session} does not exist in this workspace"
                    )));
                }
                ContentSessionStore::open_named(&path, self.agent.workspace_root(), &session)?
            }
        };
        if log.active_head().is_some() {
            restore_agent_from_log(&mut self.agent, &log, log.active_head())?;
        }
        let cursor = self.agent.session_event_cursor();
        let checkpoints = store.checkpoints(&log.active_branch)?;
        self.agent.apply_session_events(&checkpoints)?;
        self.agent.recover_interrupted_effects();
        let recovered = self.agent.session_events_since(cursor)?;
        if !recovered.is_empty() {
            log.append(SessionInput::Recovery, Vec::new(), recovered, None);
            store.persist(&log)?;
        }
        self.log = log;
        self.session_store = Some(store);
        self.pending_session_store = None;
        self.pending_session_name = None;
        Ok(self)
    }

    /// Returns the underlying agent for inspection and tests.
    #[must_use]
    pub const fn agent(&self) -> &CodingAgent<M, T> {
        &self.agent
    }

    /// Returns the selected names offered by interactive completion.
    #[must_use]
    pub fn skill_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for manifest in &self.agent.skill_catalog().effective {
            names.push(manifest.name.clone());
        }
        names
    }

    /// Returns a shareable cancellation flag for signal handlers.
    #[must_use]
    pub fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancellation)
    }

    /// Returns the next numbered turn from the canonical active branch.
    #[must_use]
    pub fn next_turn(&self) -> u64 {
        self.log.next_turn()
    }

    /// Returns the active named branch.
    #[must_use]
    pub fn session_name(&self) -> &str {
        &self.log.active_branch
    }

    pub(crate) fn session_display_name(&self) -> &str {
        if let Some(name) = self.pending_session_name.as_deref() {
            return name;
        }
        let Some(store) = self.session_store.as_ref() else {
            return &self.log.active_branch;
        };
        store
            .display_name(&self.log.active_branch)
            .unwrap_or(&self.log.active_branch)
    }

    fn text(
        &mut self,
        text: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        self.cancellation.store(false, Ordering::SeqCst);
        let cursor = self.agent.session_event_cursor();
        self.agent.abandon_turn()?;
        self.agent.submit_user(&text)?;
        self.attach_pending_session_store()?;
        let mut output = Vec::new();
        let maximum_steps = self.step_budget.maximum();
        let mut steps = 0_usize;
        loop {
            if maximum_steps == Some(steps) {
                self.agent.abandon_turn()?;
                self.record(cursor, SessionInput::Text(text), output)?;
                return Err(InterpreterError::StepLimit { limit: steps });
            }
            steps = steps.saturating_add(1);
            let paths = known_paths(&self.agent);
            let session = self.log.active_branch.clone();
            let store = &mut self.session_store;
            let AgentRun {
                result,
                streamed_text,
                deferred,
            } = run_with_agent_events(
                &mut self.agent,
                Arc::clone(&self.cancellation),
                paths,
                emit,
                &mut output,
                |event| match store {
                    Some(store) => Ok(store.checkpoint(&session, event)?),
                    None => Ok(()),
                },
                |agent, sink| agent.step_with_events(sink),
            );
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.render_deferred(deferred, emit, &mut output);
                    self.agent.abandon_turn()?;
                    self.record(cursor, SessionInput::Text(text), output)?;
                    return Err(error);
                }
            };
            self.render_deferred(deferred, emit, &mut output);
            match outcome {
                CodingStepOutcome::Continue {
                    tool_results: _tool_results,
                    tool_errors: _tool_errors,
                } => {}
                CodingStepOutcome::Finished { message_index } => {
                    let Some(message) = self.agent.assistant_text(message_index) else {
                        return Err(InterpreterError::Agent(CodingAgentError::Conversation(
                            crate::provider::conversation::ConversationError::EmptyAssistantMessage,
                        )));
                    };
                    if streamed_text.is_empty() {
                        emit_recorded(
                            RecordedOutput::AssistantText(message.to_owned()),
                            emit,
                            &mut output,
                        );
                    } else {
                        match message.strip_prefix(&streamed_text) {
                            Some("") => {}
                            Some(suffix) => {
                                emit_recorded(
                                    RecordedOutput::AssistantDelta(suffix.to_owned()),
                                    emit,
                                    &mut output,
                                );
                            }
                            None => {
                                emit_recorded(
                                    RecordedOutput::AssistantText(message.to_owned()),
                                    emit,
                                    &mut output,
                                );
                            }
                        }
                    }
                    self.record(cursor, SessionInput::Text(text), output)?;
                    return Ok(InterpreterOutcome::Continue);
                }
            }
        }
    }

    fn shell(
        &mut self,
        command: UserShellCommand,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match command {
            UserShellCommand::Inherited(invocation) => self.inherited_shell(invocation, emit),
            UserShellCommand::Captured(command) => self.captured_shell(command, emit),
        }
    }

    fn captured_shell(
        &mut self,
        command: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        self.cancellation.store(false, Ordering::SeqCst);
        let cursor = self.agent.session_event_cursor();
        self.attach_pending_session_store()?;
        let mut output = Vec::new();
        let paths = known_paths(&self.agent);
        let action = Action::Bash(Bash {
            command: command.clone(),
            timeout_millis: None,
        });
        let session = self.log.active_branch.clone();
        let store = &mut self.session_store;
        let AgentRun {
            result,
            streamed_text: _streamed_text,
            deferred,
        } = run_with_agent_events(
            &mut self.agent,
            Arc::clone(&self.cancellation),
            paths,
            emit,
            &mut output,
            |event| match store {
                Some(store) => Ok(store.checkpoint(&session, event)?),
                None => Ok(()),
            },
            move |agent, sink| agent.execute_user_action(action, sink),
        );
        result?;
        self.render_deferred(deferred, emit, &mut output);
        self.record(
            cursor,
            SessionInput::Shell(UserShellCommand::Captured(command)),
            output,
        )?;
        Ok(InterpreterOutcome::Continue)
    }

    fn inherited_shell(
        &mut self,
        invocation: UserShellInvocation,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let cursor = self.agent.session_event_cursor();
        let shell = self.host.shell_program();
        let display = match &invocation {
            UserShellInvocation::Interactive => shell.display().to_string(),
            UserShellInvocation::Command(command) => command.clone(),
        };
        let mut output = Vec::new();
        emit_recorded(RecordedOutput::ShellCommand(display), emit, &mut output);
        let status = self
            .host
            .run_shell(&invocation, self.agent.workspace_root())?;
        self.agent
            .record_user_shell(invocation.clone(), shell, status.exit_code())?;
        if let Some(status) = status.failure_message("shell") {
            emit_recorded(RecordedOutput::Status(status), emit, &mut output);
        }
        self.record(
            cursor,
            SessionInput::Shell(UserShellCommand::Inherited(invocation)),
            output,
        )?;
        Ok(InterpreterOutcome::Continue)
    }

    fn diff(
        &mut self,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let cursor = self.agent.session_event_cursor();
        let mut output = Vec::new();
        if self.host.can_show_workspace_diff() {
            emit_recorded(
                RecordedOutput::ShellCommand("git diff --".to_owned()),
                emit,
                &mut output,
            );
            let status = self.host.show_workspace_diff(self.agent.workspace_root())?;
            if let Some(status) = status.failure_message("git diff") {
                emit_recorded(RecordedOutput::Status(status), emit, &mut output);
            }
            self.record_transient(cursor, SessionInput::Diff, output)?;
            return Ok(InterpreterOutcome::Continue);
        }
        let paths = known_paths(&self.agent);
        let action = Action::Bash(Bash {
            command: "git diff --no-ext-diff --".to_owned(),
            timeout_millis: None,
        });
        let AgentRun {
            result,
            streamed_text: _streamed_text,
            deferred,
        } = run_with_agent_events(
            &mut self.agent,
            Arc::clone(&self.cancellation),
            paths,
            emit,
            &mut output,
            |_event| Ok(()),
            move |agent, sink| agent.execute_transient_action(action, sink),
        );
        result?;
        self.render_deferred(deferred, emit, &mut output);
        self.record_transient(cursor, SessionInput::Diff, output)?;
        Ok(InterpreterOutcome::Continue)
    }

    fn command(
        &mut self,
        command: InterpreterCommand,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match command {
            InterpreterCommand::History => {
                let history = self.render_history();
                if !self.host.page(&history)? {
                    emit(InterpreterEvent::Notice(history));
                }
            }
            InterpreterCommand::Show(number) => self.show(number, emit),
            InterpreterCommand::Output(number) => self.output(number, emit)?,
            InterpreterCommand::Context => {
                let preview = self.agent.preview_model_invocation()?;
                let context = render_context(&preview)?;
                if !self.host.page(&context)? {
                    emit(InterpreterEvent::Notice(context));
                }
            }
            InterpreterCommand::Skills => emit(InterpreterEvent::Notice(self.render_skills())),
            InterpreterCommand::Request(turn) => self.request(turn, emit)?,
            InterpreterCommand::RequestDiff { before, after } => {
                self.request_diff(before, after, emit)?;
            }
            InterpreterCommand::Diff => return self.diff(emit),
            InterpreterCommand::Fork(number) => return self.fork(number, emit),
            InterpreterCommand::Sessions => {
                self.attach_pending_session_store()?;
                emit(InterpreterEvent::Notice(self.render_sessions()?));
            }
            InterpreterCommand::Switch(session) => return self.switch(session, emit),
        }
        Ok(InterpreterOutcome::Continue)
    }
    fn render_skills(&self) -> String {
        let catalog = self.agent.skill_catalog();
        let mut rendered = String::new();
        rendered.push_str("Available skills:\n");
        if catalog.effective.is_empty() {
            rendered.push_str("  (none)\n");
        }
        for manifest in &catalog.effective {
            let scope = match manifest.scope {
                crate::skill::SkillScope::Explicit => "explicit",
                crate::skill::SkillScope::Project => "project",
                crate::skill::SkillScope::Global => "global",
            };
            rendered.push_str("  $");
            rendered.push_str(&manifest.name);
            rendered.push_str(&format!(
                " [{scope}] {}\n    {}\n",
                manifest.description,
                manifest.discovered_path.display()
            ));
        }
        rendered.push_str("Active skills:\n");
        let active = self.agent.active_skills();
        if active.is_empty() {
            rendered.push_str("  (none)\n");
        }
        for manifest in active {
            rendered.push_str(&format!(
                "  {} {}\n",
                manifest.name,
                manifest.digest.as_str()
            ));
        }
        if !catalog.shadowed.is_empty() {
            rendered.push_str("Shadowed skills:\n");
            for shadowed in &catalog.shadowed {
                rendered.push_str(&format!(
                    "  {}: {} shadows {}\n",
                    shadowed.name,
                    shadowed.selected.display(),
                    shadowed.shadowed.display()
                ));
            }
        }
        if !catalog.diagnostics.is_empty() {
            rendered.push_str("Diagnostics:\n");
            for diagnostic in &catalog.diagnostics {
                let severity = match diagnostic.severity {
                    crate::skill::SkillDiagnosticSeverity::Warning => "warning",
                    crate::skill::SkillDiagnosticSeverity::Error => "error",
                };
                rendered.push_str(&format!(
                    "  {severity} [{}] {}",
                    diagnostic.code, diagnostic.message
                ));
                if let Some(path) = &diagnostic.path {
                    rendered.push_str(&format!(" ({})", path.display()));
                }
                rendered.push('\n');
            }
        }
        rendered
    }

    fn request(
        &mut self,
        turn: Option<u64>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let invocation = match turn {
            Some(turn) => {
                let mut selected = None;
                for invocation in self.agent.model_invocations().iter().rev() {
                    if invocation.turn == turn as usize {
                        selected = Some(invocation);
                        break;
                    }
                }
                selected
            }
            None => self.agent.model_invocations().last(),
        };
        let Some(invocation) = invocation else {
            let message = match turn {
                Some(turn) => format!("turn {turn} has no model request"),
                None => "no model request has been sent".to_owned(),
            };
            emit(InterpreterEvent::Error(message));
            return Ok(());
        };
        let rendered = render_request(invocation)?;
        if !self.host.page(&rendered)? {
            emit(InterpreterEvent::Notice(rendered));
        }
        Ok(())
    }

    fn request_diff(
        &mut self,
        before: u64,
        after: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let mut before_invocation = None;
        let mut after_invocation = None;
        for invocation in self.agent.model_invocations().iter().rev() {
            if before_invocation.is_none() && invocation.turn == before as usize {
                before_invocation = Some(invocation);
            }
            if after_invocation.is_none() && invocation.turn == after as usize {
                after_invocation = Some(invocation);
            }
        }
        let Some(before_invocation) = before_invocation else {
            emit(InterpreterEvent::Error(format!(
                "turn {before} has no model request"
            )));
            return Ok(());
        };
        let Some(after_invocation) = after_invocation else {
            emit(InterpreterEvent::Error(format!(
                "turn {after} has no model request"
            )));
            return Ok(());
        };
        let rendered = render_request_diff(before_invocation, after_invocation)?;
        if !self.host.page(&rendered)? {
            emit(InterpreterEvent::Notice(rendered));
        }
        Ok(())
    }

    fn render_history(&self) -> String {
        let mut history = String::new();
        for event in self.log.active_events() {
            let Some(turn) = event.turn else {
                continue;
            };
            history.push_str(&format!("{turn}  {}\n", event.input.display()));
        }
        let history = history.trim_end();
        if history.is_empty() {
            "no submitted turns".to_owned()
        } else {
            history.to_owned()
        }
    }

    fn show(&self, number: u64, emit: &mut dyn FnMut(InterpreterEvent)) {
        let Some(id) = self.log.event_at_active_turn(number) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return;
        };
        let Some(event) = self.log.event(id) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return;
        };
        let Some(turn) = event.turn else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return;
        };
        emit(InterpreterEvent::Notice(format!(
            "{turn} │ {}",
            event.input.display()
        )));
        for output in &event.output {
            emit(output.clone().into());
        }
    }

    fn output(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(id) = self.log.event_at_active_turn(number) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let Some(event) = self.log.event(id) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let commands = session_command_observations(event);
        if commands.is_empty() {
            emit(InterpreterEvent::Notice(format!(
                "turn {number} has no captured command output"
            )));
            return Ok(());
        }
        let mut rendered = String::new();
        for (index, command) in commands.iter().enumerate() {
            if index != 0 {
                rendered.push_str("\n\n");
            }
            rendered.push_str(&format!("$ {}\n", command.command));
            rendered.push_str(&format_command_status(command));
            rendered.push_str("\n\nstdout:\n");
            if command.stdout.is_empty() {
                rendered.push_str("<empty>");
            } else {
                rendered.push_str(command.stdout.trim_end());
            }
            if command.stdout_truncated {
                rendered.push_str("\n[stdout capture truncated]");
            }
            rendered.push_str("\n\nstderr:\n");
            if command.stderr.is_empty() {
                rendered.push_str("<empty>");
            } else {
                rendered.push_str(command.stderr.trim_end());
            }
            if command.stderr_truncated {
                rendered.push_str("\n[stderr capture truncated]");
            }
        }
        if !self.host.page(&rendered)? {
            emit(InterpreterEvent::Notice(rendered));
        }
        Ok(())
    }

    fn render_sessions(&self) -> Result<String, InterpreterError> {
        let Some(store) = self.session_store.as_ref() else {
            return Ok(self.render_branch_names());
        };
        let summaries = store.summaries(&self.log)?;
        let mut rendered = String::new();
        for summary in summaries {
            rendered.push_str(&render_session_summary(
                &summary,
                summary.id == self.log.active_branch,
            ));
            rendered.push('\n');
        }
        Ok(rendered.trim_end().to_owned())
    }

    fn render_branch_names(&self) -> String {
        let mut rendered = String::new();
        for name in self.log.branches.keys() {
            rendered.push_str(name);
            if name == &self.log.active_branch {
                rendered.push_str(" (current)");
            }
            rendered.push('\n');
        }
        rendered.trim_end().to_owned()
    }

    fn render_deferred(
        &self,
        observations: Vec<Observation>,
        emit: &mut dyn FnMut(InterpreterEvent),
        output: &mut Vec<RecordedOutput>,
    ) {
        for observation in observations {
            let event = render_observation(&observation, &known_paths(&self.agent));
            if let Some(event) = event {
                emit_recorded(event, emit, output);
            }
        }
    }

    fn record(
        &mut self,
        cursor: usize,
        input: SessionInput,
        output: Vec<RecordedOutput>,
    ) -> Result<(), InterpreterError> {
        self.attach_pending_session_store()?;
        let turn = self.log.next_turn();
        let events = self.agent.session_events_since(cursor)?;
        self.log.append(input, output, events, Some(turn));
        self.persist_sessions()
    }

    fn record_transient(
        &mut self,
        cursor: usize,
        input: SessionInput,
        output: Vec<RecordedOutput>,
    ) -> Result<(), InterpreterError> {
        self.attach_pending_session_store()?;
        let events = self.agent.session_events_since(cursor)?;
        self.log.append(input, output, events, None);
        self.persist_sessions()
    }

    fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let Some(head) = self.log.event_at_active_turn(number) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(InterpreterOutcome::Continue);
        };
        let name = self.next_fork_name(number);
        let mut agent = self.new_session_agent()?;
        restore_agent_from_log(&mut agent, &self.log, Some(head))?;
        self.agent = agent;
        self.log.branches.insert(name.clone(), Some(head));
        self.log.active_branch = name.clone();
        emit(InterpreterEvent::Notice(format!(
            "forked context from turn {number} as {name} · workspace shared"
        )));
        self.persist_sessions()?;
        Ok(InterpreterOutcome::SessionChanged(name))
    }

    fn switch(
        &mut self,
        session: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        if session == self.log.active_branch {
            emit(InterpreterEvent::Notice(format!(
                "{} is already current",
                self.session_display_name()
            )));
            return Ok(InterpreterOutcome::Continue);
        }
        self.attach_pending_session_store()?;
        let session = match self.resolve_session_selector(&session) {
            Ok(session) => session,
            Err(error) => {
                emit(InterpreterEvent::Error(error.to_string()));
                return Ok(InterpreterOutcome::Continue);
            }
        };
        if session == self.log.active_branch {
            emit(InterpreterEvent::Notice(format!(
                "{} is already current",
                self.session_display_name()
            )));
            return Ok(InterpreterOutcome::Continue);
        }
        self.load_full_session_log(session.clone())?;
        let Some(head) = self.log.branches.get(&session).copied() else {
            emit(InterpreterEvent::Error(format!(
                "session {session} does not exist"
            )));
            return Ok(InterpreterOutcome::Continue);
        };
        let mut agent = self.new_session_agent()?;
        restore_agent_from_log(&mut agent, &self.log, head)?;
        self.agent = agent;
        self.log.active_branch = session.clone();
        emit(InterpreterEvent::Notice(format!(
            "switched to {} · workspace shared",
            self.session_display_name()
        )));
        self.persist_sessions()?;
        Ok(InterpreterOutcome::SessionChanged(session))
    }

    fn resolve_session_selector(&self, query: &str) -> Result<String, InterpreterError> {
        let Some(store) = self.session_store.as_ref() else {
            if self.log.branches.contains_key(query) {
                return Ok(query.to_owned());
            }
            return Err(session_error(format!("session {query} does not exist")));
        };
        let summaries = store.summaries(&self.log)?;
        let summary = resolve_session(&summaries, query)?;
        Ok(summary.id.clone())
    }

    fn load_full_session_log(&mut self, active_branch: String) -> Result<(), InterpreterError> {
        let Some(store) = self.session_store.as_mut() else {
            return Ok(());
        };
        if store.fully_loaded() {
            return Ok(());
        }
        self.log = store.load_full_log(active_branch)?;
        Ok(())
    }

    fn attach_pending_session_store(&mut self) -> Result<(), InterpreterError> {
        let Some(path) = self.pending_session_store.as_ref() else {
            return Ok(());
        };
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            SessionError::new(format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ))
        })?;
        let session = self.log.active_branch.clone();
        let (store, log) = ContentSessionStore::open_fresh_named(
            path,
            self.agent.workspace_root(),
            &session,
            self.pending_session_name.as_deref(),
        )?;
        self.log = log;
        self.session_store = Some(store);
        self.pending_session_store = None;
        Ok(())
    }

    fn new_session_agent(&mut self) -> Result<CodingAgent<M, T>, InterpreterError> {
        let Some(factory) = self.session_factory.as_mut() else {
            return Err(SessionError::new("session forking requires a session factory").into());
        };
        factory().map_err(|message| SessionError::new(message).into())
    }

    fn next_fork_name(&self, number: u64) -> String {
        let base = format!("fork-{number}");
        if !self.log.branches.contains_key(&base) {
            return base;
        }
        let mut suffix = 2_u64;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !self.log.branches.contains_key(&candidate) {
                return candidate;
            }
            suffix = suffix.saturating_add(1);
        }
    }

    fn persist_sessions(&mut self) -> Result<(), InterpreterError> {
        let Some(store) = &mut self.session_store else {
            return Ok(());
        };
        Ok(store.persist(&self.log)?)
    }
}

impl<M, T> InterpreterBackend for Interpreter<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    fn submit(
        &mut self,
        input: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match input {
            InterpreterRequest::Text(text) => self.text(text, emit),
            InterpreterRequest::Shell(command) => self.shell(command, emit),
            InterpreterRequest::Command(command) => self.command(command, emit),
        }
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::SeqCst);
    }
}

fn restore_agent_from_log<M, T>(
    agent: &mut CodingAgent<M, T>,
    log: &SessionTranscript,
    head: Option<TranscriptEventId>,
) -> Result<(), InterpreterError>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    let lineage = log.lineage(head);
    for id in lineage {
        let Some(event) = log.event(id) else {
            return Err(session_error("session lineage references a missing event"));
        };
        agent.apply_session_events(&event.agent_events)?;
    }
    Ok(())
}

pub(super) fn emit_recorded(
    output: RecordedOutput,
    emit: &mut dyn FnMut(InterpreterEvent),
    recorded: &mut Vec<RecordedOutput>,
) {
    recorded.push(output.clone());
    emit(output.into());
}

fn fresh_session_name() -> String {
    let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos(),
        Err(_error) => 0,
    };
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = blake3::hash(identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
}

fn render_session_summary(summary: &SessionSummary, current: bool) -> String {
    let mut rendered = match &summary.name {
        Some(name) => format!("{name} ({})", short_session_id(&summary.id)),
        None => summary.id.clone(),
    };
    if current {
        rendered.push_str(" (current)");
    }
    if let Some(preview) = &summary.preview {
        rendered.push_str(" — ");
        rendered.push_str(preview);
    }
    rendered
}

fn session_error(message: impl Into<String>) -> InterpreterError {
    SessionError::new(message).into()
}
