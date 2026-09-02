//! Defines the coding runtime's public state, events, and errors.

use super::*;

/// Bounds retries and per-turn tool execution without expanding tool authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryConfig {
    model_attempts_per_step: NonZeroUsize,
    tool_calls_per_step: NonZeroUsize,
}

impl RecoveryConfig {
    /// Creates explicit nonzero model-attempt and tool-call bounds.
    #[must_use]
    pub const fn new(
        model_attempts_per_step: NonZeroUsize,
        tool_calls_per_step: NonZeroUsize,
    ) -> Self {
        Self {
            model_attempts_per_step,
            tool_calls_per_step,
        }
    }

    /// Returns the maximum provider attempts made for one settled transcript.
    #[must_use]
    pub const fn model_attempts_per_step(self) -> usize {
        self.model_attempts_per_step.get()
    }

    /// Returns the maximum calls executed from one assistant message.
    #[must_use]
    pub const fn tool_calls_per_step(self) -> usize {
        self.tool_calls_per_step.get()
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

/// Describes the exact provider-neutral prompt for the next model turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptPreview {
    pub(super) prompt: Arc<Prompt>,
    pub(super) action_domain: ActionDomain,
    pub(super) schema_mode: SchemaConstraintMode,
}

impl Serialize for PromptPreview {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct WirePromptPreview<'a> {
            system_prompt: &'a str,
            messages: &'a [ConversationMessage],
            tools: &'a [ModelToolDefinition],
            action_domain: &'a ActionDomain,
            schema_mode: SchemaConstraintMode,
            estimated_input_tokens: usize,
        }

        WirePromptPreview {
            system_prompt: self.prompt.system_prompt(),
            messages: self.prompt.conversation().messages(),
            tools: self.prompt.tools(),
            action_domain: &self.action_domain,
            schema_mode: self.schema_mode,
            estimated_input_tokens: self.prompt.estimated_tokens(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PromptPreview {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct WirePromptPreview {
            system_prompt: String,
            messages: Vec<ConversationMessage>,
            tools: Vec<ModelToolDefinition>,
            action_domain: ActionDomain,
            schema_mode: SchemaConstraintMode,
            estimated_input_tokens: usize,
        }

        let WirePromptPreview {
            system_prompt,
            messages,
            tools,
            action_domain,
            schema_mode,
            estimated_input_tokens: _estimated_input_tokens,
        } = WirePromptPreview::deserialize(deserializer)?;
        let conversation = if messages.is_empty() {
            Conversation::empty()
        } else {
            Conversation::from_messages(messages).map_err(serde::de::Error::custom)?
        };
        Ok(Self {
            prompt: Arc::new(Prompt::new(system_prompt, conversation, tools)),
            action_domain,
            schema_mode,
        })
    }
}

impl PromptPreview {
    /// Returns the exact provider-neutral prompt.
    #[must_use]
    pub fn prompt(&self) -> &Prompt {
        &self.prompt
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
    pub fn estimated_input_tokens(&self) -> usize {
        self.prompt.estimated_tokens()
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
    CapabilityStarted(ToolInvocation),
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

/// Reports why a durable checkpoint could not be committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointError {
    /// This writer no longer holds the session lease.
    LeaseLost(String),
    /// Another writer advanced the same branch first.
    Conflict(String),
    /// The store could not be read or written.
    Io(String),
}

impl fmt::Display for CheckpointError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LeaseLost(message) => write!(formatter, "session lease lost: {message}"),
            Self::Conflict(message) => write!(formatter, "branch advanced concurrently: {message}"),
            Self::Io(message) => formatter.write_str(message),
        }
    }
}

impl Error for CheckpointError {}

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

    /// Commits one complete candidate journal prefix before execution continues.
    fn checkpoint(
        &mut self,
        _checkpoint: &crate::runtime::journal::RuntimeCheckpoint,
    ) -> Result<(), CheckpointError> {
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
    /// Reports a session-journal invariant violation.
    Journal(JournalError),
    /// Reports a permanent model adapter failure.
    Model(ModelError),
    /// Reports bounded retry exhaustion against one unchanged transcript.
    ModelRetriesExhausted {
        /// Stores the number of failed provider attempts.
        attempts: usize,
        /// Stores the last failure returned by the adapter or validator.
        last_error: ModelError,
    },
    /// Reports failure while observing or acting on the authoritative world.
    Observation(WorldError),
    /// Reports failure to compile the exact turn's model surface.
    Compilation(SurfaceCompileError),
    /// Reports failure to satisfy the configured prompt policy.
    Prompt(PromptError),
    /// Reports failure to durably checkpoint a model attempt or external effect.
    Checkpoint(CheckpointError),
    /// Reports that an external effect happened but its outcome was not durably recorded.
    EffectOutcomeUncertain {
        /// Identifies the effect whose terminal outcome remains uncertain.
        effect_id: EffectId,
        /// Stores the durable checkpoint failure.
        error: CheckpointError,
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
            Self::Journal(error) => error.fmt(formatter),
            Self::Model(error) => error.fmt(formatter),
            Self::ModelRetriesExhausted {
                attempts,
                last_error,
            } => write!(
                formatter,
                "model generation failed after {attempts} attempts: {last_error}"
            ),
            Self::Observation(error) => {
                write!(
                    formatter,
                    "workspace observation failed ({:?}): {error}",
                    error.reason()
                )
            }
            Self::Compilation(error) => write!(formatter, "surface compilation failed: {error}"),
            Self::Prompt(error) => error.fmt(formatter),
            Self::Checkpoint(error) => {
                write!(formatter, "durable execution checkpoint failed: {error}")
            }
            Self::EffectOutcomeUncertain { effect_id, error } => write!(
                formatter,
                "effect {} completed but its outcome checkpoint failed: {error}",
                effect_id.as_str()
            ),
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
            Self::Journal(error) => Some(error),
            Self::Model(error) => Some(error),
            Self::ModelRetriesExhausted {
                attempts: _attempts,
                last_error,
            } => Some(last_error),
            Self::Observation(error) => Some(error),
            Self::Compilation(error) => Some(error),
            Self::Prompt(error) => Some(error),
            Self::Checkpoint(error) => Some(error),
            Self::EffectOutcomeUncertain {
                effect_id: _effect_id,
                error,
            } => Some(error),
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

impl From<JournalError> for CodingAgentError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<SurfaceCompileError> for CodingAgentError {
    fn from(error: SurfaceCompileError) -> Self {
        Self::Compilation(error)
    }
}

impl From<PromptError> for CodingAgentError {
    fn from(error: PromptError) -> Self {
        Self::Prompt(error)
    }
}
