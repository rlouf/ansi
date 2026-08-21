//! Runs a profile-selected conversation-first coding loop.
//!
//! The conversation owns each large payload exactly once. The trace is an
//! append-only journal of message indexes, prefix digests, and small metadata;
//! it never snapshots the cumulative transcript.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::capability::{CapabilityErrorCode, CapabilityInvocation, CapabilityOutcome};
use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationCursor, ConversationError, ConversationMessage,
    ToolCall, ToolResultMessage, UserMessage,
};
use crate::provider::model::{
    CancellationToken, ConversationModel, ConversationModelOutput, ModelError, ModelEvent,
    ModelEventSink, ModelRequestMetadata, ModelRequestMode, ModelTiming, ModelToolDefinition,
    ModelUsage,
};
use crate::semantic::action::Action;
use crate::semantic::contract::{ActionContract, build_contract};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;
use crate::surface::compiler::{
    ActionCompiler, CompileError, CompiledSurface, ConstraintMode, UnconstrainedCompiler,
};
use crate::surface::lowering::{
    AuthorizedInvocation, authorize_invocation, lower_invocation, render_observation,
};
use crate::surface::presentation::{ModelResultErrorCode, ModelSurface, ModelVisibleResult};
use crate::surface::profile::ModelProfile;
use crate::world::filesystem::{FilesystemProvider, FilesystemWorld};
use crate::world::{World, WorldError};

use super::session::{DurableSessionEvent, SessionJournal, SessionProjection};
use super::trajectory::{ActionExecutionTrace, Trajectory, TurnTrace};

const TEXT_CALL_ID_PREFIX: &str = "presentation_text_";

const DEFAULT_MODEL_ATTEMPTS: usize = 3;
const DEFAULT_TOOL_CALLS_PER_TURN: usize = 16;

struct TurnCompletion {
    request_metadata: ModelRequestMetadata,
    assistant_message_index: usize,
    usage: Option<ModelUsage>,
    timing: Option<ModelTiming>,
}

/// The small Pi-style instruction used by the packaged coding agent.
#[must_use]
pub fn default_system_prompt(workspace_root: &Path) -> String {
    ModelProfile::default().system_prompt(workspace_root)
}

/// Bounds retries and per-turn tool execution without expanding tool authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryConfig {
    model_attempts_per_turn: NonZeroUsize,
    tool_calls_per_turn: NonZeroUsize,
}

impl RecoveryConfig {
    /// Creates explicit nonzero model-attempt and tool-call bounds.
    #[must_use]
    pub const fn new(
        model_attempts_per_turn: NonZeroUsize,
        tool_calls_per_turn: NonZeroUsize,
    ) -> Self {
        Self {
            model_attempts_per_turn,
            tool_calls_per_turn,
        }
    }

    /// Returns the maximum provider attempts made for one settled transcript.
    #[must_use]
    pub const fn model_attempts_per_turn(self) -> usize {
        self.model_attempts_per_turn.get()
    }

    /// Returns the maximum calls executed from one assistant message.
    #[must_use]
    pub const fn tool_calls_per_turn(self) -> usize {
        self.tool_calls_per_turn.get()
    }
}

impl Default for RecoveryConfig {
    fn default() -> Self {
        Self::new(
            NonZeroUsize::new(DEFAULT_MODEL_ATTEMPTS).unwrap_or(NonZeroUsize::MIN),
            NonZeroUsize::new(DEFAULT_TOOL_CALLS_PER_TURN).unwrap_or(NonZeroUsize::MIN),
        )
    }
}

/// One payload-free event in the coding-agent execution journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodingTraceEvent {
    /// Records a failed provider attempt against an unchanged conversation.
    ModelAttemptFailed {
        /// Identifies the user-visible agent turn.
        turn: usize,
        /// Identifies the attempt within that turn.
        attempt: usize,
        /// Commits to the exact settled conversation sent to the provider.
        conversation: ConversationCursor,
        /// Indicates whether another attempt is safe and configured.
        retryable: bool,
        /// Stores bounded diagnostic text, never transcript content.
        error: String,
    },
    /// Records an assistant message by its index in the sole conversation store.
    AssistantAppended {
        /// Identifies the user-visible agent turn.
        turn: usize,
        /// Identifies the successful provider attempt.
        attempt: usize,
        /// Commits to the prefix before generation.
        before: ConversationCursor,
        /// Commits to the prefix including the assistant message.
        after: ConversationCursor,
        /// Locates the assistant message in the conversation.
        message_index: usize,
        /// Stores the number of calls without copying any call arguments.
        tool_call_count: usize,
        /// Marks a text-only assistant response.
        terminal: bool,
        /// Preserves small provider usage metadata.
        usage: Option<ModelUsage>,
        /// Preserves small provider timing metadata.
        timing: Option<ModelTiming>,
    },
    /// Records one tool result through conversation indexes rather than payload copies.
    ToolResultAppended {
        /// Identifies the user-visible agent turn.
        turn: usize,
        /// Locates the assistant message that requested the call.
        assistant_message_index: usize,
        /// Locates the call inside that assistant message.
        call_index: usize,
        /// Locates the sole stored result message.
        result_message_index: usize,
        /// Marks normal recoverable tool failure.
        is_error: bool,
        /// Stores the typed failure category when one exists.
        error_code: Option<ModelResultErrorCode>,
    },
}

/// Reports whether one assistant generation needs another model turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodingStepOutcome {
    /// Every requested tool received a result and generation should continue.
    Continue {
        /// Stores the number of correlated results appended.
        tool_results: usize,
        /// Stores how many of those results were recoverable errors.
        tool_errors: usize,
    },
    /// A text-only assistant response completed the task.
    Finished {
        /// Locates the terminal assistant message in the conversation.
        message_index: usize,
    },
}

/// Identifies whether an interactive agent can accept another user message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentState {
    /// Indicates that the current user request still needs model work.
    Running,
    /// Indicates that the previous request ended with a terminal response.
    AwaitingUser,
}

/// Stores the provider-neutral state required to resume an agent session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingAgentSnapshot {
    pub(crate) workspace_root: PathBuf,
    pub(crate) profile_identity: String,
    pub(crate) conversation: Conversation,
    pub(crate) knowledge: KnowledgeState,
    pub(crate) trace: Vec<CodingTraceEvent>,
    pub(crate) trajectory: Trajectory,
    pub(crate) user_actions: Vec<UserActionTrace>,
    pub(crate) turns: usize,
    pub(crate) state: AgentState,
}

