//! Connects structured REPL input to the interactive coding runtime.

use std::error::Error;
use std::fmt;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{
    AgentEnvironment, CodingAgent, CodingAgentError, CodingAgentEvent, CodingAgentEventSink,
    CodingAgentSnapshot, CodingStepOutcome,
};
use crate::semantic::action::{Action, Bash, WriteTarget};
use crate::semantic::observation::Observation;
use serde::{Deserialize, Serialize};

use super::{MagicCommand, ReplInput, ReplOutput};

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
    /// Reports failure while creating or restoring a named session.
    Session {
        /// Stores a bounded session-management diagnostic.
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
        }
    }
}

impl Error for ReplBackendError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Agent(error) => Some(error),
            Self::TurnLimit { limit: _limit } => None,
            Self::Session { message: _message } => None,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReplTurnRecord {
    number: u64,
    input: String,
    output: Vec<ReplOutput>,
    snapshot: CodingAgentSnapshot,
}

#[derive(Serialize, Deserialize)]
struct StoredReplSessions {
    version: u32,
    active_name: String,
    active_snapshot: CodingAgentSnapshot,
    active_history: Vec<ReplTurnRecord>,
    sessions: BTreeMap<String, CodingAgentSnapshot>,
    histories: BTreeMap<String, Vec<ReplTurnRecord>>,
}

type SessionFactory<M, T> = dyn FnMut() -> Result<CodingAgent<M, T>, String>;

