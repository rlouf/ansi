//! Defines the coding runtime's public state, events, and errors.

use super::*;

pub(super) struct TurnCompletion {
    pub(super) invocation_id: crate::runtime::trajectory::InvocationId,
    pub(super) request_metadata: ModelRequestMetadata,
    pub(super) assistant_message_index: usize,
    pub(super) usage: Option<ModelUsage>,
    pub(super) timing: Option<ModelTiming>,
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
#[serde(tag = "kind", rename_all = "snake_case")]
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

/// Describes the exact provider request prefix for the next user turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInvocationPreview {
    pub(super) system_prompt: String,
    pub(super) messages: Vec<ConversationMessage>,
    pub(super) tools: Vec<ModelToolDefinition>,
    pub(super) action_domain: ActionDomain,
    pub(super) schema_mode: SchemaConstraintMode,
    pub(super) estimated_input_tokens: usize,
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

    /// Returns the exact knowledge-derived semantic action domain.
    #[must_use]
    pub const fn action_domain(&self) -> &ActionDomain {
        &self.action_domain
    }

    /// Returns the generation constraint mode selected by the compiler.
    #[must_use]
    pub const fn schema_mode(&self) -> SchemaConstraintMode {
        self.schema_mode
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
    /// Reports the outcome of the custom capability currently executing.
    CapabilityFinished {
        /// Carries the stable capability error category when execution failed.
        error: Option<CapabilityErrorCode>,
    },
    /// Reports that the canonical action currently executing failed without an observation.
    ExecutionFailed {
        /// Carries the executor diagnostic retained by the interactive transcript.
        error: String,
    },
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

    /// Commits one crash-recovery fact before execution continues.
    fn checkpoint(&mut self, _event: &crate::runtime::session::SessionEvent) -> Result<(), String> {
        Ok(())
    }
}

pub(super) struct IgnoreCodingAgentEvents;

impl CodingAgentEventSink for IgnoreCodingAgentEvents {
    fn emit(&mut self, _event: CodingAgentEvent) {}
}

pub(super) struct AgentModelEventSink<'a> {
    pub(super) sink: &'a mut dyn CodingAgentEventSink,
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
    Compilation(SurfaceCompileError),
    /// Reports failure to durably checkpoint an invocation or external effect.
    Checkpoint {
        /// Stores bounded persistence diagnostics.
        message: String,
    },
    /// Reports a method call that is invalid in the current interactive state.
    InvalidState {
        /// Stores the state required by the attempted operation.
        expected: AgentState,
        /// Stores the actual state when the operation was attempted.
        actual: AgentState,
    },
    /// Reports a journal position outside the current event stream.
    JournalCursorMismatch {
        /// Stores a bounded cursor diagnostic.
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
            Self::Checkpoint { message } => {
                write!(formatter, "durable execution checkpoint failed: {message}")
            }
            Self::InvalidState { expected, actual } => write!(
                formatter,
                "agent state is {actual:?}; operation requires {expected:?}"
            ),
            Self::JournalCursorMismatch { message } => {
                write!(formatter, "invalid session-event cursor: {message}")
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
            Self::Checkpoint { message: _message } => None,
            Self::InvalidState {
                expected: _expected,
                actual: _actual,
            } => None,
            Self::JournalCursorMismatch { message: _message } => None,
        }
    }
}

impl From<ConversationError> for CodingAgentError {
    fn from(error: ConversationError) -> Self {
        Self::Conversation(error)
    }
}

impl From<SurfaceCompileError> for CodingAgentError {
    fn from(error: SurfaceCompileError) -> Self {
        Self::Compilation(error)
    }
}
