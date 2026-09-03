//! Connects structured interpreter requests to the interactive coding runtime.

use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::provider::conversation::ConversationError;
use crate::provider::model::{ConversationModel, ModelError};
use crate::runtime::agent::{
    CodingAgent, CodingAgentError, CodingStepOutcome, UserShellInvocation,
};
use crate::runtime::journal::SessionEvent;
use crate::semantic::action::{Action, Bash};
use crate::semantic::observation::Observation;
use crate::transcript::output::RecordedOutput;
use crate::transcript::{SessionError, SessionInput, TranscriptEventId};

use super::SessionHost;
use super::activity::{AgentRun, run_with_agent_events};
use super::coordinator::{
    SessionCoordinator, SessionRecording, SessionStoreSelection, SessionSwitch,
};
use super::host::{DetachedHost, HostError, InterpreterHost};
use super::inspect::TranscriptInspector;
use super::record::{deferred_output, known_paths};
use super::{
    InterpreterCommand, InterpreterEvent, InterpreterInspection, InterpreterOutcome,
    InterpreterRequest, ShellInput, TurnOutcome,
};

/// Selects the maximum number of model/tool steps for one user submission.
///
/// Reaching a limited budget ends the submission with
/// [`InterpreterError::StepLimit`]. The turn is still recorded, and the agent
/// is left awaiting the next user message rather than mid-step, so the next
/// submission continues the conversation normally.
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
                write!(
                    formatter,
                    "model step limit reached after {limit} {noun} (--max-steps {limit})"
                )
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

impl InterpreterError {
    /// Classifies the turn this error ended, separating a user cancellation
    /// from every other failure.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::interpreter::{InterpreterError, TurnOutcome};
    ///
    /// let error = InterpreterError::StepLimit { limit: 1 };
    /// assert_eq!(error.turn_outcome(), TurnOutcome::Failed);
    /// ```
    #[must_use]
    pub const fn turn_outcome(&self) -> TurnOutcome {
        match self {
            Self::Agent(CodingAgentError::Model(ModelError::Cancelled)) => TurnOutcome::Cancelled,
            Self::Agent(_)
            | Self::StepLimit { limit: _ }
            | Self::Session(_)
            | Self::UserShell { message: _ } => TurnOutcome::Failed,
        }
    }
}

/// Drives one stateful [`CodingAgent<M>`] from user-interface-independent requests.
///
/// The interpreter owns the numbered transcript, optional persistence, and the
/// process-boundary host; a user interface only submits requests and renders
/// the events they produce.
pub struct Interpreter<M>
where
    M: ConversationModel,
{
    agent: CodingAgent<M>,
    step_budget: StepBudget,
    cancellation: Arc<AtomicBool>,
    sessions: SessionCoordinator<M>,
    host: Box<dyn InterpreterHost>,
}