/// Identifies one append-only prefix of resumable agent state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingAgentCursor {
    workspace_root: PathBuf,
    profile_identity: String,
    conversation: ConversationCursor,
    trace_events: usize,
    trajectory_turns: usize,
    user_actions: usize,
}

/// Stores the state appended after one [`CodingAgentCursor`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodingAgentDelta {
    pub(crate) base: CodingAgentCursor,
    pub(crate) messages: Vec<ConversationMessage>,
    pub(crate) trace: Vec<CodingTraceEvent>,
    pub(crate) trajectory: Vec<TurnTrace>,
    pub(crate) user_actions: Vec<UserActionTrace>,
    pub(crate) turns: usize,
    pub(crate) state: AgentState,
}

impl CodingAgentDelta {
    pub(crate) fn command_observations(
        &self,
    ) -> Vec<&crate::semantic::observation::CommandFinished> {
        let mut commands = Vec::new();
        for turn in &self.trajectory {
            for observation in &turn.observations {
                if let Observation::CommandFinished(command) = observation {
                    commands.push(command);
                }
            }
        }
        for action in &self.user_actions {
            for observation in action.observations() {
                if let Observation::CommandFinished(command) = observation {
                    commands.push(command);
                }
            }
        }
        commands
    }
}

/// Identifies a human shell process that runs outside the model action DSL.
///
/// # Examples
///
/// ```
/// use ansi::runtime::agent::UserShellInvocation;
///
/// let invocation = UserShellInvocation::Command("cargo test".to_owned());
/// assert_eq!(invocation, UserShellInvocation::Command("cargo test".to_owned()));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserShellInvocation {
    /// Opens the configured shell as an interactive subprocess.
    Interactive,
    /// Runs one command through the configured shell.
    Command(String),
}

/// Records one explicit user action and every authoritative observation it produced.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use ansi::runtime::agent::{UserActionTrace, UserShellInvocation};
///
/// let trace = UserActionTrace::UserShell {
///     invocation: UserShellInvocation::Interactive,
///     shell: PathBuf::from("/bin/sh"),
///     exit_code: Some(0),
///     observations: Vec::new(),
/// };
/// let _ = trace;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserActionTrace {
    /// Records a captured canonical action whose result enters model context.
    Semantic {
        /// Stores the canonical action executed through the session world.
        action: Action,
        /// Stores the primary result and any authoritative refresh observation.
        observations: Vec<Observation>,
        /// Locates the user-role context message appended for the next model turn.
        context_message_index: usize,
    },
    /// Records an inherited human shell process and its workspace refresh.
    UserShell {
        /// Stores whether the user opened a subshell or supplied one command.
        invocation: UserShellInvocation,
        /// Stores the shell executable selected from the user's environment.
        shell: PathBuf,
        /// Stores the process exit code, or [`None`] when terminated by signal.
        exit_code: Option<i32>,
        /// Stores the authoritative workspace refresh after the process exits.
        observations: Vec<Observation>,
    },
}

impl UserActionTrace {
    fn observations(&self) -> &[Observation] {
        match self {
            Self::Semantic {
                action: _action,
                observations,
                context_message_index: _context_message_index,
            } => observations,
            Self::UserShell {
                invocation: _invocation,
                shell: _shell,
                exit_code: _exit_code,
                observations,
            } => observations,
        }
    }
}

/// Describes the exact provider request prefix for the next user turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInvocationPreview {
    system_prompt: String,
    messages: Vec<ConversationMessage>,
    tools: Vec<ModelToolDefinition>,
    contract: ActionContract,
    constraint_mode: ConstraintMode,
    estimated_input_tokens: usize,
}

impl ModelInvocationPreview {
    /// Returns the complete system prompt supplied separately to the provider.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Returns the selected conversation prefix in provider-neutral form.
    #[must_use]
    pub fn messages(&self) -> &[ConversationMessage] {
        &self.messages
    }

    /// Returns the exact compiled capability definitions for the next turn.
    #[must_use]
    pub fn tools(&self) -> &[ModelToolDefinition] {
        &self.tools
    }

    /// Returns the exact knowledge-derived semantic action contract.
    #[must_use]
    pub const fn contract(&self) -> &ActionContract {
        &self.contract
    }

    /// Returns the generation constraint mode selected by the compiler.
    #[must_use]
    pub const fn constraint_mode(&self) -> ConstraintMode {
        self.constraint_mode
    }

    /// Returns a four-characters-per-token estimate for the serialized request.
    #[must_use]
    pub const fn estimated_input_tokens(&self) -> usize {
        self.estimated_input_tokens
    }
}

/// Represents transient activity emitted while an agent step runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodingAgentEvent {
    /// Reports that one provider attempt has started.
    ModelStarted {
        /// Identifies the attempt within the current model turn.
        attempt: usize,
    },
    /// Reports that one provider attempt has returned.
    ModelFinished {
        /// Identifies the attempt within the current model turn.
        attempt: usize,
        /// Stores measured request time independently of provider metadata.
        elapsed_millis: u64,
    },
    /// Contains one genuine assistant-text fragment from the model stream.
    AssistantDelta(String),
    /// Reports an action immediately before it is executed.
    ActionStarted(Action),
    /// Reports an authoritative observation immediately after execution.
    Observation(crate::semantic::observation::Observation),
    /// Reports a custom capability immediately before it is executed.
    CapabilityStarted(CapabilityInvocation),
    /// Reports a recoverable failed model attempt.
    ModelRetry {
        /// Stores the failed attempt number.
        attempt: usize,
        /// Stores the bounded provider diagnostic.
        error: String,
    },
}

/// Receives transient coding-agent activity during one step.
pub trait CodingAgentEventSink {
    /// Handles one event before execution continues.
    fn emit(&mut self, event: CodingAgentEvent);

    /// Returns the cooperative token for the active model generation.
    fn cancellation_token(&self) -> CancellationToken {
        CancellationToken::new()
    }

    /// Returns whether the caller can display genuine model deltas.
    fn wants_model_streaming(&self) -> bool {
        false
    }
}

struct IgnoreCodingAgentEvents;

impl CodingAgentEventSink for IgnoreCodingAgentEvents {
    fn emit(&mut self, _event: CodingAgentEvent) {}
}

struct AgentModelEventSink<'a> {
    sink: &'a mut dyn CodingAgentEventSink,
}

impl ModelEventSink for AgentModelEventSink<'_> {
    fn emit(&mut self, event: ModelEvent) {
        match event {
            ModelEvent::AssistantTextDelta(text) => {
                self.sink.emit(CodingAgentEvent::AssistantDelta(text));
            }
        }
    }
}

