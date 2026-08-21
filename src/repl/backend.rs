//! Connects structured REPL input to the interactive coding runtime.

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::provider::model::{CancellationToken, ConversationModel};
use crate::runtime::agent::{
    AgentEnvironment, CodingAgent, CodingAgentDelta, CodingAgentError, CodingAgentEvent,
    CodingAgentEventSink, CodingAgentSnapshot, CodingStepOutcome, ModelInvocationPreview,
    UserShellInvocation,
};
use crate::runtime::session::DurableSessionEvent;
use crate::semantic::action::{Action, Bash, WriteTarget};
use crate::semantic::observation::{CommandFinished, Observation};
use crate::semantic::refs::FileRef;

use super::session_store::{ContentSessionStore, is_sqlite, legacy_backup_path, read_legacy};
use super::{
    ActivityKind, CommandOutcome, CommandResult, MagicCommand, ReplActivity, ReplInput, ReplOutput,
    UserShellCommand,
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

/// Reports a failed REPL runtime operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplBackendError {
    /// Wraps a coding-agent failure.
    Agent(CodingAgentError),
    /// Reports exhaustion of the configured model-turn bound.
    TurnLimit {
        /// Stores the configured maximum number of model turns.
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
            Self::TurnLimit { limit } => {
                write!(formatter, "model turn limit reached after {limit} turns")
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
            Self::TurnLimit { limit: _limit } => None,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct SessionEventId(pub(super) u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum SessionInput {
    Text(String),
    Shell(UserShellCommand),
    Diff,
}

impl SessionInput {
    fn display(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Shell(UserShellCommand::Inherited(UserShellInvocation::Interactive)) => {
                "!".to_owned()
            }
            Self::Shell(UserShellCommand::Inherited(UserShellInvocation::Command(command))) => {
                format!("!{command}")
            }
            Self::Shell(UserShellCommand::Captured(command)) => format!("!!{command}"),
            Self::Diff => "%diff".to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SessionEvent {
    pub(super) id: SessionEventId,
    pub(super) parent: Option<SessionEventId>,
    pub(super) turn: Option<u64>,
    pub(super) input: SessionInput,
    pub(super) output: Vec<ReplOutput>,
    #[serde(default)]
    pub(super) agent_events: Vec<DurableSessionEvent>,
    #[serde(default)]
    pub(super) agent_delta: Option<CodingAgentDelta>,
    #[serde(default)]
    pub(super) checkpoint: Option<CodingAgentSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SessionLog {
    pub(super) events: Vec<SessionEvent>,
    pub(super) branches: BTreeMap<String, Option<SessionEventId>>,
    pub(super) active_branch: String,
}

impl SessionLog {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            branches: BTreeMap::from([("main".to_owned(), None)]),
            active_branch: "main".to_owned(),
        }
    }

    fn active_head(&self) -> Option<SessionEventId> {
        self.branches.get(&self.active_branch).copied().flatten()
    }

    fn event(&self, id: SessionEventId) -> Option<&SessionEvent> {
        let index = usize::try_from(id.0).ok()?.checked_sub(1)?;
        self.events.get(index)
    }

    fn lineage(&self, head: Option<SessionEventId>) -> Vec<SessionEventId> {
        let mut lineage = Vec::new();
        let mut current = head;
        while let Some(id) = current {
            let Some(event) = self.event(id) else {
                break;
            };
            lineage.push(id);
            current = event.parent;
        }
        lineage.reverse();
        lineage
    }

    fn active_events(&self) -> Vec<&SessionEvent> {
        let mut events = Vec::new();
        for id in self.lineage(self.active_head()) {
            let Some(event) = self.event(id) else {
                continue;
            };
            events.push(event);
        }
        events
    }

    fn next_turn(&self) -> u64 {
        self.next_turn_at(self.active_head())
    }

    fn next_turn_at(&self, head: Option<SessionEventId>) -> u64 {
        let mut current = head;
        while let Some(id) = current {
            let Some(event) = self.event(id) else {
                return 1;
            };
            if let Some(turn) = event.turn {
                return turn.saturating_add(1);
            }
            current = event.parent;
        }
        1
    }

    fn append(
        &mut self,
        input: SessionInput,
        output: Vec<ReplOutput>,
        agent_events: Vec<DurableSessionEvent>,
        turn: Option<u64>,
    ) {
        let parent = self.active_head();
        let id = SessionEventId(self.events.len().saturating_add(1) as u64);
        self.events.push(SessionEvent {
            id,
            parent,
            turn,
            input,
            output,
            agent_events,
            agent_delta: None,
            checkpoint: None,
        });
        self.branches.insert(self.active_branch.clone(), Some(id));
    }

    fn event_at_active_turn(&self, turn: u64) -> Option<SessionEventId> {
        for event in self.active_events() {
            if event.turn == Some(turn) {
                return Some(event.id);
            }
        }
        None
    }

    pub(super) fn validate(&self) -> Result<(), ReplBackendError> {
        if self.active_branch.trim().is_empty() || !self.branches.contains_key(&self.active_branch)
        {
            return Err(session_error("session log has no valid active branch"));
        }
        for (index, event) in self.events.iter().enumerate() {
            let expected_id = SessionEventId(index.saturating_add(1) as u64);
            if event.id != expected_id {
                return Err(session_error(
                    "session event identifiers are not contiguous",
                ));
            }
            if let Some(parent) = event.parent {
                if parent >= event.id {
                    return Err(session_error("session event parent is not an ancestor"));
                }
                if self.event(parent).is_none() {
                    return Err(session_error("session event parent does not exist"));
                }
            }
            if let Some(turn) = event.turn
                && turn != self.next_turn_at(event.parent)
            {
                return Err(session_error("session event turn number is inconsistent"));
            }
        }
        for (name, head) in &self.branches {
            if name.trim().is_empty() {
                return Err(session_error("session branch name cannot be empty"));
            }
            if let Some(head) = head
                && self.event(*head).is_none()
            {
                return Err(session_error("session branch head does not exist"));
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct StoredReplSessions {
    pub(super) version: u32,
    pub(super) log: SessionLog,
}

type SessionFactory<M, T> = dyn FnMut() -> Result<CodingAgent<M, T>, String>;
type FilePaths = BTreeMap<FileRef, PathBuf>;

/// Runs the terminal workflow against one stateful [`CodingAgent<M, T>`].
pub struct AnsiAgentBackend<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    agent: CodingAgent<M, T>,
    max_turns: NonZeroUsize,
    cancellation: Arc<AtomicBool>,
    log: SessionLog,
    session_factory: Option<Box<SessionFactory<M, T>>>,
    session_store: Option<ContentSessionStore>,
}

impl<M, T> AnsiAgentBackend<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    /// Creates a backend around one interactive coding-agent session.
    #[must_use]
    pub fn new(agent: CodingAgent<M, T>, max_turns: NonZeroUsize) -> Self {
        Self {
            agent,
            max_turns,
            cancellation: Arc::new(AtomicBool::new(false)),
            log: SessionLog::new(),
            session_factory: None,
            session_store: None,
        }
    }

    /// Creates a backend that can fork and switch named in-process sessions.
    #[must_use]
    pub fn with_session_factory(
        agent: CodingAgent<M, T>,
        max_turns: NonZeroUsize,
        factory: impl FnMut() -> Result<CodingAgent<M, T>, String> + 'static,
    ) -> Self {
        let mut backend = Self::new(agent, max_turns);
        backend.session_factory = Some(Box::new(factory));
        backend
    }

    /// Loads an append-only session log from an explicit SQLite store.
    ///
    /// The store contains conversation and capability history and should be
    /// protected like other local development state. A version-2 CBOR file is
    /// imported once and retained beside the SQLite database with a
    /// `.v2.cbor` suffix.
    ///
    /// # Errors
    ///
    /// Returns a session error when the store cannot be read, decoded,
    /// validated, or restored for this workspace and profile.
    pub fn with_session_store(
        mut self,
        path: impl Into<PathBuf>,
    ) -> Result<Self, ReplBackendError> {
        let path = path.into();
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| ReplBackendError::Session {
            message: format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ),
        })?;
        let legacy = if path.exists() && !is_sqlite(&path)? {
            Some(read_legacy(&path)?)
        } else {
            None
        };
        if let Some(log) = &legacy
            && !log.events.is_empty()
        {
            restore_agent_from_log(&mut self.agent, log, log.active_head())?;
        }
        let legacy_restored = legacy.is_some();
        let backup = match &legacy {
            Some(_log) => {
                let backup = legacy_backup_path(&path)?;
                if backup.exists() {
                    return Err(ReplBackendError::Session {
                        message: format!(
                            "cannot import {}; backup {} already exists",
                            path.display(),
                            backup.display()
                        ),
                    });
                }
                fs::rename(&path, &backup).map_err(|error| ReplBackendError::Session {
                    message: format!(
                        "could not preserve legacy session store {} as {}: {error}",
                        path.display(),
                        backup.display()
                    ),
                })?;
                Some(backup)
            }
            None => None,
        };
        let opened = ContentSessionStore::open(&path);
        let (mut store, stored_log) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                restore_legacy_after_failed_import(&path, backup.as_deref())?;
                return Err(error);
            }
        };
        let log = match legacy {
            Some(log) => {
                if let Err(error) = store.persist(&log, self.agent.system_prompt()) {
                    drop(store);
                    restore_legacy_after_failed_import(&path, backup.as_deref())?;
                    return Err(error);
                }
                log
            }
            None => stored_log,
        };
        if !legacy_restored && !log.events.is_empty() {
            restore_agent_from_log(&mut self.agent, &log, log.active_head())?;
        }
        self.log = log;
        self.session_store = Some(store);
        Ok(self)
    }

    /// Returns the underlying agent for inspection and tests.
    #[must_use]
    pub const fn agent(&self) -> &CodingAgent<M, T> {
        &self.agent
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

    fn text(
        &mut self,
        text: String,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        self.cancellation.store(false, Ordering::SeqCst);
        let cursor = self.agent.session_event_cursor();
        self.agent.submit_user(&text)?;
        let mut output = Vec::new();
        for _turn in 0..self.max_turns.get() {
            let paths = known_paths(&self.agent);
            let AgentRun {
                result,
                streamed,
                deferred,
            } = run_with_agent_events(
                &mut self.agent,
                Arc::clone(&self.cancellation),
                paths,
                emit,
                &mut output,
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
                    if !streamed {
                        let Some(message) = self.agent.assistant_text(message_index) else {
                            return Err(ReplBackendError::Agent(
                                CodingAgentError::Conversation(
                                    crate::provider::conversation::ConversationError::EmptyAssistantMessage,
                                ),
                            ));
                        };
                        emit_recorded(
                            ReplOutput::AssistantText(message.to_owned()),
                            emit,
                            &mut output,
                        );
                    }
                    self.record(cursor, SessionInput::Text(text), output)?;
                    return Ok(BackendAction::Continue);
                }
            }
        }
        self.agent.abandon_turn()?;
        self.record(cursor, SessionInput::Text(text), output)?;
        Err(ReplBackendError::TurnLimit {
            limit: self.max_turns.get(),
        })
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
        let mut output = Vec::new();
        let paths = known_paths(&self.agent);
        let action = Action::Bash(Bash {
            command: command.clone(),
            timeout_millis: None,
        });
        let AgentRun {
            result,
            streamed: _streamed,
            deferred,
        } = run_with_agent_events(
            &mut self.agent,
            Arc::clone(&self.cancellation),
            paths,
            emit,
            &mut output,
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
            streamed: _streamed,
            deferred,
        } = run_with_agent_events(
            &mut self.agent,
            Arc::clone(&self.cancellation),
            paths,
            emit,
            &mut output,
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
                "!command (interactive) · !!command (captured) · ! (subshell)\n%help %history %show N %output N %fork N %sessions %switch SESSION %context %diff %quit".to_owned(),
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
            MagicCommand::Diff => return self.diff(emit),
            MagicCommand::Quit => return Ok(BackendAction::Quit),
            MagicCommand::Fork(number) => return self.fork(number, emit),
            MagicCommand::Sessions => emit(ReplOutput::Notice(self.render_sessions())),
            MagicCommand::Switch(session) => return self.switch(session, emit),
        }
        Ok(BackendAction::Continue)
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

    fn render_sessions(&self) -> String {
        let mut rendered = String::new();
        for name in self.log.branches.keys() {
            if name == &self.log.active_branch {
                rendered.push_str(&format!("{name} (current)\n"));
            } else {
                rendered.push_str(&format!("{name}\n"));
            }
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
            emit(ReplOutput::Notice(format!("{session} is already current")));
            return Ok(BackendAction::Continue);
        }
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
            "switched to {session} · workspace shared"
        )));
        self.persist_sessions()?;
        Ok(BackendAction::SessionChanged(session))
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
        store.persist(&self.log, self.agent.system_prompt())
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

struct BackendAgentEvents<'a> {
    emit: &'a mut dyn FnMut(ReplOutput),
    output: &'a mut Vec<ReplOutput>,
    paths: FilePaths,
    deferred: Vec<Observation>,
    streamed: bool,
    activity: Option<ActiveActivity>,
}

struct ActiveActivity {
    kind: ActivityKind,
    started: Instant,
    reported_second: u64,
}

impl<'a> BackendAgentEvents<'a> {
    fn new(
        emit: &'a mut dyn FnMut(ReplOutput),
        output: &'a mut Vec<ReplOutput>,
        paths: FilePaths,
    ) -> Self {
        Self {
            emit,
            output,
            paths,
            deferred: Vec::new(),
            streamed: false,
            activity: None,
        }
    }

    fn emit_output(&mut self, output: ReplOutput) {
        emit_recorded(output, self.emit, self.output);
    }

    fn emit_transient(&mut self, output: ReplOutput) {
        (self.emit)(output);
    }

    fn start_activity(&mut self, kind: ActivityKind) {
        self.finish_activity();
        self.activity = Some(ActiveActivity {
            kind,
            started: Instant::now(),
            reported_second: 0,
        });
        self.emit_transient(ReplOutput::Activity(ReplActivity {
            kind,
            elapsed_millis: 0,
        }));
    }

    fn finish_activity(&mut self) {
        let Some(activity) = self.activity.take() else {
            return;
        };
        let elapsed_millis = activity
            .started
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        self.emit_transient(ReplOutput::ActivityFinished(ReplActivity {
            kind: activity.kind,
            elapsed_millis,
        }));
    }

    fn finish_model_activity(&mut self, attempt: usize, elapsed_millis: u64) {
        let Some(activity) = self.activity.take() else {
            return;
        };
        let expected = ActivityKind::Thinking { attempt };
        let elapsed_millis = if activity.kind == expected {
            elapsed_millis
        } else {
            activity
                .started
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64
        };
        self.emit_transient(ReplOutput::ActivityFinished(ReplActivity {
            kind: activity.kind,
            elapsed_millis,
        }));
    }

    fn tick(&mut self) {
        let Some(activity) = &mut self.activity else {
            return;
        };
        let elapsed = activity.started.elapsed();
        let second = elapsed.as_secs();
        if second == 0 || second == activity.reported_second {
            return;
        }
        activity.reported_second = second;
        let status = ReplActivity {
            kind: activity.kind,
            elapsed_millis: elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
        };
        self.emit_transient(ReplOutput::Activity(status));
    }

    fn handle(&mut self, event: CodingAgentEvent) {
        match event {
            CodingAgentEvent::ModelStarted { attempt } => {
                self.start_activity(ActivityKind::Thinking { attempt });
            }
            CodingAgentEvent::ModelFinished {
                attempt,
                elapsed_millis,
            } => self.finish_model_activity(attempt, elapsed_millis),
            CodingAgentEvent::AssistantDelta(text) => {
                self.finish_activity();
                self.streamed = true;
                self.emit_output(ReplOutput::AssistantDelta(text));
            }
            CodingAgentEvent::ActionStarted(action) => {
                self.finish_activity();
                let running = match &action {
                    Action::Bash(_bash) => true,
                    Action::Read(_read) => false,
                    Action::Write(_write) => false,
                    Action::Edit(_edit) => false,
                    Action::Glob(_glob) => false,
                    Action::Search(_search) => false,
                };
                if let Some(output) = render_action(&action, &self.paths) {
                    self.emit_output(output);
                }
                if running {
                    self.start_activity(ActivityKind::Running);
                }
            }
            CodingAgentEvent::Observation(observation) => {
                self.finish_activity();
                match observation {
                    Observation::FileWritten(_) | Observation::EditApplied(_) => {
                        self.deferred.push(observation);
                    }
                    Observation::WorkspaceObserved(_)
                    | Observation::FileRead(_)
                    | Observation::FilesFound(_)
                    | Observation::SearchCompleted(_)
                    | Observation::CommandFinished(_)
                    | Observation::StaleAction(_)
                    | Observation::ActionRejected(_) => {
                        if let Some(output) = render_observation(&observation, &self.paths) {
                            self.emit_output(output);
                        }
                    }
                }
            }
            CodingAgentEvent::CapabilityStarted(invocation) => {
                self.finish_activity();
                self.emit_output(ReplOutput::Status(format!(
                    "using capability {}",
                    invocation.capability_id().as_str()
                )));
                self.start_activity(ActivityKind::Running);
            }
            CodingAgentEvent::ModelRetry { attempt, error } => {
                self.finish_activity();
                self.emit_output(ReplOutput::Status(format!(
                    "model attempt {attempt} failed; retrying: {error}"
                )));
            }
        }
    }
}

struct ChannelAgentEvents {
    sender: mpsc::Sender<CodingAgentEvent>,
    cancellation: Arc<AtomicBool>,
}

impl CodingAgentEventSink for ChannelAgentEvents {
    fn emit(&mut self, event: CodingAgentEvent) {
        let _result = self.sender.send(event);
    }

    fn cancellation_token(&self) -> CancellationToken {
        CancellationToken::from_flag(Arc::clone(&self.cancellation))
    }

    fn wants_model_streaming(&self) -> bool {
        true
    }
}

struct AgentRun<R> {
    result: Result<R, ReplBackendError>,
    streamed: bool,
    deferred: Vec<Observation>,
}

fn run_with_agent_events<M, T, R>(
    agent: &mut CodingAgent<M, T>,
    cancellation: Arc<AtomicBool>,
    paths: FilePaths,
    emit: &mut dyn FnMut(ReplOutput),
    output: &mut Vec<ReplOutput>,
    operation: impl FnOnce(
        &mut CodingAgent<M, T>,
        &mut dyn CodingAgentEventSink,
    ) -> Result<R, CodingAgentError>
    + Send,
) -> AgentRun<R>
where
    M: ConversationModel,
    T: AgentEnvironment,
    R: Send,
{
    let mut events = BackendAgentEvents::new(emit, output, paths);
    let result = thread::scope(|scope| {
        let (sender, receiver) = mpsc::channel();
        let worker = scope.spawn(move || {
            let mut sink = ChannelAgentEvents {
                sender,
                cancellation,
            };
            operation(agent, &mut sink)
        });
        loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(event) => events.handle(event),
                Err(mpsc::RecvTimeoutError::Timeout) => events.tick(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        worker
            .join()
            .map_err(|_panic| ReplBackendError::Session {
                message: String::from("agent execution worker panicked"),
            })?
            .map_err(ReplBackendError::Agent)
    });
    events.finish_activity();
    AgentRun {
        result,
        streamed: events.streamed,
        deferred: events.deferred,
    }
}

fn known_paths<M, T>(agent: &CodingAgent<M, T>) -> FilePaths
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    let mut paths = BTreeMap::new();
    for known in agent.knowledge().files().values() {
        paths.insert(known.reference(), known.path().to_path_buf());
    }
    paths
}

fn display_file(file: FileRef, paths: &FilePaths) -> String {
    let Some(path) = paths.get(&file) else {
        return file.to_string();
    };
    path.display().to_string()
}

fn render_action(action: &Action, paths: &FilePaths) -> Option<ReplOutput> {
    match action {
        Action::Bash(action) => Some(ReplOutput::ShellCommand(action.command.clone())),
        Action::Read(action) => Some(ReplOutput::Status(format!(
            "reading {}",
            display_file(action.file, paths)
        ))),
        Action::Write(action) => {
            let path = match &action.target {
                WriteTarget::Create { path } => path.display().to_string(),
                WriteTarget::Overwrite {
                    file,
                    base_revision: _base_revision,
                } => display_file(*file, paths),
            };
            Some(ReplOutput::Status(format!("writing {path}")))
        }
        Action::Edit(action) => Some(ReplOutput::Status(format!(
            "editing {}",
            display_file(action.file, paths)
        ))),
        Action::Glob(action) => Some(ReplOutput::Status(format!(
            "finding files matching {}",
            action.pattern
        ))),
        Action::Search(action) => Some(ReplOutput::Status(format!(
            "searching for {}",
            action.pattern
        ))),
    }
}

fn render_observation(observation: &Observation, paths: &FilePaths) -> Option<ReplOutput> {
    match observation {
        Observation::FileWritten(write) => Some(ReplOutput::FileEdited(PathBuf::from(
            display_file(write.file, paths),
        ))),
        Observation::EditApplied(edit) => Some(ReplOutput::FileEdited(PathBuf::from(
            display_file(edit.file, paths),
        ))),
        Observation::CommandFinished(command) => {
            Some(ReplOutput::CommandResult(compact_command_result(command)))
        }
        Observation::ActionRejected(rejected) => Some(ReplOutput::Error(rejected.message.clone())),
        Observation::StaleAction(stale) => Some(ReplOutput::Error(format!(
            "action is stale: expected {:?}, found {:?}",
            stale.expected_revision, stale.actual_revision
        ))),
        Observation::WorkspaceObserved(_workspace) => None,
        Observation::FileRead(_read) => None,
        Observation::FilesFound(_found) => None,
        Observation::SearchCompleted(_search) => None,
    }
}

fn compact_command_result(command: &CommandFinished) -> CommandResult {
    let outcome = if command.timed_out {
        CommandOutcome::TimedOut
    } else {
        match command.exit_code {
            Some(0) => CommandOutcome::Succeeded,
            Some(_code) => CommandOutcome::Failed,
            None => CommandOutcome::Signalled,
        }
    };
    let stdout = command_output_lines(&command.stdout);
    let stderr = command_output_lines(&command.stderr);
    let captured_lines = stdout.len().saturating_add(stderr.len());
    let excerpt = if captured_lines <= 3 {
        let mut excerpt = stdout;
        excerpt.extend(stderr);
        excerpt
    } else {
        match outcome {
            CommandOutcome::Succeeded => {
                let line = match last_meaningful_line(&stdout) {
                    Some(line) => Some(line),
                    None => last_meaningful_line(&stderr),
                };
                match line {
                    Some(line) => vec![line],
                    None => Vec::new(),
                }
            }
            CommandOutcome::Failed | CommandOutcome::TimedOut | CommandOutcome::Signalled => {
                let source = if has_meaningful_line(&stderr) {
                    &stderr
                } else {
                    &stdout
                };
                trailing_meaningful_lines(source, 5)
            }
        }
    };
    CommandResult {
        outcome,
        exit_code: command.exit_code,
        duration_millis: command.duration_millis,
        captured_lines,
        capture_truncated: command.stdout_truncated || command.stderr_truncated,
        excerpt,
    }
}

fn command_output_lines(output: &str) -> Vec<String> {
    let mut lines = Vec::new();
    for line in output.lines() {
        lines.push(line.to_owned());
    }
    lines
}

fn has_meaningful_line(lines: &[String]) -> bool {
    for line in lines {
        if !line.trim().is_empty() {
            return true;
        }
    }
    false
}

fn last_meaningful_line(lines: &[String]) -> Option<String> {
    for line in lines.iter().rev() {
        if !line.trim().is_empty() {
            return Some(line.clone());
        }
    }
    None
}

fn trailing_meaningful_lines(lines: &[String], limit: usize) -> Vec<String> {
    let mut excerpt = Vec::new();
    for line in lines.iter().rev() {
        if line.trim().is_empty() {
            continue;
        }
        excerpt.push(line.clone());
        if excerpt.len() == limit {
            break;
        }
    }
    excerpt.reverse();
    excerpt
}

fn format_command_status(command: &CommandFinished) -> String {
    compact_command_result(command).summary()
}

fn session_command_observations(event: &SessionEvent) -> Vec<&CommandFinished> {
    if let Some(delta) = &event.agent_delta {
        return delta.command_observations();
    }
    let mut commands = Vec::new();
    for event in &event.agent_events {
        let DurableSessionEvent::KnowledgeObserved(observation) = event else {
            continue;
        };
        let Observation::CommandFinished(command) = observation else {
            continue;
        };
        commands.push(command);
    }
    commands
}

fn render_context(preview: &ModelInvocationPreview) -> Result<String, ReplBackendError> {
    let messages = serde_json::to_string_pretty(preview.messages())
        .map_err(|error| session_error(format!("could not render context messages: {error}")))?;
    let tools = serde_json::to_string_pretty(preview.tools())
        .map_err(|error| session_error(format!("could not render context tools: {error}")))?;
    Ok(format!(
        "next model request prefix (before the next user input)\n\nconstraint mode: {:?}\nestimated input tokens: ~{}\n\nsystem prompt:\n{}\n\nmessages:\n{}\n\ntool definitions:\n{}\n\naction contract:\n{:#?}",
        preview.constraint_mode(),
        preview.estimated_input_tokens(),
        preview.system_prompt(),
        messages,
        tools,
        preview.contract(),
    ))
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
    let mut replay_from = 0;
    for (index, id) in lineage.iter().enumerate().rev() {
        let Some(event) = log.event(*id) else {
            return Err(session_error("session lineage references a missing event"));
        };
        let Some(checkpoint) = &event.checkpoint else {
            continue;
        };
        agent.restore_snapshot(checkpoint.clone())?;
        replay_from = index.saturating_add(1);
        break;
    }
    for id in &lineage[replay_from..] {
        let Some(event) = log.event(*id) else {
            return Err(session_error("session lineage references a missing event"));
        };
        if !event.agent_events.is_empty() {
            agent.apply_session_events(&event.agent_events)?;
        } else if let Some(delta) = &event.agent_delta {
            agent.apply_delta(delta.clone())?;
        }
    }
    Ok(())
}

fn emit_recorded(
    output: ReplOutput,
    emit: &mut dyn FnMut(ReplOutput),
    recorded: &mut Vec<ReplOutput>,
) {
    recorded.push(output.clone());
    emit(output);
}

fn session_error(message: impl Into<String>) -> ReplBackendError {
    ReplBackendError::Session {
        message: message.into(),
    }
}

fn restore_legacy_after_failed_import(
    path: &Path,
    backup: Option<&Path>,
) -> Result<(), ReplBackendError> {
    let Some(backup) = backup else {
        return Ok(());
    };
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        let candidate = PathBuf::from(name);
        if candidate.exists() {
            fs::remove_file(&candidate).map_err(|error| ReplBackendError::Session {
                message: format!(
                    "could not remove failed SQLite import {}: {error}",
                    candidate.display()
                ),
            })?;
        }
    }
    fs::rename(backup, path).map_err(|error| ReplBackendError::Session {
        message: format!(
            "could not restore legacy session store {} from {}: {error}",
            path.display(),
            backup.display()
        ),
    })?;
    Ok(())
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
