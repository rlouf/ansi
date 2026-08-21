//! Runs a profile-selected conversation-first coding loop.
//!
//! The conversation owns each large payload exactly once. The trace is an
//! append-only journal of message indexes, prefix digests, and small metadata;
//! it never snapshots the cumulative transcript.

mod environment;
mod execution;
mod types;

pub use environment::AgentEnvironment;
pub use types::*;

use execution::{action_retry_policy, render_user_action_context};

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::capability::{CapabilityErrorCode, CapabilityInvocation, CapabilityOutcome};
use crate::effect::{EffectEvent, EffectId, EffectOutcome, EffectTarget, RetryPolicy};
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
use crate::semantic::domain::{ActionDomain, derive_action_domain};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;
use crate::surface::compiler::{
    BaselineSchemaCompiler, CompiledSurface, SchemaConstraintMode, SurfaceCompileError,
    ToolSurfaceCompiler,
};
use crate::surface::lowering::{
    AuthorizedInvocation, authorize_invocation, lower_invocation, render_observation,
};
use crate::surface::presentation::{ModelResultErrorCode, ModelSurface, ModelVisibleResult};
use crate::surface::profile::ModelProfile;
use crate::world::filesystem::{FilesystemProvider, FilesystemWorld};
use crate::world::{World, WorldError};

use super::context::ContextTransform;
use super::session::{SessionEvent, SessionJournal, SessionProjection};
use super::trajectory::{
    ActionExecutionTrace, ModelInvocation, ModelInvocationBasis, ModelInvocationFailure,
    Trajectory, TurnTrace,
};
use super::turn::{TurnInvocation, execute_local_turn};

const TEXT_CALL_ID_PREFIX: &str = "presentation_text_";

const DEFAULT_MODEL_ATTEMPTS: usize = 3;
const DEFAULT_TOOL_CALLS_PER_TURN: usize = 16;