/// Reports a fatal coding-loop failure after safe recovery is exhausted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodingAgentError {
    /// Reports an internal conversation protocol violation.
    Conversation(ConversationError),
    /// Reports a permanent model adapter failure.
    Model(ModelError),
    /// Reports bounded retry exhaustion against one unchanged transcript.
    ModelRetriesExhausted {
        /// Stores the number of failed provider attempts.
        attempts: usize,
        /// Stores the last failure returned by the adapter or validator.
        last_error: ModelError,
    },
    /// Reports failure while refreshing authoritative ambient knowledge.
    Observation {
        /// Stable execution failure category.
        code: ModelResultErrorCode,
        /// Bounded diagnostic returned by the observing executor.
        message: String,
    },
    /// Reports failure to compile the exact turn's model surface.
    Compilation(CompileError),
    /// Reports a method call that is invalid in the current interactive state.
    InvalidState {
        /// Stores the state required by the attempted operation.
        expected: AgentState,
        /// Stores the actual state when the operation was attempted.
        actual: AgentState,
    },
    /// Reports a snapshot created for a different workspace or profile.
    SnapshotMismatch {
        /// Stores a bounded mismatch diagnostic.
        message: String,
    },
}

impl fmt::Display for CodingAgentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conversation(error) => write!(formatter, "conversation protocol failed: {error}"),
            Self::Model(error) => error.fmt(formatter),
            Self::ModelRetriesExhausted {
                attempts,
                last_error,
            } => write!(
                formatter,
                "model generation failed after {attempts} attempts: {last_error}"
            ),
            Self::Observation { code, message } => {
                write!(
                    formatter,
                    "workspace observation failed ({code:?}): {message}"
                )
            }
            Self::Compilation(error) => write!(formatter, "surface compilation failed: {error}"),
            Self::InvalidState { expected, actual } => write!(
                formatter,
                "agent state is {actual:?}; operation requires {expected:?}"
            ),
            Self::SnapshotMismatch { message } => {
                write!(formatter, "cannot restore agent snapshot: {message}")
            }
        }
    }
}

impl Error for CodingAgentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Conversation(error) => Some(error),
            Self::Model(error) => Some(error),
            Self::ModelRetriesExhausted {
                attempts: _attempts,
                last_error,
            } => Some(last_error),
            Self::Observation { .. } => None,
            Self::Compilation(error) => Some(error),
            Self::InvalidState {
                expected: _expected,
                actual: _actual,
            } => None,
            Self::SnapshotMismatch { message: _message } => None,
        }
    }
}

impl From<ConversationError> for CodingAgentError {
    fn from(error: ConversationError) -> Self {
        Self::Conversation(error)
    }
}

impl From<CompileError> for CodingAgentError {
    fn from(error: CompileError) -> Self {
        Self::Compilation(error)
    }
}

/// A stateful conversation agent with stateless model and tool adapters.
pub struct CodingAgent<M, T = FilesystemWorld> {
    model: M,
    tools: T,
    profile: ModelProfile,
    surface: ModelSurface,
    compiler: Arc<dyn ActionCompiler>,
    system_prompt: String,
    workspace_root: PathBuf,
    session: SessionJournal,
    recovery: RecoveryConfig,
    turn_actions: Vec<Action>,
    turn_observations: Vec<crate::semantic::observation::Observation>,
    turn_executions: Vec<ActionExecutionTrace>,
}

impl<M> CodingAgent<M, FilesystemWorld>
where
    M: ConversationModel,
{
    /// Starts a filesystem-backed session with the packaged Pi profile.
    pub fn new(
        model: M,
        tools: FilesystemWorld,
        task: impl Into<String>,
    ) -> Result<Self, ConversationError> {
        Self::with_profile(model, tools, task, ModelProfile::pi())
    }

    /// Starts a filesystem-backed session with an authored profile.
    ///
    /// Profile target validation normally happens in [`crate::HarnessBuilder::build`].
    /// This convenience constructor validates against the built-in provider.
    pub fn with_profile(
        model: M,
        tools: FilesystemWorld,
        task: impl Into<String>,
        profile: ModelProfile,
    ) -> Result<Self, ConversationError> {
        let registered = FilesystemProvider::contracts()
            .into_iter()
            .map(|contract| contract.id().clone())
            .collect::<BTreeSet<_>>();
        let surface = ModelSurface::compile(profile.bindings(), &registered)
            .expect("profile targets must belong to the built-in filesystem provider");
        let root = tools.root().to_path_buf();
        Self::from_session(model, tools, task, profile, surface, &root)
    }
}

