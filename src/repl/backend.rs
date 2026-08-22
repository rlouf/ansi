//! Connects structured REPL input to the interactive coding runtime.

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{
    AgentEnvironment, CodingAgent, CodingAgentError, CodingStepOutcome, UserShellInvocation,
};
use crate::semantic::action::{Action, Bash};
use crate::semantic::observation::Observation;

use super::activity::{AgentRun, run_with_agent_events};
use super::log::{SessionEventId, SessionInput, SessionLog};
use super::render::*;
use super::{MagicCommand, ReplInput, ReplOutput, UserShellCommand};
use crate::store::session::{
    ContentSessionStore, SessionSummary, resolve_session, short_session_id,
};

/// Reports whether the host should continue reading prompts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendAction {
    /// Keeps the current REPL session active.
    Continue,
    /// Stops the current REPL session cleanly.
    Quit,
    /// Reports that a magic command selected another named session.
    SessionChanged(String),
}

/// Selects the maximum number of model/tool steps for one user submission.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModelStepBudget {
    /// Allows the agent to continue until it finishes or is cancelled.
    #[default]
    Unlimited,
    /// Stops the agent after the specified number of model/tool steps.
    Limited(NonZeroUsize),
}

impl ModelStepBudget {
    const fn maximum(self) -> Option<usize> {
        match self {
            Self::Unlimited => None,
            Self::Limited(limit) => Some(limit.get()),
        }
    }
}

/// Reports a failed REPL runtime operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplBackendError {
    /// Wraps a coding-agent failure.
    Agent(CodingAgentError),
    /// Reports exhaustion of the configured model-step bound.
    StepLimit {
        /// Stores the configured maximum number of model/tool steps.
        limit: usize,
    },
    /// Reports failure while creating, validating, or restoring a session.
    Session {
        /// Stores a bounded session-management diagnostic.
        message: String,
    },
    /// Reports failure while starting or waiting for a human shell process.
    UserShell {
        /// Stores the process-boundary diagnostic.
        message: String,
    },
}

impl fmt::Display for ReplBackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(formatter),
            Self::StepLimit { limit } => {
                let noun = if *limit == 1 { "step" } else { "steps" };
                write!(formatter, "model step limit reached after {limit} {noun}")
            }
            Self::Session { message } => formatter.write_str(message),
            Self::UserShell { message } => formatter.write_str(message),
        }
    }
}

impl Error for ReplBackendError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Agent(error) => Some(error),
            Self::StepLimit { limit: _limit } => None,
            Self::Session { message: _message } => None,
            Self::UserShell { message: _message } => None,
        }
    }
}

impl From<CodingAgentError> for ReplBackendError {
    fn from(error: CodingAgentError) -> Self {
        Self::Agent(error)
    }
}

/// Handles parsed input without depending on a terminal implementation.
pub trait ReplBackend {
    /// Processes one input and emits structured output in display order.
    ///
    /// # Errors
    ///
    /// Returns a backend error when model generation or capability execution
    /// cannot safely continue.
    fn submit(
        &mut self,
        input: ReplInput,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError>;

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
pub struct AnsiAgentBackend<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    agent: CodingAgent<M, T>,
    step_budget: ModelStepBudget,
    cancellation: Arc<AtomicBool>,
    log: SessionLog,
    session_factory: Option<Box<SessionFactory<M, T>>>,
    session_store: Option<ContentSessionStore>,
    pending_session_store: Option<PathBuf>,
    pending_session_name: Option<String>,
}

impl<M, T> AnsiAgentBackend<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    /// Creates a backend around one interactive coding-agent session.
    ///
    /// An unlimited budget lets the agent run until completion or cancellation.
    /// A limited budget bounds model/tool cycles for each user submission.
    #[must_use]
    pub fn new(agent: CodingAgent<M, T>, step_budget: ModelStepBudget) -> Self {
        Self {
            agent,
            step_budget,
            cancellation: Arc::new(AtomicBool::new(false)),
            log: SessionLog::new(),
            session_factory: None,
            session_store: None,
            pending_session_store: None,
            pending_session_name: None,
        }
    }

