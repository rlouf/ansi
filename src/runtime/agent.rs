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

use serde::{Deserialize, Serialize};

use crate::capability::{CapabilityErrorCode, CapabilityInvocation, CapabilityOutcome};
use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationCursor, ConversationError, ConversationMessage,
    ToolCall, ToolResultMessage,
};
use crate::provider::model::{
    ConversationModel, ConversationModelOutput, ModelError, ModelTiming, ModelToolDefinition,
    ModelUsage,
};
use crate::semantic::action::Action;
use crate::semantic::contract::{ActionContract, build_contract};
use crate::semantic::knowledge::KnowledgeState;
use crate::surface::compiler::{
    ActionCompiler, CompileError, CompiledSurface, UnconstrainedCompiler,
};
use crate::surface::lowering::{LoweredInvocation, lower_invocation, render_observation};
use crate::surface::presentation::{ModelResultErrorCode, ModelSurface, ModelVisibleResult};
use crate::surface::profile::ModelProfile;
use crate::world::filesystem::{FilesystemProvider, FilesystemWorld};
use crate::world::{World, WorldError};

use super::trajectory::{Trajectory, TurnTrace};

const TEXT_CALL_ID_PREFIX: &str = "presentation_text_";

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
    tool_definitions: Vec<ModelToolDefinition>,
    compiler: Arc<dyn ActionCompiler>,
    system_prompt: String,
    workspace_root: PathBuf,
    conversation: Conversation,
    knowledge: KnowledgeState,
    recovery: RecoveryConfig,
    trace: Vec<CodingTraceEvent>,
    trajectory: Trajectory,
    turn_actions: Vec<Action>,
    turn_observations: Vec<crate::semantic::observation::Observation>,
    turns: usize,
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
        let system_prompt = profile.system_prompt(workspace_root);
        let tool_definitions = surface.definitions().to_vec();
        Ok(Self {
            model,
            tools,
            profile,
            surface,
            tool_definitions,
            compiler: Arc::new(UnconstrainedCompiler::new()),
            system_prompt,
            workspace_root: workspace_root.to_path_buf(),
            conversation: Conversation::new(task)?,
            knowledge: KnowledgeState::new(),
            recovery: RecoveryConfig::default(),
            trace: Vec::new(),
            trajectory: Trajectory::new(),
            turn_actions: Vec::new(),
            turn_observations: Vec::new(),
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
        self.turn_actions.clear();
        self.turn_observations.clear();
        self.refresh_knowledge()?;
        self.turns = self.turns.saturating_add(1);
        let turn = self.turns;
        let before = self.conversation.cursor();
        let contract = self.action_contract();
        let compiled = self.compiler.compile(&self.surface, &contract)?;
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
                compiled.definitions(),
            );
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
            before: before.clone(),
            after: self.conversation.cursor(),
            message_index: assistant_message_index,
            tool_call_count,
            terminal,
            usage: usage.clone(),
            timing: timing.clone(),
        });
        if terminal {
            self.record_turn(
                turn,
                before,
                compiled,
                assistant_message_index,
                usage,
                timing,
            );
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
                ModelVisibleResult::error(
                    ModelResultErrorCode::CallLimit,
                    format!(
                        "only {} tool calls may execute in one assistant turn",
                        self.recovery.tool_calls_per_turn()
                    ),
                )
            } else {
                self.execute_presented_call(&call, assistant_message_index, &contract)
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
        self.record_turn(
            turn,
            before,
            compiled,
            assistant_message_index,
            usage,
            timing,
        );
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

    /// Returns authoritative knowledge accumulated from ambient and tool observations.
    #[must_use]
    pub const fn knowledge(&self) -> &KnowledgeState {
        &self.knowledge
    }

    /// Derives the legal semantic next-action domain from current knowledge.
    #[must_use]
    pub fn action_contract(&self) -> ActionContract {
        build_contract(&self.knowledge)
    }

    /// Returns the payload-free execution journal.
    #[must_use]
    pub fn trace(&self) -> &[CodingTraceEvent] {
        &self.trace
    }

    /// Returns exact semantic contracts, actions, and observations by turn.
    #[must_use]
    pub const fn trajectory(&self) -> &Trajectory {
        &self.trajectory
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

    fn execute_presented_call(
        &mut self,
        call: &ToolCall,
        assistant_message_index: usize,
        contract: &ActionContract,
    ) -> ModelVisibleResult {
        let decoded = if call.id().starts_with(TEXT_CALL_ID_PREFIX) {
            let text = match &self.conversation.messages()[assistant_message_index] {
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
                match lower_invocation(
                    decoded.into_invocation(),
                    &self.knowledge,
                    &self.workspace_root,
                ) {
                    Ok(LoweredInvocation::Semantic(action)) => {
                        if let Err(error) = contract.validate(&action) {
                            return ModelVisibleResult::error(
                                ModelResultErrorCode::InvalidArguments,
                                error.to_string(),
                            );
                        }
                        let refresh_after =
                            matches!(action, Action::Write(_) | Action::Edit(_) | Action::Bash(_));
                        self.turn_actions.push(action.clone());
                        let observation = match self.tools.execute_action(action) {
                            Ok(observation) => observation,
                            Err(error) => {
                                return ModelVisibleResult::error(
                                    ModelResultErrorCode::Io,
                                    error.to_string(),
                                );
                            }
                        };
                        self.knowledge.apply(&observation);
                        self.turn_observations.push(observation.clone());
                        if refresh_after && let Ok(workspace) = self.tools.observe_world() {
                            let ambient =
                                crate::semantic::observation::Observation::WorkspaceObserved(
                                    workspace,
                                );
                            self.knowledge.apply(&ambient);
                            self.turn_observations.push(ambient);
                        }
                        render_observation(&observation, &self.knowledge)
                    }
                    Ok(LoweredInvocation::Capability(invocation)) => {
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
        self.knowledge.apply(&ambient);
        self.turn_observations.push(ambient);
        Ok(())
    }

    fn record_turn(
        &mut self,
        turn: usize,
        conversation: ConversationCursor,
        compiled: CompiledSurface,
        assistant_message_index: usize,
        usage: Option<ModelUsage>,
        timing: Option<ModelTiming>,
    ) {
        let workspace_revision = compiled.contract().workspace_revision().cloned();
        self.trajectory.push(TurnTrace {
            turn,
            conversation,
            workspace_revision,
            contract: compiled.contract().clone(),
            surface: compiled.definitions().to_vec(),
            constraint_mode: compiled.mode(),
            assistant_message_index,
            actions: std::mem::take(&mut self.turn_actions),
            observations: std::mem::take(&mut self.turn_observations),
            usage,
            timing,
        });
    }
}

/// Combined semantic-world and capability environment used by the agent.
pub trait AgentEnvironment {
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
        ModelError::ResponseTooLarge { .. } => false,
    }
}