impl<M, T> CodingAgent<M, T>
where
    M: ConversationModel,
    T: AgentEnvironment,
{
    pub(crate) fn from_session(
        model: M,
        tools: T,
        task: impl Into<String>,
        profile: ModelProfile,
        surface: ModelSurface,
        workspace_root: &Path,
    ) -> Result<Self, ConversationError> {
        let conversation = Conversation::new(task)?;
        Ok(Self::from_conversation(
            model,
            tools,
            profile,
            surface,
            workspace_root,
            conversation,
            AgentState::Running,
        ))
    }

    pub(crate) fn from_interactive_session(
        model: M,
        tools: T,
        profile: ModelProfile,
        surface: ModelSurface,
        workspace_root: &Path,
    ) -> Self {
        Self::from_conversation(
            model,
            tools,
            profile,
            surface,
            workspace_root,
            Conversation::empty(),
            AgentState::AwaitingUser,
        )
    }

    fn from_conversation(
        model: M,
        tools: T,
        profile: ModelProfile,
        surface: ModelSurface,
        workspace_root: &Path,
        conversation: Conversation,
        state: AgentState,
    ) -> Self {
        let system_prompt = profile.system_prompt(workspace_root);
        Self {
            model,
            tools,
            profile,
            surface,
            compiler: Arc::new(UnconstrainedCompiler::new()),
            system_prompt,
            workspace_root: workspace_root.to_path_buf(),
            session: SessionJournal::from_checkpoint(SessionProjection::from_checkpoint(
                conversation,
                KnowledgeState::new(),
                Vec::new(),
                Trajectory::new(),
                Vec::new(),
                0,
                state,
            )),
            recovery: RecoveryConfig::default(),
            turn_actions: Vec::new(),
            turn_observations: Vec::new(),
            turn_executions: Vec::new(),
        }
    }

    /// Replaces the system prompt without inserting a synthetic conversation turn.
    #[must_use]
    pub fn with_system_prompt(mut self, system_prompt: impl Into<String>) -> Self {
        self.system_prompt = system_prompt.into();
        self
    }

    /// Replaces bounded retry and per-turn execution limits.
    #[must_use]
    pub const fn with_recovery_config(mut self, recovery: RecoveryConfig) -> Self {
        self.recovery = recovery;
        self
    }

    /// Selects the generation compiler used for every exact-turn contract.
    #[must_use]
    pub fn with_compiler(mut self, compiler: impl ActionCompiler + 'static) -> Self {
        self.compiler = Arc::new(compiler);
        self
    }

    /// Generates one assistant turn and executes all of its correlated calls.
    ///
    /// Tool parsing and execution failures are appended as error results. Model
    /// transport and malformed-response failures retry the unchanged transcript
    /// only when classified as transient and within the configured bound.
    ///
    /// # Errors
    ///
    /// Returns a fatal model error, bounded retry exhaustion, or an internal
    /// conversation invariant failure.
    pub fn step(&mut self) -> Result<CodingStepOutcome, CodingAgentError> {
        let mut sink = IgnoreCodingAgentEvents;
        self.step_with_events(&mut sink)
    }

    /// Generates one assistant turn while emitting transient runtime activity.
    ///
    /// # Errors
    ///
    /// Returns a fatal model, compilation, observation, conversation, or state
    /// error. The agent remains safe to inspect after failure.
    pub fn step_with_events(
        &mut self,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<CodingStepOutcome, CodingAgentError> {
        if self.state() != AgentState::Running {
            return Err(CodingAgentError::InvalidState {
                expected: AgentState::Running,
                actual: self.state(),
            });
        }
        self.turn_actions.clear();
        self.turn_observations.clear();
        self.turn_executions.clear();
        self.refresh_knowledge()?;
        let turn = self.session.projection().turns().saturating_add(1);
        self.session
            .record_infallible(DurableSessionEvent::TurnStarted(turn));
        let before = self.conversation().cursor();
        let contract = self.action_contract();
        let compiled = self.compiler.compile(&self.surface, &contract)?;
        let attempts = self.recovery.model_attempts_per_turn();
        let request_mode = if sink.wants_model_streaming() {
            ModelRequestMode::Streaming
        } else {
            ModelRequestMode::Complete
        };
        let request_metadata = self.model.request_metadata(request_mode);

        let (attempt, usage, timing, tool_call_count) = loop {
            let attempt = self
                .session
                .projection()
                .trace()
                .iter()
                .rev()
                .take_while(|event| match event {
                    CodingTraceEvent::ModelAttemptFailed { turn: seen, .. } => *seen == turn,
                    _ => false,
                })
                .count()
                + 1;
            sink.emit(CodingAgentEvent::ModelStarted { attempt });
            let started = Instant::now();
            let cancellation = sink.cancellation_token();
            let mut model_sink = AgentModelEventSink { sink };
            let generated = self.model.generate_blocking(
                &self.system_prompt,
                self.session.projection().conversation(),
                compiled.definitions(),
                request_mode,
                &mut model_sink,
                cancellation,
            );
            let elapsed_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            sink.emit(CodingAgentEvent::ModelFinished {
                attempt,
                elapsed_millis,
            });
            match generated {
                Ok(output) => {
                    let ConversationModelOutput {
                        mut message,
                        usage,
                        timing,
                    } = output;
                    if !message.has_tool_calls() {
                        let content = message.content().to_owned();
                        if let Ok(Some(binding_index)) = self.surface.text_binding(&content) {
                            let name = self
                                .surface
                                .synthetic_name(binding_index)
                                .unwrap_or("presented_command");
                            message = AssistantMessage::new(
                                &content,
                                vec![ToolCall::new(
                                    format!("{TEXT_CALL_ID_PREFIX}{turn}_{attempt}"),
                                    name,
                                    serde_json::json!({"command": content}).to_string(),
                                )],
                            );
                        }
                    }
                    let tool_call_count = message.tool_calls().len();
                    let validation = self.session.record(DurableSessionEvent::MessageAppended(
                        ConversationMessage::Assistant(message),
                    ));
                    match validation {
                        Ok(()) => break (attempt, usage, timing, tool_call_count),
                        Err(error) => {
                            let model_error = ModelError::InvalidResponse {
                                message: format!(
                                    "assistant message violated conversation protocol: {error}"
                                ),
                            };
                            if let Some(failure) = self.record_model_failure(
                                turn,
                                attempt,
                                attempts,
                                before.clone(),
                                model_error.clone(),
                            ) {
                                return Err(failure);
                            }
                            sink.emit(CodingAgentEvent::ModelRetry {
                                attempt,
                                error: model_error.to_string(),
                            });
                        }
                    }
                }
                Err(error) => {
                    if let Some(failure) = self.record_model_failure(
                        turn,
                        attempt,
                        attempts,
                        before.clone(),
                        error.clone(),
                    ) {
                        return Err(failure);
                    }
                    sink.emit(CodingAgentEvent::ModelRetry {
                        attempt,
                        error: error.to_string(),
                    });
                }
            }
        };

        let assistant_message_index = self.conversation().messages().len() - 1;
        let terminal = tool_call_count == 0;
        self.session
            .record_infallible(DurableSessionEvent::TraceAppended(
                CodingTraceEvent::AssistantAppended {
                    turn,
                    attempt,
                    before: before.clone(),
                    after: self.conversation().cursor(),
                    message_index: assistant_message_index,
                    tool_call_count,
                    terminal,
                    usage: usage.clone(),
                    timing: timing.clone(),
                },
            ));
        if terminal {
            self.record_turn(
                turn,
                before,
                compiled,
                TurnCompletion {
                    request_metadata,
                    assistant_message_index,
                    usage,
                    timing,
                },
            );
            self.session
                .record_infallible(DurableSessionEvent::StateChanged(AgentState::AwaitingUser));
            return Ok(CodingStepOutcome::Finished {
                message_index: assistant_message_index,
            });
        }

        let mut tool_errors = 0;
        for call_index in 0..tool_call_count {
            let call = match &self.conversation().messages()[assistant_message_index] {
                ConversationMessage::Assistant(message) => message.tool_calls()[call_index].clone(),
                ConversationMessage::User(_) | ConversationMessage::ToolResult(_) => {
                    return Err(CodingAgentError::Conversation(
                        ConversationError::UnexpectedToolResult,
                    ));
                }
            };
            let execution = if call_index >= self.recovery.tool_calls_per_turn() {
                ModelVisibleResult::error(
                    ModelResultErrorCode::CallLimit,
                    format!(
                        "only {} tool calls may execute in one assistant turn",
                        self.recovery.tool_calls_per_turn()
                    ),
                )
            } else {
                self.execute_presented_call(&call, assistant_message_index, &contract, sink)
            };
            let is_error = execution.is_error();
            let error_code = execution.error_code();
            tool_errors += usize::from(is_error);
            let result =
                ToolResultMessage::new(call.id(), call.name(), execution.into_content(), is_error);
            let result_message_index = self.conversation().messages().len();
            self.session.record(DurableSessionEvent::MessageAppended(
                ConversationMessage::ToolResult(result),
            ))?;
            self.session
                .record_infallible(DurableSessionEvent::TraceAppended(
                    CodingTraceEvent::ToolResultAppended {
                        turn,
                        assistant_message_index,
                        call_index,
                        result_message_index,
                        is_error,
                        error_code,
                    },
                ));
        }
        self.record_turn(
            turn,
            before,
            compiled,
            TurnCompletion {
                request_metadata,
                assistant_message_index,
                usage,
                timing,
            },
        );
        Ok(CodingStepOutcome::Continue {
            tool_results: tool_call_count,
            tool_errors,
        })
    }

    /// Appends a user follow-up after a terminal assistant response.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::InvalidState`] unless the agent is awaiting
    /// input, or a conversation error when the message is blank.
    pub fn submit_user(&mut self, message: impl Into<String>) -> Result<(), CodingAgentError> {
        if self.state() != AgentState::AwaitingUser {
            return Err(CodingAgentError::InvalidState {
                expected: AgentState::AwaitingUser,
                actual: self.state(),
            });
        }
        self.session.record(DurableSessionEvent::MessageAppended(
            ConversationMessage::User(crate::provider::conversation::UserMessage::new(message)),
        ))?;
        self.session
            .record_infallible(DurableSessionEvent::StateChanged(AgentState::Running));
        Ok(())
    }

    /// Returns the current interactive lifecycle state.
    #[must_use]
    pub const fn state(&self) -> AgentState {
        self.session.projection().state()
    }

    /// Abandons an active generation before another user message is accepted.
    ///
    /// # Errors
    ///
    /// Returns a conversation error when an interrupted capability-call result
    /// is still required.
    pub fn abandon_turn(&mut self) -> Result<(), CodingAgentError> {
        if self.state() == AgentState::AwaitingUser {
            return Ok(());
        }
        if self.conversation().pending_tool_results() != 0 {
            return Err(CodingAgentError::Conversation(
                ConversationError::PendingToolResults,
            ));
        }
        self.session
            .record_infallible(DurableSessionEvent::StateChanged(AgentState::AwaitingUser));
        Ok(())
    }

    /// Captures the provider-neutral state needed to resume this session.
    #[must_use]
    pub fn snapshot(&self) -> CodingAgentSnapshot {
        CodingAgentSnapshot {
            workspace_root: self.workspace_root.clone(),
            profile_identity: self.profile.identity().as_str().to_owned(),
            conversation: self.conversation().clone(),
            knowledge: self.knowledge().clone(),
            trace: self.trace().to_vec(),
            trajectory: self.trajectory().clone(),
            user_actions: self.user_actions().to_vec(),
            turns: self.session.projection().turns(),
            state: self.state(),
        }
    }

    /// Returns a compact cursor for computing a later append-only delta.
    #[must_use]
    pub fn cursor(&self) -> CodingAgentCursor {
        CodingAgentCursor {
            workspace_root: self.workspace_root.clone(),
            profile_identity: self.profile.identity().as_str().to_owned(),
            conversation: self.conversation().cursor(),
            trace_events: self.trace().len(),
            trajectory_turns: self.trajectory().turns().len(),
            user_actions: self.user_actions().len(),
        }
    }

    /// Captures only the state appended after an earlier cursor.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::SnapshotMismatch`] when the cursor belongs
    /// to another session or is not a prefix of the current state.
    pub fn delta_since(
        &self,
        cursor: &CodingAgentCursor,
    ) -> Result<CodingAgentDelta, CodingAgentError> {
        self.validate_cursor(cursor)?;
        Ok(CodingAgentDelta {
            base: cursor.clone(),
            messages: self.conversation().messages()[cursor.conversation.message_count()..]
                .to_vec(),
            trace: self.trace()[cursor.trace_events..].to_vec(),
            trajectory: self.trajectory().turns()[cursor.trajectory_turns..].to_vec(),
            user_actions: self.user_actions()[cursor.user_actions..].to_vec(),
            turns: self.session.projection().turns(),
            state: self.state(),
        })
    }

    /// Applies one append-only delta to a matching agent prefix.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::SnapshotMismatch`] when the delta does not
    /// extend the current session prefix, or a conversation error when its
    /// appended messages violate the provider-neutral protocol.
    pub fn apply_delta(&mut self, delta: CodingAgentDelta) -> Result<(), CodingAgentError> {
        if self.cursor() != delta.base {
            return Err(CodingAgentError::SnapshotMismatch {
                message: "delta base does not match the current agent prefix".to_owned(),
            });
        }
        if !delta.trajectory.is_empty() && !delta.user_actions.is_empty() {
            return Err(CodingAgentError::SnapshotMismatch {
                message: "one delta cannot mix model turns with explicit user actions".to_owned(),
            });
        }
        for message in delta.messages {
            self.session
                .record(DurableSessionEvent::MessageAppended(message))?;
        }
        for turn in &delta.trajectory {
            for observation in &turn.observations {
                self.session
                    .record_infallible(DurableSessionEvent::KnowledgeObserved(observation.clone()));
            }
        }
        for action in &delta.user_actions {
            for observation in action.observations() {
                self.session
                    .record_infallible(DurableSessionEvent::KnowledgeObserved(observation.clone()));
            }
        }
        for event in delta.trace {
            self.session
                .record_infallible(DurableSessionEvent::TraceAppended(event));
        }
        for turn in delta.trajectory {
            self.session
                .record_infallible(DurableSessionEvent::TurnRecorded(turn));
        }
        for action in delta.user_actions {
            self.session
                .record_infallible(DurableSessionEvent::UserActionRecorded(action));
        }
        self.session
            .record_infallible(DurableSessionEvent::TurnStarted(delta.turns));
        self.session
            .record_infallible(DurableSessionEvent::StateChanged(delta.state));
        self.turn_actions.clear();
        self.turn_observations.clear();
        self.turn_executions.clear();
        Ok(())
    }

    /// Restores provider-neutral state into a newly composed session.
    ///
    /// The receiving agent retains its model, environment, profile, compiler,
    /// and workspace authority.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::SnapshotMismatch`] when the snapshot belongs
    /// to another canonical workspace or model-facing profile.
    pub fn with_snapshot(
        mut self,
        snapshot: CodingAgentSnapshot,
    ) -> Result<Self, CodingAgentError> {
        self.restore_snapshot(snapshot)?;
        Ok(self)
    }

    /// Restores provider-neutral state without replacing session dependencies.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::SnapshotMismatch`] when the snapshot belongs
    /// to another canonical workspace or model-facing profile.
    pub fn restore_snapshot(
        &mut self,
        snapshot: CodingAgentSnapshot,
    ) -> Result<(), CodingAgentError> {
        if snapshot.workspace_root != self.workspace_root {
            return Err(CodingAgentError::SnapshotMismatch {
                message: format!(
                    "workspace {} differs from {}",
                    snapshot.workspace_root.display(),
                    self.workspace_root.display()
                ),
            });
        }
        if snapshot.profile_identity != self.profile.identity().as_str() {
            return Err(CodingAgentError::SnapshotMismatch {
                message: format!(
                    "profile {} differs from {}",
                    snapshot.profile_identity,
                    self.profile.identity().as_str()
                ),
            });
        }
        self.session = SessionJournal::from_checkpoint(SessionProjection::from_checkpoint(
            snapshot.conversation,
            snapshot.knowledge,
            snapshot.trace,
            snapshot.trajectory,
            snapshot.user_actions,
            snapshot.turns,
            snapshot.state,
        ));
        self.turn_actions.clear();
        self.turn_observations.clear();
        self.turn_executions.clear();
        Ok(())
    }

    fn validate_cursor(&self, cursor: &CodingAgentCursor) -> Result<(), CodingAgentError> {
        let conversation_matches = self
            .conversation()
            .cursor_at(cursor.conversation.message_count())
            .is_some_and(|prefix| prefix == cursor.conversation);
        if cursor.workspace_root != self.workspace_root
            || cursor.profile_identity != self.profile.identity().as_str()
            || !conversation_matches
            || cursor.trace_events > self.trace().len()
            || cursor.trajectory_turns > self.trajectory().turns().len()
            || cursor.user_actions > self.user_actions().len()
        {
            return Err(CodingAgentError::SnapshotMismatch {
                message: "cursor is not a prefix of this agent session".to_owned(),
            });
        }
        Ok(())
    }

    /// Executes one explicit user-authored action in the session environment.
    ///
    /// The semantic world performs the same path, revision, timeout, and output
    /// validation used for model-authored actions.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::InvalidState`] while a model turn is active,
    /// or an observation error when the environment cannot execute the action.
    pub fn execute_user_action(
        &mut self,
        action: Action,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<crate::semantic::observation::Observation, CodingAgentError> {
        if self.state() != AgentState::AwaitingUser {
            return Err(CodingAgentError::InvalidState {
                expected: AgentState::AwaitingUser,
                actual: self.state(),
            });
        }
        sink.emit(CodingAgentEvent::ActionStarted(action.clone()));
        let executed_action = action.clone();
        let observation =
            self.tools
                .execute_action(action)
                .map_err(|error| CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                })?;
        self.session
            .record_infallible(DurableSessionEvent::KnowledgeObserved(observation.clone()));
        sink.emit(CodingAgentEvent::Observation(observation.clone()));
        let mut observations = vec![observation.clone()];
        let refresh = match &observation {
            crate::semantic::observation::Observation::FileWritten(_)
            | crate::semantic::observation::Observation::EditApplied(_)
            | crate::semantic::observation::Observation::CommandFinished(_) => true,
            crate::semantic::observation::Observation::WorkspaceObserved(_)
            | crate::semantic::observation::Observation::FileRead(_)
            | crate::semantic::observation::Observation::FilesFound(_)
            | crate::semantic::observation::Observation::SearchCompleted(_)
            | crate::semantic::observation::Observation::StaleAction(_)
            | crate::semantic::observation::Observation::ActionRejected(_) => false,
        };
        if refresh {
            let workspace =
                self.tools
                    .observe_world()
                    .map_err(|error| CodingAgentError::Observation {
                        code: ModelResultErrorCode::Io,
                        message: error.to_string(),
                    })?;
            let ambient = crate::semantic::observation::Observation::WorkspaceObserved(workspace);
            self.session
                .record_infallible(DurableSessionEvent::KnowledgeObserved(ambient.clone()));
            sink.emit(CodingAgentEvent::Observation(ambient.clone()));
            observations.push(ambient);
        }
        let context = render_user_action_context(&executed_action, &observation, self.knowledge());
        let context_message_index = self.conversation().messages().len();
        self.session.record(DurableSessionEvent::MessageAppended(
            ConversationMessage::User(UserMessage::new(context)),
        ))?;
        self.session
            .record_infallible(DurableSessionEvent::UserActionRecorded(
                UserActionTrace::Semantic {
                    action: executed_action,
                    observations,
                    context_message_index,
                },
            ));
        Ok(observation)
    }

    pub(crate) fn record_user_shell(
        &mut self,
        invocation: UserShellInvocation,
        shell: PathBuf,
        exit_code: Option<i32>,
    ) -> Result<(), CodingAgentError> {
        if self.state() != AgentState::AwaitingUser {
            return Err(CodingAgentError::InvalidState {
                expected: AgentState::AwaitingUser,
                actual: self.state(),
            });
        }
        self.tools.invalidate_world();
        let workspace =
            self.tools
                .observe_world()
                .map_err(|error| CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                })?;
        let observation = Observation::WorkspaceObserved(workspace);
        self.session
            .record_infallible(DurableSessionEvent::KnowledgeObserved(observation.clone()));
        self.session
            .record_infallible(DurableSessionEvent::UserActionRecorded(
                UserActionTrace::UserShell {
                    invocation,
                    shell,
                    exit_code,
                    observations: vec![observation],
                },
            ));
        Ok(())
    }

    pub(crate) fn execute_transient_action(
        &mut self,
        action: Action,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<Observation, CodingAgentError> {
        if self.state() != AgentState::AwaitingUser {
            return Err(CodingAgentError::InvalidState {
                expected: AgentState::AwaitingUser,
                actual: self.state(),
            });
        }
        sink.emit(CodingAgentEvent::ActionStarted(action.clone()));
        let observation =
            self.tools
                .execute_action(action)
                .map_err(|error| CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                })?;
        sink.emit(CodingAgentEvent::Observation(observation.clone()));
        Ok(observation)
    }

    /// Builds the exact next provider request prefix without mutating agent state.
    ///
    /// The returned messages precede the next user input. The preview performs
    /// a fresh workspace observation so its action contract and compiled tools
    /// match what generation would use at that moment.
    ///
    /// # Errors
    ///
    /// Returns an observation error when the world cannot be inspected, or a
    /// compilation error when the selected compiler rejects the next surface.
    pub fn preview_model_invocation(&mut self) -> Result<ModelInvocationPreview, CodingAgentError> {
        let workspace =
            self.tools
                .observe_world()
                .map_err(|error| CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                })?;
        let mut knowledge = self.knowledge().clone();
        knowledge.apply(&Observation::WorkspaceObserved(workspace));
        let contract = build_contract(&knowledge);
        let compiled = self.compiler.compile(&self.surface, &contract)?;
        let messages = self.conversation().messages().to_vec();
        let message_chars =
            serde_json::to_string(&messages).map_or(0, |serialized| serialized.chars().count());
        let tool_chars = serde_json::to_string(compiled.definitions())
            .map_or(0, |serialized| serialized.chars().count());
        let characters = self
            .system_prompt
            .chars()
            .count()
            .saturating_add(message_chars)
            .saturating_add(tool_chars);
        Ok(ModelInvocationPreview {
            system_prompt: self.system_prompt.clone(),
            messages,
            tools: compiled.definitions().to_vec(),
            contract,
            constraint_mode: compiled.mode(),
            estimated_input_tokens: characters.div_ceil(4),
        })
    }

    /// Returns the canonical root used by the session environment.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns the append-only provider-neutral transcript.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        self.session.projection().conversation()
    }

    /// Returns authoritative knowledge accumulated from ambient and tool observations.
    #[must_use]
    pub const fn knowledge(&self) -> &KnowledgeState {
        self.session.projection().knowledge()
    }

    /// Derives the legal semantic next-action domain from current knowledge.
    #[must_use]
    pub fn action_contract(&self) -> ActionContract {
        build_contract(self.knowledge())
    }

    /// Returns the payload-free execution journal.
    #[must_use]
    pub fn trace(&self) -> &[CodingTraceEvent] {
        self.session.projection().trace()
    }

    /// Returns exact semantic contracts, actions, and observations by turn.
    #[must_use]
    pub const fn trajectory(&self) -> &Trajectory {
        self.session.projection().trajectory()
    }

    /// Returns explicit user actions recorded outside model generation.
    #[must_use]
    pub fn user_actions(&self) -> &[UserActionTrace] {
        self.session.projection().user_actions()
    }

    /// Returns orchestration events appended since the latest restored checkpoint.
    #[must_use]
    pub fn session_events(&self) -> &[DurableSessionEvent] {
        self.session.events()
    }

    /// Returns a compact position in the post-checkpoint orchestration journal.
    #[must_use]
    pub fn session_event_cursor(&self) -> usize {
        self.session.events().len()
    }

    /// Returns events appended after a journal position.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::SnapshotMismatch`] when the position is not
    /// a prefix of the current post-checkpoint journal.
    pub fn session_events_since(
        &self,
        cursor: usize,
    ) -> Result<Vec<DurableSessionEvent>, CodingAgentError> {
        let Some(events) = self.session.events().get(cursor..) else {
            return Err(CodingAgentError::SnapshotMismatch {
                message: "session-event cursor is not a journal prefix".to_owned(),
            });
        };
        Ok(events.to_vec())
    }

    /// Replays durable orchestration events after the current checkpoint.
    ///
    /// # Errors
    ///
    /// Returns a conversation error if the journal violates provider-neutral
    /// message ordering.
    pub fn apply_session_events(
        &mut self,
        events: &[DurableSessionEvent],
    ) -> Result<(), CodingAgentError> {
        for event in events {
            self.session.record(event.clone())?;
        }
        self.turn_actions.clear();
        self.turn_observations.clear();
        self.turn_executions.clear();
        Ok(())
    }

    /// Returns the exact system prompt supplied separately to the model.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Returns the model-facing profile selected for this session.
    #[must_use]
    pub const fn profile(&self) -> &ModelProfile {
        &self.profile
    }

    /// Returns the profile-selected provider definitions used for every turn.
    #[must_use]
    pub fn tool_definitions(&self) -> &[ModelToolDefinition] {
        self.surface.definitions()
    }

    /// Returns the model adapter for inspection or deterministic tests.
    #[must_use]
    pub const fn model(&self) -> &M {
        &self.model
    }

    /// Returns terminal assistant text at one conversation index.
    #[must_use]
    pub fn assistant_text(&self, message_index: usize) -> Option<&str> {
        match self.conversation().messages().get(message_index) {
            Some(ConversationMessage::Assistant(message)) => Some(message.content()),
            Some(ConversationMessage::User(_) | ConversationMessage::ToolResult(_)) | None => None,
        }
    }

    fn record_model_failure(
        &mut self,
        turn: usize,
        attempt: usize,
        maximum_attempts: usize,
        conversation: ConversationCursor,
        error: ModelError,
    ) -> Option<CodingAgentError> {
        let retryable = model_error_is_retryable(&error);
        self.session
            .record_infallible(DurableSessionEvent::TraceAppended(
                CodingTraceEvent::ModelAttemptFailed {
                    turn,
                    attempt,
                    conversation,
                    retryable,
                    error: error.to_string(),
                },
            ));
        if !retryable {
            return Some(CodingAgentError::Model(error));
        }
        if attempt >= maximum_attempts {
            return Some(CodingAgentError::ModelRetriesExhausted {
                attempts: attempt,
                last_error: error,
            });
        }
        None
    }

    fn execute_presented_call(
        &mut self,
        call: &ToolCall,
        assistant_message_index: usize,
        contract: &ActionContract,
        sink: &mut dyn CodingAgentEventSink,
    ) -> ModelVisibleResult {
        let decoded = if call.id().starts_with(TEXT_CALL_ID_PREFIX) {
            let text = match &self.conversation().messages()[assistant_message_index] {
                ConversationMessage::Assistant(message) => message.content(),
                ConversationMessage::User(_) | ConversationMessage::ToolResult(_) => "",
            };
            self.surface.decode_text(text)
        } else {
            self.surface.decode_call(call)
        };
        match decoded {
            Ok(Some(decoded)) => {
                let binding_index = decoded.binding_index();
                let lowered = lower_invocation(
                    decoded.into_invocation(),
                    self.knowledge(),
                    &self.workspace_root,
                );
                let lowered = match lowered {
                    Ok(lowered) => lowered,
                    Err(error) => {
                        return ModelVisibleResult::error(
                            ModelResultErrorCode::InvalidArguments,
                            error.to_string(),
                        );
                    }
                };
                match authorize_invocation(lowered, contract, self.knowledge()) {
                    Ok(AuthorizedInvocation::Semantic(permit)) => {
                        let action = permit.into_action();
                        let refresh_after = match &action {
                            Action::Write(_) | Action::Edit(_) | Action::Bash(_) => true,
                            Action::Read(_) | Action::Glob(_) | Action::Search(_) => false,
                        };
                        sink.emit(CodingAgentEvent::ActionStarted(action.clone()));
                        self.turn_actions.push(action.clone());
                        let observation = match self.tools.execute_action(action.clone()) {
                            Ok(observation) => observation,
                            Err(error) => {
                                self.turn_executions.push(ActionExecutionTrace {
                                    tool_call_id: call.id().to_owned(),
                                    action,
                                    observations: Vec::new(),
                                });
                                return ModelVisibleResult::error(
                                    ModelResultErrorCode::Io,
                                    error.to_string(),
                                );
                            }
                        };
                        self.session
                            .record_infallible(DurableSessionEvent::KnowledgeObserved(
                                observation.clone(),
                            ));
                        sink.emit(CodingAgentEvent::Observation(observation.clone()));
                        self.turn_observations.push(observation.clone());
                        let mut execution_observations = vec![observation.clone()];
                        if refresh_after && let Ok(workspace) = self.tools.observe_world() {
                            let ambient =
                                crate::semantic::observation::Observation::WorkspaceObserved(
                                    workspace,
                                );
                            self.session
                                .record_infallible(DurableSessionEvent::KnowledgeObserved(
                                    ambient.clone(),
                                ));
                            self.turn_observations.push(ambient.clone());
                            execution_observations.push(ambient);
                        }
                        self.turn_executions.push(ActionExecutionTrace {
                            tool_call_id: call.id().to_owned(),
                            action,
                            observations: execution_observations,
                        });
                        render_observation(&observation, self.knowledge())
                    }
                    Ok(AuthorizedInvocation::Capability(invocation)) => {
                        sink.emit(CodingAgentEvent::CapabilityStarted(invocation.clone()));
                        let outcome = self.tools.execute_capability(invocation);
                        self.surface.encode_result(binding_index, outcome)
                    }
                    Err(error) => ModelVisibleResult::error(
                        ModelResultErrorCode::InvalidArguments,
                        error.to_string(),
                    ),
                }
            }
            Ok(None) => ModelVisibleResult::error(
                ModelResultErrorCode::UnknownTool,
                format!(
                    "unsupported tool {}; profile {} does not expose it",
                    call.name(),
                    self.profile.identity().as_str()
                ),
            ),
            Err(error) => {
                ModelVisibleResult::error(ModelResultErrorCode::InvalidArguments, error.to_string())
            }
        }
    }

    fn refresh_knowledge(&mut self) -> Result<(), CodingAgentError> {
        let workspace =
            self.tools
                .observe_world()
                .map_err(|error| CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                })?;
        let ambient = crate::semantic::observation::Observation::WorkspaceObserved(workspace);
        self.session
            .record_infallible(DurableSessionEvent::KnowledgeObserved(ambient.clone()));
        self.turn_observations.push(ambient);
        Ok(())
    }

    fn record_turn(
        &mut self,
        turn: usize,
        conversation: ConversationCursor,
        compiled: CompiledSurface,
        completion: TurnCompletion,
    ) {
        let workspace_revision = compiled.contract().workspace_revision().cloned();
        self.session
            .record_infallible(DurableSessionEvent::TurnRecorded(TurnTrace {
                turn,
                conversation,
                workspace_revision,
                contract: compiled.contract().clone(),
                surface: compiled.definitions().to_vec(),
                constraint_mode: compiled.mode(),
                request_metadata: completion.request_metadata,
                assistant_message_index: completion.assistant_message_index,
                actions: std::mem::take(&mut self.turn_actions),
                observations: std::mem::take(&mut self.turn_observations),
                executions: std::mem::take(&mut self.turn_executions),
                usage: completion.usage,
                timing: completion.timing,
            }));
    }
}

