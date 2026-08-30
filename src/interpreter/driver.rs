//! Connects structured interpreter requests to the interactive coding runtime.

use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::provider::model::ConversationModel;
use crate::runtime::agent::{
    AgentEnvironment, CodingAgent, CodingAgentError, CodingStepOutcome, UserShellInvocation,
};
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::ModelAttempt;
use crate::semantic::action::{Action, Bash};
use crate::semantic::observation::Observation;
use crate::session::SessionError;

use super::activity::{AgentRun, run_with_agent_events};
use super::host::{DetachedHost, HostError, InterpreterHost};
use super::projection::*;
use super::session::{SessionCoordinator, SessionRecording, SessionStoreSelection, SessionSwitch};
use super::{
    CommandOutputInspection, ContextInspection, InterpreterCommand, InterpreterEvent,
    InterpreterInspection, InterpreterOutcome, InterpreterRequest, ShellInput as UserShellCommand,
    SkillInspection, TurnInspection, TurnSummary,
};
use crate::session::output::RecordedOutput;
use crate::session::transcript::SessionInput;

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

/// Runs the terminal workflow against one stateful [`CodingAgent<M, T>`].
pub struct Interpreter<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    agent: CodingAgent<M, T>,
    step_budget: StepBudget,
    cancellation: Arc<AtomicBool>,
    sessions: SessionCoordinator<M, T>,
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
        agent: CodingAgent<M, T>,
        step_budget: StepBudget,
        factory: impl FnMut() -> Result<CodingAgent<M, T>, String> + 'static,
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
        self.sessions.configure_fresh_store(path, name);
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
        self.sessions.next_turn()
    }

    /// Returns the active named branch.
    #[must_use]
    pub fn session_name(&self) -> &str {
        self.sessions.name()
    }

    pub(crate) fn session_display_name(&self) -> &str {
        self.sessions.display_name()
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
        self.sessions.attach_pending(&self.agent)?;
        let mut output = Vec::new();
        let maximum_steps = self.step_budget.maximum();
        let mut steps = 0_usize;
        loop {
            if maximum_steps == Some(steps) {
                self.agent.abandon_turn()?;
                self.sessions.record(
                    &mut self.agent,
                    cursor,
                    SessionInput::Text(text),
                    output,
                    SessionRecording::Numbered,
                )?;
                return Err(InterpreterError::StepLimit { limit: steps });
            }
            steps = steps.saturating_add(1);
            let paths = known_paths(&self.agent);
            let sessions = &mut self.sessions;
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
                |event| sessions.checkpoint(event),
                |agent, sink| agent.step_with_events(sink),
            );
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    self.render_deferred(deferred, emit, &mut output);
                    self.agent.abandon_turn()?;
                    self.sessions.record(
                        &mut self.agent,
                        cursor,
                        SessionInput::Text(text),
                        output,
                        SessionRecording::Numbered,
                    )?;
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
                    self.sessions.record(
                        &mut self.agent,
                        cursor,
                        SessionInput::Text(text),
                        output,
                        SessionRecording::Numbered,
                    )?;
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
        self.sessions.attach_pending(&self.agent)?;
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
        self.sessions.record(
            &mut self.agent,
            cursor,
            SessionInput::Shell(UserShellCommand::Captured(command)),
            output,
            SessionRecording::Numbered,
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
        self.sessions.record(
            &mut self.agent,
            cursor,
            SessionInput::Shell(UserShellCommand::Inherited(invocation)),
            output,
            SessionRecording::Numbered,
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
            self.sessions.record(
                &mut self.agent,
                cursor,
                SessionInput::Diff,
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
            |_event| Ok(()),
            move |agent, sink| agent.execute_transient_action(action, sink),
        );
        result?;
        self.render_deferred(deferred, emit, &mut output);
        self.sessions.record(
            &mut self.agent,
            cursor,
            SessionInput::Diff,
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
                let inspection = InterpreterInspection::History(self.history());
                self.emit_inspection(inspection, emit)?;
            }
            InterpreterCommand::Show(number) => self.show(number, emit)?,
            InterpreterCommand::Output(number) => self.output(number, emit)?,
            InterpreterCommand::Context => {
                let preview = self.agent.preview_prompt()?;
                let prompt = preview.prompt();
                let inspection = InterpreterInspection::Context(Box::new(ContextInspection {
                    system_prompt: prompt.system_prompt().to_owned(),
                    messages: prompt.conversation().messages().to_vec(),
                    tools: prompt.tools().to_vec(),
                    action_domain: preview.action_domain().clone(),
                    schema_mode: preview.schema_mode(),
                    estimated_input_tokens: preview.estimated_input_tokens(),
                }));
                self.emit_inspection(inspection, emit)?;
            }
            InterpreterCommand::Skills => {
                let inspection = InterpreterInspection::Skills(Box::new(SkillInspection {
                    catalog: self.agent.skill_catalog().clone(),
                    active: self.agent.active_skills().to_vec(),
                }));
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
    fn request(
        &mut self,
        turn: Option<u64>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let attempt = self.request_attempt(turn)?;
        let Some(attempt) = attempt else {
            let message = match turn {
                Some(turn) => format!("turn {turn} has no model request"),
                None => "no model request has been sent".to_owned(),
            };
            emit(InterpreterEvent::Error(message));
            return Ok(());
        };
        self.emit_inspection(InterpreterInspection::Request(Box::new(attempt)), emit)?;
        Ok(())
    }

    fn request_diff(
        &mut self,
        before: u64,
        after: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let before_attempt = self.request_attempt(Some(before))?;
        let after_attempt = self.request_attempt(Some(after))?;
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
                before: Box::new(before_attempt),
                after: Box::new(after_attempt),
            },
            emit,
        )?;
        Ok(())
    }

    fn request_attempt(&self, turn: Option<u64>) -> Result<Option<ModelAttempt>, InterpreterError> {
        if let Some(turn) = turn {
            let Some(id) = self.sessions.transcript().event_at_active_turn(turn) else {
                return Ok(None);
            };
            let events = self.sessions.entry_events(id)?;
            return Ok(last_model_attempt(&events));
        }
        let transcript = self.sessions.transcript();
        let mut lineage = transcript.lineage(transcript.active_head());
        while let Some(id) = lineage.pop() {
            let events = self.sessions.entry_events(id)?;
            if let Some(attempt) = last_model_attempt(&events) {
                return Ok(Some(attempt));
            }
        }
        Ok(None)
    }

    fn history(&self) -> Vec<TurnSummary> {
        let mut history = Vec::new();
        for event in self.sessions.transcript().active_events() {
            let Some(turn) = event.turn else {
                continue;
            };
            history.push(TurnSummary {
                turn,
                input: event.input.display(),
            });
        }
        history
    }

    fn show(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(id) = self.sessions.transcript().event_at_active_turn(number) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let Some(event) = self.sessions.transcript().event(id) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let Some(turn) = event.turn else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let inspection = InterpreterInspection::Turn(Box::new(TurnInspection {
            turn,
            input: event.input.display(),
            output: event.output.clone(),
        }));
        self.emit_inspection(inspection, emit)
    }

    fn output(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let Some(id) = self.sessions.transcript().event_at_active_turn(number) else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        let events = self.sessions.entry_events(id)?;
        let mut commands = Vec::new();
        for command in command_observations(&events) {
            commands.push(command.clone());
        }
        self.emit_inspection(
            InterpreterInspection::CommandOutput(Box::new(CommandOutputInspection {
                turn: number,
                commands,
            })),
            emit,
        )?;
        Ok(())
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
        for observation in observations {
            let event = render_observation(&observation, &known_paths(&self.agent));
            if let Some(event) = event {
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

fn last_model_attempt(events: &[SessionEvent]) -> Option<ModelAttempt> {
    for event in events.iter().rev() {
        let SessionEvent::ModelAttemptPrepared(attempt) = event else {
            continue;
        };
        return Some(attempt.clone());
    }
    None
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

pub(super) fn emit_recorded(
    output: RecordedOutput,
    emit: &mut dyn FnMut(InterpreterEvent),
    recorded: &mut Vec<RecordedOutput>,
) {
    recorded.push(output.clone());
    emit(output.into());
}