/// A stateful conversation agent with stateless model and tool adapters.
pub struct CodingAgent<M, T = FilesystemWorld> {
    model: M,
    tools: T,
    profile: ModelProfile,
    surface: ModelSurface,
    compiler: Arc<dyn ToolSurfaceCompiler>,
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
        let registered = FilesystemProvider::definitions()
            .into_iter()
            .map(|definition| definition.id().clone())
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
            compiler: Arc::new(BaselineSchemaCompiler::new()),
            system_prompt,
            workspace_root: workspace_root.to_path_buf(),
            session: SessionJournal::new(SessionProjection::from_parts(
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

    /// Selects the generation compiler used for every exact-turn action domain.
    #[must_use]
    pub fn with_compiler(mut self, compiler: impl ToolSurfaceCompiler + 'static) -> Self {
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
            .record_infallible(SessionEvent::TurnStarted(turn));
        let before = self.model_conversation().cursor();
        let action_domain = self.action_domain();
        let compiled = self.compiler.compile(&self.surface, &action_domain)?;
        let attempts = self.recovery.model_attempts_per_turn();
        let request_mode = if sink.wants_model_streaming() {
            ModelRequestMode::Streaming
        } else {
            ModelRequestMode::Complete
        };
        let (attempt, invocation_id, request_metadata, usage, timing, tool_call_count) = loop {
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
            let started = Instant::now();
            let request = self.model.prepare_request(
                &self.system_prompt,
                self.session.projection().model_conversation(),
                compiled.definitions(),
                request_mode,
            );
            let generated = match request {
                Ok(request) => {
                    let metadata = request.metadata().clone();
                    let invocation = ModelInvocation::new(
                        turn,
                        attempt,
                        ModelInvocationBasis {
                            conversation: before.clone(),
                            workspace_revision: compiled
                                .action_domain()
                                .workspace_revision()
                                .cloned(),
                            action_domain: compiled.action_domain().clone(),
                            surface: compiled.definitions().to_vec(),
                            schema_mode: compiled.mode(),
                        },
                        request.clone(),
                    );
                    let invocation_id = invocation.id().clone();
                    let invocation = TurnInvocation::new(invocation);
                    let event =
                        SessionEvent::ModelInvocationPrepared(invocation.invocation().clone());
                    self.session.record_infallible(event.clone());
                    if let Err(message) = sink.checkpoint(&event) {
                        return Err(CodingAgentError::Checkpoint { message });
                    }
                    sink.emit(CodingAgentEvent::ModelStarted { attempt });
                    let cancellation = sink.cancellation_token();
                    let mut model_sink = AgentModelEventSink { sink };
                    execute_local_turn(&mut self.model, &invocation, &mut model_sink, cancellation)
                        .into_model_result()
                        .map(|output| (output, metadata, invocation_id.clone()))
                        .map_err(|error| (error, Some(invocation_id)))
                }
                Err(error) => Err((error, None)),
            };
            let elapsed_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            sink.emit(CodingAgentEvent::ModelFinished {
                attempt,
                elapsed_millis,
            });
            match generated {
                Ok((output, request_metadata, invocation_id)) => {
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
                    let validation = self.session.record(SessionEvent::MessageAppended(
                        ConversationMessage::Assistant(message),
                    ));
                    match validation {
                        Ok(()) => {
                            break (
                                attempt,
                                invocation_id,
                                request_metadata,
                                usage,
                                timing,
                                tool_call_count,
                            );
                        }
                        Err(error) => {
                            let model_error = ModelError::InvalidResponse {
                                message: format!(
                                    "assistant message violated conversation protocol: {error}"
                                ),
                            };
                            self.session
                                .record_infallible(SessionEvent::ModelInvocationFailed(
                                    ModelInvocationFailure {
                                        invocation_id,
                                        error: model_error.to_string(),
                                    },
                                ));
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
                Err((error, invocation_id)) => {
                    if let Some(invocation_id) = invocation_id {
                        self.session
                            .record_infallible(SessionEvent::ModelInvocationFailed(
                                ModelInvocationFailure {
                                    invocation_id,
                                    error: error.to_string(),
                                },
                            ));
                    }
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
        self.session.record_infallible(SessionEvent::TraceAppended(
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
                    invocation_id,
                    request_metadata,
                    assistant_message_index,
                    usage,
                    timing,
                },
            );
            self.session
                .record_infallible(SessionEvent::StateChanged(AgentState::AwaitingUser));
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
                self.execute_presented_call(
                    &call,
                    call_index,
                    &invocation_id,
                    assistant_message_index,
                    &action_domain,
                    sink,
                )
            };
            let is_error = execution.is_error();
            let error_code = execution.error_code();
            tool_errors += usize::from(is_error);
            let result =
                ToolResultMessage::new(call.id(), call.name(), execution.into_content(), is_error);
            let result_message_index = self.conversation().messages().len();
            self.session.record(SessionEvent::MessageAppended(
                ConversationMessage::ToolResult(result),
            ))?;
            self.session.record_infallible(SessionEvent::TraceAppended(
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
                invocation_id,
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
        self.session
            .record(SessionEvent::MessageAppended(ConversationMessage::User(
                crate::provider::conversation::UserMessage::new(message),
            )))?;
        self.session
            .record_infallible(SessionEvent::StateChanged(AgentState::Running));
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
            .record_infallible(SessionEvent::StateChanged(AgentState::AwaitingUser));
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
        let effect = action_retry_policy(&action).map(|retry_policy| {
            (
                EffectId::user_action(self.session.events().len()),
                retry_policy,
            )
        });
        if let Some((id, retry_policy)) = &effect {
            self.checkpoint_session_event(
                SessionEvent::EffectRecorded(EffectEvent::Planned {
                    id: id.clone(),
                    target: EffectTarget::Action(action.clone()),
                    retry_policy: retry_policy.clone(),
                }),
                sink,
            )?;
            self.checkpoint_session_event(
                SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() }),
                sink,
            )?;
        }
        let observation = match self.tools.execute_action(action) {
            Ok(observation) => observation,
            Err(error) => {
                if let Some((id, _retry_policy)) = effect {
                    self.checkpoint_session_event(
                        SessionEvent::EffectRecorded(EffectEvent::Failed {
                            id,
                            error: error.to_string(),
                        }),
                        sink,
                    )?;
                }
                return Err(CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                });
            }
        };
        self.session
            .record_infallible(SessionEvent::KnowledgeObserved(observation.clone()));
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
                .record_infallible(SessionEvent::KnowledgeObserved(ambient.clone()));
            sink.emit(CodingAgentEvent::Observation(ambient.clone()));
            observations.push(ambient);
        }
        if let Some((id, _retry_policy)) = effect {
            self.checkpoint_session_event(
                SessionEvent::EffectRecorded(EffectEvent::Completed {
                    id,
                    outcome: EffectOutcome::Observations(observations.clone()),
                }),
                sink,
            )?;
        }
        let context = render_user_action_context(&executed_action, &observation, self.knowledge());
        let context_message_index = self.conversation().messages().len();
        self.session
            .record(SessionEvent::MessageAppended(ConversationMessage::User(
                UserMessage::new(context),
            )))?;
        self.session
            .record_infallible(SessionEvent::UserActionRecorded(
                UserActionTrace::Semantic {
                    action: executed_action,
                    observations,
                    context_message_index,
                },
            ));
        Ok(observation)
    }

    fn checkpoint_session_event(
        &mut self,
        event: SessionEvent,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<(), CodingAgentError> {
        self.session.record_infallible(event.clone());
        sink.checkpoint(&event)
            .map_err(|message| CodingAgentError::Checkpoint { message })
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
            .record_infallible(SessionEvent::KnowledgeObserved(observation.clone()));
        self.session
            .record_infallible(SessionEvent::UserActionRecorded(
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
    /// a fresh workspace observation so its action domain and compiled tools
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
        let action_domain = derive_action_domain(&knowledge);
        let compiled = self.compiler.compile(&self.surface, &action_domain)?;
        let messages = self.model_conversation().messages().to_vec();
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
            action_domain,
            schema_mode: compiled.mode(),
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

    /// Returns the possibly transformed conversation used for model requests.
    #[must_use]
    pub const fn model_conversation(&self) -> &Conversation {
        self.session.projection().model_conversation()
    }

    /// Replaces the model-visible transcript with a compact user summary.
    ///
    /// The canonical conversation remains append-only. The resulting event
    /// retains both the exact replaced context and the replacement, so replay
    /// and persistence preserve their provenance.
    ///
    /// # Errors
    ///
    /// Returns a conversation error for an empty summary or while tool results
    /// remain pending.
    pub fn compact_context(
        &mut self,
        summary: impl Into<String>,
        producer: impl Into<String>,
        version: impl Into<String>,
    ) -> Result<(), CodingAgentError> {
        if self.model_conversation().pending_tool_results() != 0 {
            return Err(ConversationError::PendingToolResults.into());
        }
        let replacement = Conversation::new(summary)?;
        let transform = ContextTransform::new(
            producer,
            version,
            self.model_conversation().clone(),
            replacement,
        );
        self.session
            .record(SessionEvent::ContextTransformed(transform))?;
        Ok(())
    }

    /// Returns authoritative knowledge accumulated from ambient and tool observations.
    #[must_use]
    pub const fn knowledge(&self) -> &KnowledgeState {
        self.session.projection().knowledge()
    }

    /// Derives the legal semantic next-action domain from current knowledge.
    #[must_use]
    pub fn action_domain(&self) -> ActionDomain {
        derive_action_domain(self.knowledge())
    }

    /// Returns the payload-free execution journal.
    #[must_use]
    pub fn trace(&self) -> &[CodingTraceEvent] {
        self.session.projection().trace()
    }

    /// Returns exact semantic domains, actions, and observations by turn.
    #[must_use]
    pub const fn trajectory(&self) -> &Trajectory {
        self.session.projection().trajectory()
    }

    /// Returns exact model invocations in provider-dispatch order.
    #[must_use]
    pub fn model_invocations(&self) -> &[ModelInvocation] {
        self.session.projection().invocations()
    }

    /// Returns prepared invocations that did not yield accepted responses.
    #[must_use]
    pub fn model_invocation_failures(&self) -> &[ModelInvocationFailure] {
        self.session.projection().invocation_failures()
    }

    /// Returns durable external-effect lifecycle facts.
    #[must_use]
    pub fn effect_events(&self) -> &[EffectEvent] {
        self.session.projection().effect_events()
    }

    /// Returns context transformations in application order.
    #[must_use]
    pub fn context_transforms(&self) -> &[ContextTransform] {
        self.session.projection().context_transforms()
    }

    /// Marks recovered started effects as ambiguous without retrying them.
    pub fn recover_interrupted_effects(&mut self) {
        let interrupted = self.session.projection().interrupted_effects();
        for id in interrupted {
            self.session
                .record_infallible(SessionEvent::EffectRecorded(EffectEvent::Ambiguous { id }));
        }
    }

    /// Returns explicit user actions recorded outside model generation.
    #[must_use]
    pub fn user_actions(&self) -> &[UserActionTrace] {
        self.session.projection().user_actions()
    }

    /// Returns orchestration events appended in this session.
    #[must_use]
    pub fn session_events(&self) -> &[SessionEvent] {
        self.session.events()
    }

    /// Returns a compact position in the orchestration journal.
    #[must_use]
    pub fn session_event_cursor(&self) -> usize {
        self.session.events().len()
    }

    /// Returns events appended after a journal position.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::JournalCursorMismatch`] when the position is
    /// not a prefix of the current journal.
    pub fn session_events_since(
        &self,
        cursor: usize,
    ) -> Result<Vec<SessionEvent>, CodingAgentError> {
        let Some(events) = self.session.events().get(cursor..) else {
            return Err(CodingAgentError::JournalCursorMismatch {
                message: "session-event cursor is not a journal prefix".to_owned(),
            });
        };
        Ok(events.to_vec())
    }

    /// Replays durable orchestration events into this session.
    ///
    /// # Errors
    ///
    /// Returns a conversation error if the journal violates provider-neutral
    /// message ordering.
    pub fn apply_session_events(
        &mut self,
        events: &[SessionEvent],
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
}