/// Runs the terminal workflow against one stateful [`CodingAgent<M, T>`].
pub struct AnsiAgentBackend<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    agent: CodingAgent<M, T>,
    max_turns: NonZeroUsize,
    cancellation: Arc<AtomicBool>,
    history: Vec<ReplTurnRecord>,
    session_name: String,
    sessions: BTreeMap<String, CodingAgentSnapshot>,
    histories: BTreeMap<String, Vec<ReplTurnRecord>>,
    session_factory: Option<Box<SessionFactory<M, T>>>,
    session_store: Option<PathBuf>,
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
            history: Vec::new(),
            session_name: "main".to_owned(),
            sessions: BTreeMap::new(),
            histories: BTreeMap::new(),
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

    /// Loads named sessions from an explicit CBOR store and enables persistence.
    ///
    /// The store contains conversation and capability history and should be
    /// protected like other local development state.
    ///
    /// # Errors
    ///
    /// Returns a session error when the store cannot be read or decoded.
    pub fn with_session_store(
        mut self,
        path: impl Into<PathBuf>,
    ) -> Result<Self, ReplBackendError> {
        let path = path.into();
        if path.exists() {
            let content = fs::read(&path).map_err(|error| ReplBackendError::Session {
                message: format!("could not read session store {}: {error}", path.display()),
            })?;
            let stored: StoredReplSessions =
                serde_cbor::from_slice(&content).map_err(|error| ReplBackendError::Session {
                    message: format!("could not decode session store {}: {error}", path.display()),
                })?;
            if stored.version != 1 {
                return Err(ReplBackendError::Session {
                    message: format!(
                        "unsupported session-store version {} in {}",
                        stored.version,
                        path.display()
                    ),
                });
            }
            self.session_name = stored.active_name;
            self.agent.restore_snapshot(stored.active_snapshot)?;
            self.history = stored.active_history;
            self.sessions = stored.sessions;
            self.histories = stored.histories;
        }
        self.session_store = Some(path);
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

    /// Returns the next numbered turn in the active named session.
    #[must_use]
    pub fn next_turn(&self) -> u64 {
        self.history.len().saturating_add(1) as u64
    }

    /// Returns the active named session.
    #[must_use]
    pub fn session_name(&self) -> &str {
        &self.session_name
    }

    fn text(
        &mut self,
        text: String,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        self.cancellation.store(false, Ordering::SeqCst);
        self.agent.submit_user(&text)?;
        let mut output = Vec::new();
        for _turn in 0..self.max_turns.get() {
            let mut events =
                BackendAgentEvents::new(emit, &mut output, Arc::clone(&self.cancellation));
            let outcome = match self.agent.step_with_events(&mut events) {
                Ok(outcome) => outcome,
                Err(error) => {
                    let events = events.deferred;
                    self.render_events(events, emit, &mut output);
                    let _abandoned = self.agent.abandon_turn();
                    self.record(text, output)?;
                    return Err(ReplBackendError::Agent(error));
                }
            };
            let streamed = events.streamed;
            let events = events.deferred;
            self.render_events(events, emit, &mut output);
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
                    self.record(text, output)?;
                    return Ok(BackendAction::Continue);
                }
            }
        }
        self.agent.abandon_turn()?;
        self.record(text, output)?;
        Err(ReplBackendError::TurnLimit {
            limit: self.max_turns.get(),
        })
    }

    fn shell(
        &mut self,
        command: String,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        self.cancellation.store(false, Ordering::SeqCst);
        let mut output = Vec::new();
        let mut events = BackendAgentEvents::new(emit, &mut output, Arc::clone(&self.cancellation));
        self.agent.execute_user_action(
            Action::Bash(Bash {
                command: command.clone(),
                timeout_millis: None,
            }),
            &mut events,
        )?;
        let events = events.deferred;
        self.render_events(events, emit, &mut output);
        self.record(format!("!{command}"), output)?;
        Ok(BackendAction::Continue)
    }

    fn magic(
        &mut self,
        command: MagicCommand,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        match command {
            MagicCommand::Help => emit(ReplOutput::Notice(
                "%help %history %show N %fork N %sessions %switch SESSION %context %diff %quit"
                    .to_owned(),
            )),
            MagicCommand::History => {
                let mut history = String::new();
                for turn in &self.history {
                    history.push_str(&format!("{}  {}\n", turn.number, turn.input));
                }
                let history = history.trim_end();
                let history = if history.is_empty() {
                    "no submitted turns".to_owned()
                } else {
                    history.to_owned()
                };
                emit(ReplOutput::Notice(history));
            }
            MagicCommand::Show(number) => {
                let mut selected = None;
                for turn in &self.history {
                    if turn.number == number {
                        selected = Some(turn);
                        break;
                    }
                }
                let Some(turn) = selected else {
                    emit(ReplOutput::Error(format!("turn {number} does not exist")));
                    return Ok(BackendAction::Continue);
                };
                emit(ReplOutput::Notice(format!(
                    "{} │ {}",
                    turn.number, turn.input
                )));
                for event in &turn.output {
                    emit(event.clone());
                }
            }
            MagicCommand::Context => emit(ReplOutput::Notice(format!(
                "profile: {} · messages: {} · model turns: {}",
                self.agent.profile().identity().as_str(),
                self.agent.conversation().messages().len(),
                self.agent.trajectory().turns().len(),
            ))),
            MagicCommand::Diff => return self.shell("git diff --no-ext-diff --".to_owned(), emit),
            MagicCommand::Quit => return Ok(BackendAction::Quit),
            MagicCommand::Fork(number) => return self.fork(number, emit),
            MagicCommand::Sessions => {
                let mut names = self.sessions.keys().cloned().collect::<Vec<_>>();
                names.push(self.session_name.clone());
                names.sort();
                let mut rendered = String::new();
                for name in names {
                    if name == self.session_name {
                        rendered.push_str(&format!("{name} (current)\n"));
                    } else {
                        rendered.push_str(&format!("{name}\n"));
                    }
                }
                emit(ReplOutput::Notice(rendered.trim_end().to_owned()));
            }
            MagicCommand::Switch(session) => return self.switch(session, emit),
        }
        Ok(BackendAction::Continue)
    }

    fn render_events(
        &self,
        events: Vec<CodingAgentEvent>,
        emit: &mut dyn FnMut(ReplOutput),
        output: &mut Vec<ReplOutput>,
    ) {
        for event in events {
            let event = match event {
                CodingAgentEvent::AssistantDelta(text) => Some(ReplOutput::AssistantDelta(text)),
                CodingAgentEvent::ActionStarted(action) => self.render_action(&action),
                CodingAgentEvent::Observation(observation) => self.render_observation(&observation),
                CodingAgentEvent::CapabilityStarted(invocation) => Some(ReplOutput::Status(
                    format!("using capability {}", invocation.capability_id().as_str()),
                )),
                CodingAgentEvent::ModelRetry { attempt, error } => Some(ReplOutput::Status(
                    format!("model attempt {attempt} failed; retrying: {error}"),
                )),
            };
            if let Some(event) = event {
                emit_recorded(event, emit, output);
            }
        }
    }

    fn render_action(&self, action: &Action) -> Option<ReplOutput> {
        match action {
            Action::Bash(action) => Some(ReplOutput::ShellCommand(action.command.clone())),
            Action::Read(action) => Some(ReplOutput::Status(format!(
                "reading {}",
                self.display_file(action.file)
            ))),
            Action::Write(action) => {
                let path = match &action.target {
                    WriteTarget::Create { path } => path.display().to_string(),
                    WriteTarget::Overwrite {
                        file,
                        base_revision: _base_revision,
                    } => self.display_file(*file),
                };
                Some(ReplOutput::Status(format!("writing {path}")))
            }
            Action::Edit(action) => Some(ReplOutput::Status(format!(
                "editing {}",
                self.display_file(action.file)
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

    fn render_observation(&self, observation: &Observation) -> Option<ReplOutput> {
        match observation {
            Observation::FileWritten(write) => Some(ReplOutput::FileEdited(PathBuf::from(
                self.display_file(write.file),
            ))),
            Observation::EditApplied(edit) => Some(ReplOutput::FileEdited(PathBuf::from(
                self.display_file(edit.file),
            ))),
            Observation::CommandFinished(command) => {
                let mut output = command.stdout.clone();
                if !command.stderr.is_empty() {
                    if !output.is_empty() && !output.ends_with('\n') {
                        output.push('\n');
                    }
                    output.push_str(&command.stderr);
                }
                if output.trim().is_empty() {
                    let status = match command.exit_code {
                        Some(code) => format!("exit {code}"),
                        None => "terminated by signal".to_owned(),
                    };
                    Some(ReplOutput::CommandOutput(status))
                } else {
                    Some(ReplOutput::CommandOutput(output.trim_end().to_owned()))
                }
            }
            Observation::ActionRejected(rejected) => {
                Some(ReplOutput::Error(rejected.message.clone()))
            }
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

    fn display_file(&self, file: crate::semantic::refs::FileRef) -> String {
        let Some(known) = self.agent.knowledge().files().get(&file.id()) else {
            return file.to_string();
        };
        known.path().display().to_string()
    }

    fn record(&mut self, input: String, output: Vec<ReplOutput>) -> Result<(), ReplBackendError> {
        let number = self.history.len().saturating_add(1) as u64;
        self.history.push(ReplTurnRecord {
            number,
            input,
            output,
            snapshot: self.agent.snapshot(),
        });
        self.persist_sessions()
    }

    fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        let mut selected = None;
        for turn in &self.history {
            if turn.number == number {
                selected = Some(turn.clone());
                break;
            }
        }
        let Some(turn) = selected else {
            emit(ReplOutput::Error(format!("turn {number} does not exist")));
            return Ok(BackendAction::Continue);
        };
        let name = self.next_fork_name(number);
        self.save_active_session();
        let mut agent = self.new_session_agent()?;
        agent = agent.with_snapshot(turn.snapshot)?;
        self.agent = agent;
        self.history = self.history_for_fork(number);
        self.session_name = name.clone();
        emit(ReplOutput::Notice(format!(
            "forked {name} from turn {number}"
        )));
        self.persist_sessions()?;
        Ok(BackendAction::SessionChanged(name))
    }

    fn switch(
        &mut self,
        session: String,
        emit: &mut dyn FnMut(ReplOutput),
    ) -> Result<BackendAction, ReplBackendError> {
        if session == self.session_name {
            emit(ReplOutput::Notice(format!("{session} is already current")));
            return Ok(BackendAction::Continue);
        }
        let Some(snapshot) = self.sessions.remove(&session) else {
            emit(ReplOutput::Error(format!(
                "session {session} does not exist"
            )));
            return Ok(BackendAction::Continue);
        };
        self.save_active_session();
        let mut agent = self.new_session_agent()?;
        agent = agent.with_snapshot(snapshot)?;
        self.agent = agent;
        self.history = self.histories.remove(&session).unwrap_or_default();
        self.session_name = session.clone();
        emit(ReplOutput::Notice(format!("switched to {session}")));
        self.persist_sessions()?;
        Ok(BackendAction::SessionChanged(session))
    }

    fn save_active_session(&mut self) {
        self.sessions
            .insert(self.session_name.clone(), self.agent.snapshot());
        self.histories
            .insert(self.session_name.clone(), self.history.clone());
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
        if base != self.session_name && !self.sessions.contains_key(&base) {
            return base;
        }
        let mut suffix = 2_u64;
        loop {
            let candidate = format!("{base}-{suffix}");
            if candidate != self.session_name && !self.sessions.contains_key(&candidate) {
                return candidate;
            }
            suffix = suffix.saturating_add(1);
        }
    }

    fn history_for_fork(&self, number: u64) -> Vec<ReplTurnRecord> {
        let mut history = Vec::new();
        for turn in &self.history {
            if turn.number > number {
                break;
            }
            history.push(turn.clone());
        }
        history
    }

    fn persist_sessions(&self) -> Result<(), ReplBackendError> {
        let Some(path) = &self.session_store else {
            return Ok(());
        };
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| ReplBackendError::Session {
            message: format!(
                "could not create session-store directory {}: {error}",
                parent.display()
            ),
        })?;
        let stored = StoredReplSessions {
            version: 1,
            active_name: self.session_name.clone(),
            active_snapshot: self.agent.snapshot(),
            active_history: self.history.clone(),
            sessions: self.sessions.clone(),
            histories: self.histories.clone(),
        };
        let file =
            tempfile::NamedTempFile::new_in(parent).map_err(|error| ReplBackendError::Session {
                message: format!("could not create temporary session store: {error}"),
            })?;
        serde_cbor::to_writer(file.as_file(), &stored).map_err(|error| {
            ReplBackendError::Session {
                message: format!("could not encode session store: {error}"),
            }
        })?;
        file.persist(path)
            .map_err(|error| ReplBackendError::Session {
                message: format!(
                    "could not replace session store {}: {error}",
                    path.display()
                ),
            })?;
        Ok(())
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
    cancellation: Arc<AtomicBool>,
    deferred: Vec<CodingAgentEvent>,
    streamed: bool,
}

impl<'a> BackendAgentEvents<'a> {
    fn new(
        emit: &'a mut dyn FnMut(ReplOutput),
        output: &'a mut Vec<ReplOutput>,
        cancellation: Arc<AtomicBool>,
    ) -> Self {
        Self {
            emit,
            output,
            cancellation,
            deferred: Vec::new(),
            streamed: false,
        }
    }
}

impl CodingAgentEventSink for BackendAgentEvents<'_> {
    fn emit(&mut self, event: CodingAgentEvent) {
        match event {
            CodingAgentEvent::AssistantDelta(text) => {
                self.streamed = true;
                emit_recorded(ReplOutput::AssistantDelta(text), self.emit, self.output);
            }
            CodingAgentEvent::ActionStarted(_)
            | CodingAgentEvent::Observation(_)
            | CodingAgentEvent::CapabilityStarted(_)
            | CodingAgentEvent::ModelRetry { .. } => self.deferred.push(event),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation.load(Ordering::SeqCst)
    }

    fn wants_model_streaming(&self) -> bool {
        true
    }
}

fn emit_recorded(
    output: ReplOutput,
    emit: &mut dyn FnMut(ReplOutput),
    recorded: &mut Vec<ReplOutput>,
) {
    recorded.push(output.clone());
    emit(output);
}
use std::collections::BTreeMap;
