//! Runs a profile-selected conversation-first coding loop.
//!
//! The conversation owns each large payload exactly once. The trace is an
//! append-only journal of message indexes, prefix digests, and small metadata;
//! it never snapshots the cumulative transcript.

use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::coding_tools::{FilesystemCodingTools, ToolErrorCode, ToolExecution};
use crate::conversation::{
    AssistantMessage, Conversation, ConversationCursor, ConversationError, ConversationMessage,
    ToolCall, ToolResultMessage,
};
use crate::model::{
    ConversationModel, ConversationModelOutput, ModelError, ModelTiming, ModelToolDefinition,
    ModelUsage,
};
use crate::model_profile::{ModelProfile, SHELL_COMMAND_CALL_NAME};

const DEFAULT_MODEL_ATTEMPTS: usize = 3;
const DEFAULT_TOOL_CALLS_PER_TURN: usize = 16;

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
        error_code: Option<ToolErrorCode>,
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
        }
    }
}

impl From<ConversationError> for CodingAgentError {
    fn from(error: ConversationError) -> Self {
        Self::Conversation(error)
    }
}

/// A stateful conversation agent with stateless model and tool adapters.
#[derive(Debug)]
pub struct CodingAgent<M> {
    model: M,
    tools: FilesystemCodingTools,
    profile: ModelProfile,
    tool_definitions: Vec<ModelToolDefinition>,
    system_prompt: String,
    conversation: Conversation,
    recovery: RecoveryConfig,
    trace: Vec<CodingTraceEvent>,
    turns: usize,
}