/// Combined semantic-world and capability environment used by the agent.
pub trait AgentEnvironment: Send {
    /// Invalidates cached world state after an uncontrolled external effect.
    fn invalidate_world(&mut self) {}

    /// Observes the authoritative ambient workspace.
    fn observe_world(
        &mut self,
    ) -> Result<crate::semantic::observation::WorkspaceObserved, WorldError>;

    /// Executes one canonical semantic action.
    fn execute_action(
        &mut self,
        action: Action,
    ) -> Result<crate::semantic::observation::Observation, WorldError>;

    /// Executes one custom capability invocation.
    fn execute_capability(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        CapabilityOutcome::error(
            CapabilityErrorCode::UnknownCapability,
            format!("no provider owns {}", invocation.capability_id().as_str()),
        )
    }
}

impl AgentEnvironment for FilesystemWorld {
    fn invalidate_world(&mut self) {
        World::invalidate(self);
    }

    fn observe_world(
        &mut self,
    ) -> Result<crate::semantic::observation::WorkspaceObserved, WorldError> {
        World::observe(self)
    }

    fn execute_action(
        &mut self,
        action: Action,
    ) -> Result<crate::semantic::observation::Observation, WorldError> {
        World::execute(self, action)
    }
}

fn model_error_is_retryable(error: &ModelError) -> bool {
    match error {
        ModelError::Transport { message: _message }
        | ModelError::MalformedResponse { message: _message }
        | ModelError::InvalidResponse { message: _message } => true,
        ModelError::HttpStatus {
            status,
            request_id: _request_id,
            message: _message,
        } => matches!(*status, 408 | 409 | 425 | 429 | 500..=599),
        ModelError::ResponseTooLarge { limit: _limit } => false,
        ModelError::Cancelled => false,
    }
}

fn render_user_action_context(
    action: &Action,
    observation: &Observation,
    knowledge: &KnowledgeState,
) -> String {
    let action = match action {
        Action::Bash(action) => format!("$ {}", action.command),
        Action::Read(action) => format!("manual read of {}", action.file),
        Action::Write(action) => format!("manual write: {:?}", action.target),
        Action::Edit(action) => format!("manual edit of {}", action.file),
        Action::Glob(action) => format!("manual glob for {}", action.pattern),
        Action::Search(action) => format!("manual search for {}", action.pattern),
    };
    let result = render_observation(observation, knowledge);
    format!(
        "The user executed this action directly in the shared workspace:\n{action}\n\nResult:\n{}",
        result.content()
    )
}