    /// Creates a backend that can fork and switch named in-process sessions.
    #[must_use]
    pub fn with_session_factory(
        agent: CodingAgent<M, T>,
        step_budget: ModelStepBudget,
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
    pub fn with_session_store(self, path: impl Into<PathBuf>) -> Result<Self, ReplBackendError> {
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
        self.log = SessionLog::new();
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
    ) -> Result<Self, ReplBackendError> {
        self.open_session_store(path.into(), SessionStoreSelection::Named(session))
    }

    fn open_session_store(
        mut self,
        path: PathBuf,
        selection: SessionStoreSelection,
    ) -> Result<Self, ReplBackendError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| ReplBackendError::Session {
            message: format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ),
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
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        self.cancellation.store(false, Ordering::SeqCst);
        let cursor = self.agent.session_event_cursor();
        self.agent.submit_user(&text)?;
        self.attach_pending_session_store()?;
        let mut output = Vec::new();
        let maximum_steps = self.step_budget.maximum();
        let mut steps = 0_usize;
        loop {
            if maximum_steps == Some(steps) {
                self.agent.abandon_turn()?;
                self.record(cursor, SessionInput::Text(text), output)?;
                return Err(ReplBackendError::StepLimit { limit: steps });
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
                    Some(store) => store.checkpoint(&session, event),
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
                        return Err(ReplBackendError::Agent(CodingAgentError::Conversation(
                            crate::provider::conversation::ConversationError::EmptyAssistantMessage,
                        )));
                    };
                    if streamed_text.is_empty() {
                        emit_recorded(
                            ReplOutput::AssistantText(message.to_owned()),
                            emit,
                            &mut output,
                        );
                    } else {
                        match message.strip_prefix(&streamed_text) {
                            Some("") => {}
                            Some(suffix) => {
                                emit_recorded(
                                    ReplOutput::AssistantDelta(suffix.to_owned()),
                                    emit,
                                    &mut output,
                                );
                            }
                            None => {
                                emit_recorded(
                                    ReplOutput::AssistantText(message.to_owned()),
                                    emit,
                                    &mut output,
                                );
                            }
                        }
                    }
                    self.record(cursor, SessionInput::Text(text), output)?;
                    return Ok(BackendAction::Continue);
                }
            }
        }
    }

    fn shell(
        &mut self,
        command: UserShellCommand,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        match command {
            UserShellCommand::Inherited(invocation) => self.inherited_shell(invocation, emit),
            UserShellCommand::Captured(command) => self.captured_shell(command, emit),
        }
    }

    fn captured_shell(
        &mut self,
        command: String,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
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
                Some(store) => store.checkpoint(&session, event),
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
        Ok(BackendAction::Continue)
    }

    fn inherited_shell(
        &mut self,
        invocation: UserShellInvocation,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        require_interactive_terminal(
            "`!` requires an interactive terminal; use `!!command` to capture output",
        )?;
        let cursor = self.agent.session_event_cursor();
        let shell = configured_shell();
        let display = match &invocation {
            UserShellInvocation::Interactive => shell.display().to_string(),
            UserShellInvocation::Command(command) => command.clone(),
        };
        let mut output = Vec::new();
        emit_recorded(ReplOutput::ShellCommand(display), emit, &mut output);
        let mut process = Command::new(&shell);
        match &invocation {
            UserShellInvocation::Interactive => {}
            UserShellInvocation::Command(command) => {
                process.arg("-ic").arg(command);
            }
        }
        let status = run_inherited_process(
            process,
            self.agent.workspace_root(),
            "start configured shell",
        )?;
        self.agent
            .record_user_shell(invocation.clone(), shell, status.code())?;
        if let Some(status) = failed_process_status("shell", status) {
            emit_recorded(ReplOutput::Status(status), emit, &mut output);
        }
        self.record(
            cursor,
            SessionInput::Shell(UserShellCommand::Inherited(invocation)),
            output,
        )?;
        Ok(BackendAction::Continue)
    }

    fn diff(
        &mut self,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        let cursor = self.agent.session_event_cursor();
        let mut output = Vec::new();
        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            emit_recorded(
                ReplOutput::ShellCommand("git diff --".to_owned()),
                emit,
                &mut output,
            );
            let mut process = Command::new("git");
            process.args(["diff", "--"]);
            let status =
                run_inherited_process(process, self.agent.workspace_root(), "start git diff")?;
            if let Some(status) = failed_process_status("git diff", status) {
                emit_recorded(ReplOutput::Status(status), emit, &mut output);
            }
            self.record_transient(cursor, SessionInput::Diff, output)?;
            return Ok(BackendAction::Continue);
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
        Ok(BackendAction::Continue)
    }

    fn magic(
        &mut self,
        command: MagicCommand,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        match command {
            MagicCommand::Help => emit(ReplOutput::Notice(
                "!command (interactive) · !!command (captured) · ! (subshell)\n%help %history %show N %output N %fork N %sessions %switch NAME_OR_ID %context %skills %request [N] %request diff A B %diff %quit".to_owned(),
            )),
            MagicCommand::History => {
                let history = self.render_history();
                if !page_text(&history)? {
                    emit(ReplOutput::Notice(history));
                }
            }
            MagicCommand::Show(number) => self.show(number, emit),
            MagicCommand::Output(number) => self.output(number, emit)?,
            MagicCommand::Context => {
                let preview = self.agent.preview_model_invocation()?;
                let context = render_context(&preview)?;
                if !page_text(&context)? {
                    emit(ReplOutput::Notice(context));
                }
            }
            MagicCommand::Skills => emit(ReplOutput::Notice(self.render_skills())),
            MagicCommand::Request(turn) => self.request(turn, emit)?,
            MagicCommand::RequestDiff { before, after } => {
                self.request_diff(before, after, emit)?;
            }
            MagicCommand::Diff => return self.diff(emit),
            MagicCommand::Quit => return Ok(BackendAction::Quit),
            MagicCommand::Fork(number) => return self.fork(number, emit),
            MagicCommand::Sessions => {
                self.attach_pending_session_store()?;
                emit(ReplOutput::Notice(self.render_sessions()?));
            }
            MagicCommand::Switch(session) => return self.switch(session, emit),
        }
        Ok(BackendAction::Continue)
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
        &self,
        turn: Option<u64>,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<(), ReplBackendError> {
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
            emit(ReplOutput::Error(message));
            return Ok(());
        };
        let rendered = render_request(invocation)?;
        if !page_text(&rendered)? {
            emit(ReplOutput::Notice(rendered));
        }
        Ok(())
    }

    fn request_diff(
        &self,
        before: u64,
        after: u64,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<(), ReplBackendError> {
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
            emit(ReplOutput::Error(format!(
                "turn {before} has no model request"
            )));
            return Ok(());
        };
        let Some(after_invocation) = after_invocation else {
            emit(ReplOutput::Error(format!(
                "turn {after} has no model request"
            )));
            return Ok(());
        };
        let rendered = render_request_diff(before_invocation, after_invocation)?;
        if !page_text(&rendered)? {
            emit(ReplOutput::Notice(rendered));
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

    fn show(&self, number: u64, emit: &mut dyn FnMut(ReplOutput)) {
        let Some(id) = self.log.event_at_active_turn(number) else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return;
        };
        let Some(event) = self.log.event(id) else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return;
        };
        let Some(turn) = event.turn else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return;
        };
        emit(ReplOutput::Notice(format!(
            "{turn} │ {}",
            event.input.display()
        )));
        for output in &event.output {
            emit(output.clone());
        }
    }

    fn output(
        &self,
        number: u64,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<(), ReplBackendError> {
        let Some(id) = self.log.event_at_active_turn(number) else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return Ok(());
        };
        let Some(event) = self.log.event(id) else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return Ok(());
        };
        let commands = session_command_observations(event);
        if commands.is_empty() {
            emit(ReplOutput::Notice(format!(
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
        if !page_text(&rendered)? {
            emit(ReplOutput::Notice(rendered));
        }
        Ok(())
    }

    fn render_sessions(&self) -> Result<String, ReplBackendError> {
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
        emit: &mut dyn FnMut(ReplOutput),
        output: &mut Vec<ReplOutput>,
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
        output: Vec<ReplOutput>,
    ) -> Result<(), ReplBackendError> {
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
        output: Vec<ReplOutput>,
    ) -> Result<(), ReplBackendError> {
        self.attach_pending_session_store()?;
        let events = self.agent.session_events_since(cursor)?;
        self.log.append(input, output, events, None);
        self.persist_sessions()
    }

    fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        let Some(head) = self.log.event_at_active_turn(number) else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return Ok(BackendAction::Continue);
        };
        let name = self.next_fork_name(number);
        let mut agent = self.new_session_agent()?;
        restore_agent_from_log(&mut agent, &self.log, Some(head))?;
        self.agent = agent;
        self.log.branches.insert(name.clone(), Some(head));
        self.log.active_branch = name.clone();
        emit(ReplOutput::Notice(format!(
            "forked context from turn {number} as {name} · workspace shared"
        )));
        self.persist_sessions()?;
        Ok(BackendAction::SessionChanged(name))
    }

    fn switch(
        &mut self,
        session: String,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        if session == self.log.active_branch {
            emit(ReplOutput::Notice(format!(
                "{} is already current",
                self.session_display_name()
            )));
            return Ok(BackendAction::Continue);
        }
        self.attach_pending_session_store()?;
        let session = match self.resolve_session_selector(&session) {
            Ok(session) => session,
            Err(error) => {
                emit(ReplOutput::Error(error.to_string()));
                return Ok(BackendAction::Continue);
            }
        };
        if session == self.log.active_branch {
            emit(ReplOutput::Notice(format!(
                "{} is already current",
                self.session_display_name()
            )));
            return Ok(BackendAction::Continue);
        }
        self.load_full_session_log(session.clone())?;
        let Some(head) = self.log.branches.get(&session).copied() else {
            emit(ReplOutput::Error(format!(
                "session {session} does not exist"
            )));
            return Ok(BackendAction::Continue);
        };
        let mut agent = self.new_session_agent()?;
        restore_agent_from_log(&mut agent, &self.log, head)?;
        self.agent = agent;
        self.log.active_branch = session.clone();
        emit(ReplOutput::Notice(format!(
            "switched to {} · workspace shared",
            self.session_display_name()
        )));
        self.persist_sessions()?;
        Ok(BackendAction::SessionChanged(session))
    }

    fn resolve_session_selector(&self, query: &str) -> Result<String, ReplBackendError> {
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

    fn load_full_session_log(&mut self, active_branch: String) -> Result<(), ReplBackendError> {
        let Some(store) = self.session_store.as_mut() else {
            return Ok(());
        };
        if store.fully_loaded() {
            return Ok(());
        }
        self.log = store.load_full_log(active_branch)?;
        Ok(())
    }

    fn attach_pending_session_store(&mut self) -> Result<(), ReplBackendError> {
        let Some(path) = self.pending_session_store.as_ref() else {
            return Ok(());
        };
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| ReplBackendError::Session {
            message: format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ),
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

    fn new_session_agent(&mut self) -> Result<CodingAgent<M, T>, ReplBackendError> {
        let Some(factory) = self.session_factory.as_mut() else {
            return Err(ReplBackendError::Session {
                message: "session forking requires a session factory".to_owned(),
            });
        };
        factory().map_err(|message| ReplBackendError::Session { message })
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

    fn persist_sessions(&mut self) -> Result<(), ReplBackendError> {
        let Some(store) = &mut self.session_store else {
            return Ok(());
        };
        store.persist(&self.log)
    }
}

impl<M, T> ReplBackend for AnsiAgentBackend<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    fn submit(
        &mut self,
        input: ReplInput,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        match input {
            ReplInput::Text(text) => self.text(text, emit),
            ReplInput::Shell(command) => self.shell(command, emit),
            ReplInput::Magic(command) => self.magic(command, emit),
        }
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::SeqCst);
    }
}

fn restore_agent_from_log<M, T>(
    agent: &mut CodingAgent<M, T>,
    log: &SessionLog,
    head: Option<SessionEventId>,
) -> Result<(), ReplBackendError>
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
    output: ReplOutput,
    emit: &mut dyn FnMut(ReplOutput),
    recorded: &mut Vec<ReplOutput>,
) {
    recorded.push(output.clone());
    emit(output);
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

fn session_error(message: impl Into<String>) -> ReplBackendError {
    ReplBackendError::Session {
        message: message.into(),
    }
}

fn configured_shell() -> PathBuf {
    let Some(shell) = env::var_os("SHELL") else {
        return PathBuf::from("/bin/sh");
    };
    if shell.is_empty() {
        return PathBuf::from("/bin/sh");
    }
    PathBuf::from(shell)
}

fn require_interactive_terminal(message: &str) -> Result<(), ReplBackendError> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Ok(());
    }
    Err(ReplBackendError::UserShell {
        message: message.to_owned(),
    })
}