impl<M> Interpreter<M>
where
    M: ConversationModel,
{
    /// Creates a backend around one interactive coding-agent session.
    ///
    /// An unlimited budget lets the agent run until completion or cancellation.
    /// A limited budget bounds model/tool cycles for each user submission.
    ///
    /// The interpreter starts with a [`DetachedHost`], so headless use needs
    /// no host: only an interface that attaches shells, diffs, or a pager to
    /// a terminal calls [`Interpreter::with_host`].
    ///
    /// [`DetachedHost`]: super::DetachedHost
    #[must_use]
    pub fn new(agent: CodingAgent<M>, step_budget: StepBudget) -> Self {
        Self {
            agent,
            step_budget,
            cancellation: Arc::new(AtomicBool::new(false)),
            sessions: SessionCoordinator::new(),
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
        agent: CodingAgent<M>,
        step_budget: StepBudget,
        factory: impl FnMut() -> Result<CodingAgent<M>, String> + 'static,
    ) -> Self {
        let mut backend = Self::new(agent, step_budget);
        backend.sessions.set_factory(factory);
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
        self.sessions.configure_fresh_store(path.into(), None);
        self
    }

    /// Attaches a store lazily under a chosen session name; nothing is written
    /// until the first recorded event.
    #[must_use]
    pub fn with_fresh_named_session_store(
        mut self,
        path: impl Into<PathBuf>,
        name: String,
    ) -> Self {
        self.sessions.configure_fresh_store(path.into(), Some(name));
        self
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
        self.sessions.open_store(&mut self.agent, path, selection)?;
        Ok(self)
    }

    /// Returns the underlying agent for inspection and tests.
    #[must_use]
    pub const fn agent(&self) -> &CodingAgent<M> {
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
        self.sessions.next_turn()
    }

    /// Returns the active named branch.
    #[must_use]
    pub fn session_name(&self) -> &str {
        self.sessions.name()
    }

    /// Returns the active session's name, or its id when unnamed.
    #[must_use]
    pub fn session_display_name(&self) -> &str {
        self.sessions.display_name()
    }

    /// Processes one input and emits structured output in display order.
    ///
    /// The call blocks the calling thread until the request completes or is
    /// cancelled, and `emit` runs on that same thread for every event: the
    /// agent's model and tool work happens on a scoped worker, but its events
    /// are pumped back here so rendering never races the interpreter. `emit`
    /// is therefore not required to be [`Send`], and an interface that must
    /// stay responsive while a turn runs owns that threading itself, for
    /// example by calling `submit` from a dedicated interpreter thread.
    ///
    /// # Errors
    ///
    /// Returns an interpreter error when model generation or capability
    /// execution cannot safely continue.
    pub fn submit(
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

    /// Requests cooperative cancellation of the active model generation.
    pub fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::SeqCst);
    }
}

impl<M> SessionHost for Interpreter<M>
where
    M: ConversationModel,
{
    fn submit(
        &mut self,
        request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        Interpreter::submit(self, request, emit)
    }

    fn cancel(&mut self) {
        Interpreter::cancel(self);
    }

    fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Interpreter::cancellation_flag(self)
    }

    fn skill_names(&self) -> Vec<String> {
        Interpreter::skill_names(self)
    }

    fn next_turn(&self) -> u64 {
        Interpreter::next_turn(self)
    }

    fn session_name(&self) -> &str {
        Interpreter::session_name(self)
    }

    fn session_display_name(&self) -> &str {
        Interpreter::session_display_name(self)
    }
}