impl<M> CodingAgent<M>
where
    M: ConversationModel,
{
    /// Starts one agent session with the exact user task and default prompt.
    ///
    /// # Errors
    ///
    /// Returns a conversation error when the task is blank.
    pub fn new(
        model: M,
        tools: FilesystemCodingTools,
        task: impl Into<String>,
    ) -> Result<Self, ConversationError> {
        Self::with_profile(model, tools, task, ModelProfile::default())
    }

    /// Starts one agent session using an explicit model-facing profile.
    ///
    /// # Errors
    ///
    /// Returns a conversation error when the task is blank.
    pub fn with_profile(
        model: M,
        tools: FilesystemCodingTools,
        task: impl Into<String>,
        profile: ModelProfile,
    ) -> Result<Self, ConversationError> {
        let system_prompt = profile.system_prompt(tools.root());
        let tool_definitions = profile.model_tool_definitions();
        Ok(Self {
            model,
            tools,
            profile,
            tool_definitions,
            system_prompt,
            conversation: Conversation::new(task)?,
            recovery: RecoveryConfig::default(),
            trace: Vec::new(),
            turns: 0,
        })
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
        self.turns = self.turns.saturating_add(1);
        let turn = self.turns;
        let before = self.conversation.cursor();
        let attempts = self.recovery.model_attempts_per_turn();

        let (attempt, usage, timing, tool_call_count) = loop {
            let attempt = self
                .trace
                .iter()
                .rev()
                .take_while(|event| match event {
                    CodingTraceEvent::ModelAttemptFailed { turn: seen, .. } => *seen == turn,
                    _ => false,
                })
                .count()
                + 1;
            let generated = self.model.generate_message(
                &self.system_prompt,
                &self.conversation,
                &self.tool_definitions,
            );
            match generated {
                Ok(output) => {
                    let ConversationModelOutput {
                        mut message,
                        usage,
                        timing,
                    } = output;
                    if !message.has_tool_calls()
                        && self.profile.recognizes_shell_command(message.content())
                    {
                        let content = message.content().to_owned();
                        message = AssistantMessage::new(
                            &content,
                            vec![ToolCall::new(
                                format!("shell_command_{turn}_{attempt}"),
                                SHELL_COMMAND_CALL_NAME,
                                serde_json::json!({"command": content}).to_string(),
                            )],
                        );
                    }
                    let tool_call_count = message.tool_calls().len();
                    let validation = self.conversation.push_assistant(message);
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
                                model_error,
                            ) {
                                return Err(failure);
                            }
                        }
                    }
                }
                Err(error) => {
                    if let Some(failure) =
                        self.record_model_failure(turn, attempt, attempts, before.clone(), error)
                    {
                        return Err(failure);
                    }
                }
            }
        };

        let assistant_message_index = self.conversation.messages().len() - 1;
        let terminal = tool_call_count == 0;
        self.trace.push(CodingTraceEvent::AssistantAppended {
            turn,
            attempt,
            before,
            after: self.conversation.cursor(),
            message_index: assistant_message_index,
            tool_call_count,
            terminal,
            usage,
            timing,
        });
        if terminal {
            return Ok(CodingStepOutcome::Finished {
                message_index: assistant_message_index,
            });
        }

        let mut tool_errors = 0;
        for call_index in 0..tool_call_count {
            let call = match &self.conversation.messages()[assistant_message_index] {
                ConversationMessage::Assistant(message) => message.tool_calls()[call_index].clone(),
                ConversationMessage::User(_) | ConversationMessage::ToolResult(_) => {
                    return Err(CodingAgentError::Conversation(
                        ConversationError::UnexpectedToolResult,
                    ));
                }
            };
            let execution = if call_index >= self.recovery.tool_calls_per_turn() {
                ToolExecution::error(
                    ToolErrorCode::CallLimit,
                    format!(
                        "only {} tool calls may execute in one assistant turn",
                        self.recovery.tool_calls_per_turn()
                    ),
                )
            } else if call.name() == SHELL_COMMAND_CALL_NAME
                && call.id().starts_with("shell_command_")
                && self.profile.recognizes_shell_command(
                    match &self.conversation.messages()[assistant_message_index] {
                        ConversationMessage::Assistant(message) => message.content(),
                        ConversationMessage::User(_) | ConversationMessage::ToolResult(_) => "",
                    },
                )
            {
                self.execute_shell_command(&call)
            } else if self.profile.allows_tool(call.name())
                && !self.profile.allows_structured_tool(call.name())
            {
                ToolExecution::error(
                    ToolErrorCode::PresentationMismatch,
                    format!(
                        "tool {} requires a shell-command presentation under profile {}",
                        call.name(),
                        self.profile.identity().as_str()
                    ),
                )
            } else if !self.profile.allows_tool(call.name()) {
                ToolExecution::error(
                    ToolErrorCode::UnknownTool,
                    format!(
                        "unsupported tool {}; profile {} exposes {}",
                        call.name(),
                        self.profile.identity().as_str(),
                        self.profile.tool_names().collect::<Vec<_>>().join(", ")
                    ),
                )
            } else {
                self.tools.execute(&call)
            };
            let is_error = execution.is_error();
            let error_code = execution.error_code();
            tool_errors += usize::from(is_error);
            let result =
                ToolResultMessage::new(call.id(), call.name(), execution.into_content(), is_error);
            let result_message_index = self.conversation.messages().len();
            self.conversation.push_tool_result(result)?;
            self.trace.push(CodingTraceEvent::ToolResultAppended {
                turn,
                assistant_message_index,
                call_index,
                result_message_index,
                is_error,
                error_code,
            });
        }
        Ok(CodingStepOutcome::Continue {
            tool_results: tool_call_count,
            tool_errors,
        })
    }

    /// Returns the append-only provider-neutral transcript.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns the payload-free execution journal.
    #[must_use]
    pub fn trace(&self) -> &[CodingTraceEvent] {
        &self.trace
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
        &self.tool_definitions
    }

    /// Returns the model adapter for inspection or deterministic tests.
    #[must_use]
    pub const fn model(&self) -> &M {
        &self.model
    }

    /// Returns terminal assistant text at one conversation index.
    #[must_use]
    pub fn assistant_text(&self, message_index: usize) -> Option<&str> {
        match self.conversation.messages().get(message_index) {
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
        self.trace.push(CodingTraceEvent::ModelAttemptFailed {
            turn,
            attempt,
            conversation,
            retryable,
            error: error.to_string(),
        });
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

    fn execute_shell_command(&mut self, call: &ToolCall) -> ToolExecution {
        let command = serde_json::from_str::<serde_json::Value>(call.arguments_json())
            .ok()
            .and_then(|arguments| arguments.get("command")?.as_str().map(str::to_owned));
        let Some(command) = command else {
            return ToolExecution::error(
                ToolErrorCode::InvalidArguments,
                "shell-command call is missing its command text",
            );
        };
        let lowered = match self.profile.lower_shell_command(call.id(), &command) {
            Ok(lowered) => lowered,
            Err(error) => {
                return ToolExecution::error(ToolErrorCode::InvalidArguments, error.to_string());
            }
        };
        self.tools.execute(&lowered)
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
        ModelError::ResponseTooLarge { .. } => false,
    }
}