fn run_inherited_process(
    mut command: Command,
    workspace_root: &Path,
    operation: &str,
) -> Result<ExitStatus, ReplBackendError> {
    io::stdout()
        .flush()
        .map_err(|error| user_shell_error("flush stdout", error))?;
    io::stderr()
        .flush()
        .map_err(|error| user_shell_error("flush stderr", error))?;
    command
        .current_dir(workspace_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| user_shell_error(operation, error))
}

fn failed_process_status(process: &str, status: ExitStatus) -> Option<String> {
    if status.success() {
        return None;
    }
    match status.code() {
        Some(code) => Some(format!("{process} exited with status {code}")),
        None => Some(format!("{process} terminated by signal")),
    }
}

fn user_shell_error(operation: &str, error: io::Error) -> ReplBackendError {
    ReplBackendError::UserShell {
        message: format!("could not {operation}: {error}"),
    }
}

fn page_text(content: &str) -> Result<bool, ReplBackendError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(false);
    }
    let Ok(pager) = env::var("PAGER") else {
        return Ok(false);
    };
    let pager = shell_words::split(&pager).map_err(|error| ReplBackendError::UserShell {
        message: format!("could not parse PAGER: {error}"),
    })?;
    let Some((program, arguments)) = pager.split_first() else {
        return Ok(false);
    };
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| user_shell_error("start configured pager", error))?;
    let Some(mut input) = child.stdin.take() else {
        return Err(ReplBackendError::UserShell {
            message: "configured pager did not expose stdin".to_owned(),
        });
    };
    input
        .write_all(content.as_bytes())
        .map_err(|error| user_shell_error("write to configured pager", error))?;
    drop(input);
    child
        .wait()
        .map_err(|error| user_shell_error("wait for configured pager", error))?;
    Ok(true)
}