impl<M> Interpreter<M>
where
    M: ConversationModel,
{
    /// Runs one numbered submission between its `TurnStarted` and
    /// `TurnFinished` events.
    ///
    /// `run` reports the model/tool steps it used through its counter so the
    /// closing event is accurate even when the turn ends in an error.
    fn numbered_turn(
        &mut self,
        input: String,
        emit: &mut dyn FnMut(InterpreterEvent),
        run: impl FnOnce(
            &mut Self,
            &mut dyn FnMut(InterpreterEvent),
            &mut usize,
        ) -> Result<(), InterpreterError>,
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let turn = self.sessions.next_turn();
        let started = Instant::now();
        emit(InterpreterEvent::TurnStarted { turn, input });
        let mut steps = 0_usize;
        let result = run(self, emit, &mut steps);
        let outcome = match &result {
            Ok(()) => TurnOutcome::Succeeded,
            Err(error) => error.turn_outcome(),
        };
        emit(InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis: elapsed_millis(started),
        });
        result.map(|()| InterpreterOutcome::Continue)
    }

    fn text(
        &mut self,
        text: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let input = SessionInput::Text(text.clone());
        self.numbered_turn(input.display(), emit, move |this, emit, steps| {
            this.run_text(text, input, emit, steps)
        })
    }

    fn run_text(
        &mut self,
        text: String,
        input: SessionInput,
        emit: &mut dyn FnMut(InterpreterEvent),
        steps: &mut usize,
    ) -> Result<(), InterpreterError> {
        self.cancellation.store(false, Ordering::SeqCst);
        self.sessions
            .begin_write(&self.agent, &input, SessionRecording::Numbered)?;
        let cursor = self.agent.session_event_cursor();
        self.agent.abandon_turn()?;
        self.agent.submit_user(&text)?;
        let mut output = Vec::new();
        let maximum_steps = self.step_budget.maximum();
        loop {
            if maximum_steps == Some(*steps) {
                self.agent.abandon_turn()?;
                self.finish_turn(cursor, input, output)?;
                return Err(InterpreterError::StepLimit { limit: *steps });
            }
            *steps = steps.saturating_add(1);
            let AgentRun {
                result,
                streamed_text,
                deferred,
            } = self.run_step(emit, &mut output);
            self.render_deferred(deferred, emit, &mut output);
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.agent.abandon_turn()?;
                    self.finish_turn(cursor, input, output)?;
                    return Err(error);
                }
            };
            let CodingStepOutcome::Finished { message_index } = outcome else {
                continue;
            };
            let Some(message) = self.agent.assistant_text(message_index) else {
                return Err(InterpreterError::Agent(CodingAgentError::Conversation(
                    ConversationError::EmptyAssistantMessage,
                )));
            };
            if let Some(reconciled) = reconcile_streamed(message, &streamed_text) {
                emit_recorded(reconciled, emit, &mut output);
            }
            self.finish_turn(cursor, input, output)?;
            return Ok(());
        }
    }

    fn run_step(
        &mut self,
        emit: &mut dyn FnMut(InterpreterEvent),
        output: &mut Vec<RecordedOutput>,
    ) -> AgentRun<CodingStepOutcome> {
        let paths = known_paths(&self.agent);
        let sessions = &mut self.sessions;
        run_with_agent_events(
            &mut self.agent,
            Arc::clone(&self.cancellation),
            paths,
            emit,
            output,
            |event| sessions.checkpoint(event),
            |agent, sink| agent.step_with_events(sink),
        )
    }

    fn finish_turn(
        &mut self,
        cursor: usize,
        input: SessionInput,
        output: Vec<RecordedOutput>,
    ) -> Result<(), InterpreterError> {
        self.sessions.record(
            &mut self.agent,
            cursor,
            input,
            output,
            SessionRecording::Numbered,
        )
    }

    fn shell(
        &mut self,
        command: ShellInput,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match command {
            ShellInput::Inherited(invocation) => self.inherited_shell(invocation, emit),
            ShellInput::Captured(command) => self.captured_shell(command, emit),
        }
    }

    fn captured_shell(
        &mut self,
        command: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let input = SessionInput::Shell(ShellInput::Captured(command.clone()));
        self.numbered_turn(input.display(), emit, move |this, emit, _steps| {
            this.run_captured_shell(command, input, emit)
        })
    }

    fn run_captured_shell(
        &mut self,
        command: String,
        input: SessionInput,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        self.cancellation.store(false, Ordering::SeqCst);
        self.sessions
            .begin_write(&self.agent, &input, SessionRecording::Numbered)?;
        let cursor = self.agent.session_event_cursor();
        let mut output = Vec::new();
        let paths = known_paths(&self.agent);
        let action = Action::Bash(Bash {
            command: command.clone(),
            timeout_millis: None,
        });
        let sessions = &mut self.sessions;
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
            |event| sessions.checkpoint(event),
            move |agent, sink| agent.execute_user_action(action, sink),
        );
        result?;
        self.render_deferred(deferred, emit, &mut output);
        self.finish_turn(cursor, input, output)
    }

    fn inherited_shell(
        &mut self,
        invocation: UserShellInvocation,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let input = SessionInput::Shell(ShellInput::Inherited(invocation.clone()));
        self.numbered_turn(input.display(), emit, move |this, emit, _steps| {
            this.run_inherited_shell(invocation, input, emit)
        })
    }

    fn run_inherited_shell(
        &mut self,
        invocation: UserShellInvocation,
        input: SessionInput,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        self.sessions
            .begin_write(&self.agent, &input, SessionRecording::Numbered)?;
        let cursor = self.agent.session_event_cursor();
        let shell = self.host.shell_program();
        let display = match &invocation {
            UserShellInvocation::Interactive => shell.display().to_string(),
            UserShellInvocation::Command(command) => command.clone(),
        };
        let mut output = Vec::new();
        emit_recorded(RecordedOutput::ShellCommand(display), emit, &mut output);
        self.sessions.checkpoint_current(&self.agent)?;
        let status = self
            .host
            .run_shell(&invocation, self.agent.workspace_root())?;
        self.agent
            .record_user_shell(invocation.clone(), shell, status.exit_code())?;
        if let Some(status) = status.failure_message("shell") {
            emit_recorded(RecordedOutput::Status(status), emit, &mut output);
        }
        self.finish_turn(cursor, input, output)
    }

    fn diff(
        &mut self,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let input = SessionInput::Diff;
        self.sessions
            .begin_write(&self.agent, &input, SessionRecording::Transient)?;
        let cursor = self.agent.session_event_cursor();
        let mut output = Vec::new();
        if self.host.can_show_workspace_diff() {
            emit_recorded(
                RecordedOutput::ShellCommand("git diff --".to_owned()),
                emit,
                &mut output,
            );
            match self.host.show_workspace_diff(self.agent.workspace_root()) {
                Ok(status) => {
                    if let Some(status) = status.failure_message("git diff") {
                        emit_recorded(RecordedOutput::Status(status), emit, &mut output);
                    }
                }
                Err(error) => {
                    emit_recorded(RecordedOutput::Error(error.to_string()), emit, &mut output);
                }
            }
            self.sessions.record(
                &mut self.agent,
                cursor,
                input,
                output,
                SessionRecording::Transient,
            )?;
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
            |checkpoint| self.sessions.checkpoint(checkpoint),
            move |agent, sink| agent.execute_transient_action(action, sink),
        );
        result?;
        self.render_deferred(deferred, emit, &mut output);
        self.sessions.record(
            &mut self.agent,
            cursor,
            input,
            output,
            SessionRecording::Transient,
        )?;
        Ok(InterpreterOutcome::Continue)
    }

    fn command(
        &mut self,
        command: InterpreterCommand,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match command {
            InterpreterCommand::History => {
                let inspection = InterpreterInspection::History(self.inspector().history());
                self.emit_inspection(inspection, emit)?;
            }
            InterpreterCommand::Show(number) => self.show(number, emit)?,
            InterpreterCommand::Output(number) => self.output(number, emit)?,
            InterpreterCommand::Context => {
                let preview = self.agent.preview_prompt()?;
                let inspection = InterpreterInspection::Context(Box::new(
                    super::inspect::context_preview(&preview),
                ));
                self.emit_inspection(inspection, emit)?;
            }
            InterpreterCommand::Skills => {
                let inspection =
                    InterpreterInspection::Skills(Box::new(super::inspect::skill_inspection(
                        self.agent.skill_catalog(),
                        self.agent.active_skills(),
                    )));
                self.emit_inspection(inspection, emit)?;
            }
            InterpreterCommand::Request(turn) => self.request(turn, emit)?,
            InterpreterCommand::RequestDiff { before, after } => {
                self.request_diff(before, after, emit)?;
            }
            InterpreterCommand::Diff => return self.diff(emit),
            InterpreterCommand::Fork(number) => return self.fork(number, emit),
            InterpreterCommand::Sessions => {
                self.sessions.attach_pending(&self.agent)?;
                let inspection = InterpreterInspection::Sessions(self.sessions.sessions()?);
                self.emit_inspection(inspection, emit)?;
            }
            InterpreterCommand::Switch(session) => return self.switch(session, emit),
        }
        Ok(InterpreterOutcome::Continue)
    }

    fn inspector(
        &self,
    ) -> TranscriptInspector<
        '_,
        impl Fn(TranscriptEventId) -> Result<Vec<SessionEvent>, SessionError> + '_,
    > {
        TranscriptInspector::new(self.sessions.transcript(), |id| {
            self.sessions.entry_events(id)
        })
    }

    fn request(
        &mut self,
        turn: Option<u64>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let attempt = self.inspector().request(turn)?;
        let Some(attempt) = attempt else {
            let message = match turn {
                Some(turn) => format!("turn {turn} has no model request"),
                None => "no model request has been sent".to_owned(),
            };
            emit(InterpreterEvent::Error(message));
            return Ok(());
        };
        let turn = turn.unwrap_or_else(|| self.sessions.next_turn().saturating_sub(1));
        self.emit_inspection(
            InterpreterInspection::Request(Box::new(super::inspect::request_inspection(
                turn, &attempt,
            ))),
            emit,
        )?;
        Ok(())
    }

    fn request_diff(
        &mut self,
        before: u64,
        after: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let before_attempt = self.inspector().request(Some(before))?;
        let after_attempt = self.inspector().request(Some(after))?;
        let Some(before_attempt) = before_attempt else {
            emit(InterpreterEvent::Error(format!(
                "turn {before} has no model request"
            )));
            return Ok(());
        };
        let Some(after_attempt) = after_attempt else {
            emit(InterpreterEvent::Error(format!(
                "turn {after} has no model request"
            )));
            return Ok(());
        };
        self.emit_inspection(
            InterpreterInspection::RequestDiff {
                before: Box::new(super::inspect::request_inspection(before, &before_attempt)),
                after: Box::new(super::inspect::request_inspection(after, &after_attempt)),
            },
            emit,
        )?;
        Ok(())
    }

    fn show(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(turn) = self.inspector().turn(number) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        self.emit_inspection(InterpreterInspection::Turn(Box::new(turn)), emit)
    }

    fn output(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(output) = self.inspector().command_output(number)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        self.emit_inspection(InterpreterInspection::CommandOutput(Box::new(output)), emit)
    }

    fn emit_inspection(
        &mut self,
        inspection: InterpreterInspection,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        if !self.host.present_inspection(&inspection)? {
            emit(InterpreterEvent::Inspection(inspection));
        }
        Ok(())
    }

    fn render_deferred(
        &self,
        observations: Vec<Observation>,
        emit: &mut dyn FnMut(InterpreterEvent),
        output: &mut Vec<RecordedOutput>,
    ) {
        let paths = known_paths(&self.agent);
        for observation in observations {
            if let Some(event) = deferred_output(&observation, &paths) {
                emit_recorded(event, emit, output);
            }
        }
    }

    fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let Some(name) = self.sessions.fork(&mut self.agent, number)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(InterpreterOutcome::Continue);
        };
        emit(InterpreterEvent::Notice(format!(
            "forked context from turn {number} as {name} · workspace shared"
        )));
        Ok(InterpreterOutcome::SessionChanged(name))
    }

    fn switch(
        &mut self,
        session: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match self.sessions.switch(&mut self.agent, &session)? {
            SessionSwitch::Rejected(message) => {
                emit(InterpreterEvent::Error(message));
                Ok(InterpreterOutcome::Continue)
            }
            SessionSwitch::Unchanged(display_name) => {
                emit(InterpreterEvent::Notice(format!(
                    "{display_name} is already current"
                )));
                Ok(InterpreterOutcome::Continue)
            }
            SessionSwitch::Changed { id, display_name } => {
                emit(InterpreterEvent::Notice(format!(
                    "switched to {display_name} · workspace shared"
                )));
                Ok(InterpreterOutcome::SessionChanged(id))
            }
        }
    }
}

/// Emits whatever part of the final message streaming did not already show.
fn reconcile_streamed(message: &str, streamed: &str) -> Option<RecordedOutput> {
    if streamed.is_empty() {
        return Some(RecordedOutput::AssistantText(message.to_owned()));
    }
    match message.strip_prefix(streamed) {
        Some("") => None,
        Some(suffix) => Some(RecordedOutput::AssistantDelta(suffix.to_owned())),
        None => Some(RecordedOutput::AssistantText(message.to_owned())),
    }
}

pub(super) fn emit_recorded(
    output: RecordedOutput,
    emit: &mut dyn FnMut(InterpreterEvent),
    recorded: &mut Vec<RecordedOutput>,
) {
    recorded.push(output.clone());
    emit(output.into());
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
