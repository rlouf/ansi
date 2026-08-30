//! Runs a profile-selected conversation-first coding loop.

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
    AssistantMessage, Conversation, ConversationError, ConversationMessage, ToolCall,
    ToolResultMessage, UserMessage,
};
use crate::provider::model::{
    CancellationToken, ConversationModel, ModelError, ModelEvent, ModelEventSink, ModelRequestMode,
    ModelToolDefinition,
};
use crate::semantic::action::Action;
use crate::semantic::domain::{ActionDomain, derive_action_domain};
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::observation::Observation;
use crate::skill::{
    SkillActivation, SkillCatalogSnapshot, SkillManifest, SkillResourceRead, read_skill_resource,
};
use crate::surface::compiler::{
    BaselineSchemaCompiler, SchemaConstraintMode, SurfaceCompileError, ToolSurfaceCompiler,
};
use crate::surface::lowering::{
    AuthorizedInvocation, authorize_invocation, lower_invocation, render_observation,
};
use crate::surface::presentation::{ModelResultErrorCode, ModelSurface, ModelVisibleResult};
use crate::surface::profile::ModelProfile;
use crate::world::filesystem::{FilesystemProvider, FilesystemWorld};
use crate::world::{WorkspaceRefresh, World, WorldError};

use super::context::{
    ContextTransform, Prompt, PromptBuilder, PromptError, PromptProjection, PromptTransform,
};
use super::session::{
    PersistedProjectionFact, RuntimeCheckpoint, SessionEvent, SessionJournal, SessionProjection,
};
use super::trajectory::{
    ActionExecution, ModelAttempt, ModelFailure, ModelOutputRecord, ModelResponse,
    ResponseProjection, Trajectory,
};

const TEXT_CALL_ID_PREFIX: &str = "presentation_text_";

const DEFAULT_MODEL_ATTEMPTS: usize = 3;
const DEFAULT_TOOL_CALLS_PER_TURN: usize = 16;

/// A stateful conversation agent with stateless model and tool adapters.
pub struct CodingAgent<M, T = FilesystemWorld> {
    model: M,
    tools: T,
    profile: ModelProfile,
    surface: ModelSurface,
    skill_catalog: SkillCatalogSnapshot,
    compiler: Arc<dyn ToolSurfaceCompiler>,
    system_prompt: String,
    workspace_root: PathBuf,
    session: SessionJournal,
    recovery: RecoveryConfig,
    prompt_transform: PromptTransform,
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
        let mut registered = BTreeSet::new();
        for contract in FilesystemProvider::contracts() {
            registered.insert(contract.id().clone());
        }
        let surface = ModelSurface::compile(profile.bindings(), &registered)
            .expect("profile targets must belong to the built-in filesystem provider");
        let root = tools.root().to_path_buf();
        Self::from_session(
            model,
            tools,
            task,
            profile,
            surface,
            SkillCatalogSnapshot::empty(),
            &root,
        )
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
        skill_catalog: SkillCatalogSnapshot,
        workspace_root: &Path,
    ) -> Result<Self, ConversationError> {
        let conversation = Conversation::new(task)?;
        Ok(Self::from_conversation(
            model,
            tools,
            profile,
            surface,
            skill_catalog,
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
        skill_catalog: SkillCatalogSnapshot,
        workspace_root: &Path,
    ) -> Self {
        Self::from_conversation(
            model,
            tools,
            profile,
            surface,
            skill_catalog,
            workspace_root,
            Conversation::empty(),
            AgentState::AwaitingUser,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_conversation(
        model: M,
        tools: T,
        profile: ModelProfile,
        surface: ModelSurface,
        skill_catalog: SkillCatalogSnapshot,
        workspace_root: &Path,
        conversation: Conversation,
        state: AgentState,
    ) -> Self {
        let system_prompt = profile.system_prompt(workspace_root);
        let mut agent = Self {
            model,
            tools,
            profile,
            surface,
            compiler: Arc::new(BaselineSchemaCompiler::new()),
            skill_catalog: skill_catalog.clone(),
            system_prompt,
            workspace_root: workspace_root.to_path_buf(),
            session: SessionJournal::new(SessionProjection::from_parts(
                conversation,
                KnowledgeState::new(),
                Vec::new(),
                0,
                state,
            )),
            recovery: RecoveryConfig::default(),
            prompt_transform: PromptTransform::None,
        };
        agent
            .session
            .record_infallible(SessionEvent::SkillCatalogObserved(skill_catalog));
        agent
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

    /// Selects the deterministic context policy applied before model dispatch.
    #[must_use]
    pub const fn with_prompt_transform(mut self, transform: PromptTransform) -> Self {
        self.prompt_transform = transform;
        self
    }

    fn selected_active_skills(&self) -> Vec<&SkillManifest> {
        let mut active = Vec::new();
        for manifest in self.session.projection().active_skills() {
            if self.skill_catalog.get(&manifest.name).is_some() {
                active.push(manifest);
            }
        }
        active
    }

    fn project_prompt(
        &self,
        knowledge: &KnowledgeState,
    ) -> Result<(PromptProjection, ActionDomain, SchemaConstraintMode), CodingAgentError> {
        let action_domain = derive_action_domain(knowledge);
        let compiled = self.compiler.compile(&self.surface, &action_domain)?;
        let builder = PromptBuilder::new(
            &self.system_prompt,
            &self.skill_catalog,
            self.session.projection().active_skills(),
            self.session.projection().skill_resource_reads(),
            self.prompt_transform,
        )
        .with_structural_trim_state(self.session.projection().structural_trim_state());
        let projection = builder.build(self.model_conversation(), compiled.definitions())?;
        Ok((projection, action_domain, compiled.mode()))
    }

    pub(super) fn execute_skill_call(&mut self, call: &ToolCall) -> Option<ModelVisibleResult> {
        if call.name() == "activate_skill" {
            let arguments = match serde_json::from_str::<serde_json::Value>(call.arguments_json()) {
                Ok(arguments) => arguments,
                Err(error) => {
                    return Some(ModelVisibleResult::error(
                        ModelResultErrorCode::InvalidArguments,
                        error.to_string(),
                    ));
                }
            };
            let Some(name) = arguments.get("name").and_then(serde_json::Value::as_str) else {
                return Some(ModelVisibleResult::error(
                    ModelResultErrorCode::InvalidArguments,
                    "activate_skill requires a string name",
                ));
            };
            return Some(self.activate_skill_name(name));
        }
        if call.name() != "read_skill_resource" {
            return None;
        }
        let arguments = match serde_json::from_str::<serde_json::Value>(call.arguments_json()) {
            Ok(arguments) => arguments,
            Err(error) => {
                return Some(ModelVisibleResult::error(
                    ModelResultErrorCode::InvalidArguments,
                    error.to_string(),
                ));
            }
        };
        let Some(skill) = arguments.get("skill").and_then(serde_json::Value::as_str) else {
            return Some(ModelVisibleResult::error(
                ModelResultErrorCode::InvalidArguments,
                "read_skill_resource requires a string skill",
            ));
        };
        let Some(path) = arguments.get("path").and_then(serde_json::Value::as_str) else {
            return Some(ModelVisibleResult::error(
                ModelResultErrorCode::InvalidArguments,
                "read_skill_resource requires a string path",
            ));
        };
        let mut manifest = None;
        for active in self.session.projection().active_skills() {
            if active.name == skill && self.skill_catalog.get(skill).is_some() {
                manifest = Some(active.clone());
                break;
            }
        }
        let Some(manifest) = manifest else {
            return Some(ModelVisibleResult::error(
                ModelResultErrorCode::NotFound,
                format!("skill {skill} is not active"),
            ));
        };
        match read_skill_resource(&manifest, Path::new(path)) {
            Ok(resource) => {
                let contents = resource.contents.clone();
                self.session
                    .record_infallible(SessionEvent::SkillResourceRead(resource));
                Some(ModelVisibleResult::success(contents))
            }
            Err(error) => Some(ModelVisibleResult::error(
                ModelResultErrorCode::InvalidPath,
                error.to_string(),
            )),
        }
    }

    fn activate_skill_name(&mut self, name: &str) -> ModelVisibleResult {
        let Some(manifest) = self.skill_catalog.get(name).cloned() else {
            return ModelVisibleResult::error(
                ModelResultErrorCode::NotFound,
                format!("skill {name} is not in the selected catalog"),
            );
        };
        for active in self.session.projection().active_skills() {
            if active.name == name {
                return ModelVisibleResult::success(format!("skill {name} is already active"));
            }
        }
        self.session
            .record_infallible(SessionEvent::SkillActivated(SkillActivation { manifest }));
        ModelVisibleResult::success(format!("activated skill {name}"))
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
        let ambient = self.observe_knowledge()?;
        let mut knowledge = self.knowledge().clone();
        knowledge.apply(&ambient);
        let (projection, action_domain, schema_mode) = self.project_prompt(&knowledge)?;
        let turn = self.session.projection().turns().saturating_add(1);
        self.session
            .record_infallible(SessionEvent::KnowledgeObserved(ambient));
        self.session
            .record_infallible(SessionEvent::TurnStarted(turn));
        let PromptProjection { prompt, transform } = projection;
        if let Some(transform) = transform {
            self.session
                .record(SessionEvent::ContextTransformed(transform))?;
        }
        let skill_catalog_digest = if self.skill_catalog.effective.is_empty() {
            None
        } else {
            Some(self.skill_catalog.digest.clone())
        };
        let mut active_skill_digests = Vec::new();
        for manifest in self.selected_active_skills() {
            active_skill_digests.push(manifest.digest.clone());
        }
        let attempts = self.recovery.model_attempts_per_turn();
        let preferred_mode = if sink.wants_model_streaming() {
            ModelRequestMode::Streaming
        } else {
            ModelRequestMode::Complete
        };
        let request = self
            .model
            .prepare_request(Arc::clone(&prompt), preferred_mode)
            .map_err(CodingAgentError::Model)?;
        let mut number = 0;
        let (attempt_id, tool_call_count) = loop {
            number += 1;
            let started = Instant::now();
            let attempt = ModelAttempt::new(
                turn,
                number,
                action_domain.clone(),
                schema_mode,
                skill_catalog_digest.clone(),
                active_skill_digests.clone(),
                request.clone(),
            );
            let attempt_id = attempt.id().clone();
            let event = SessionEvent::ModelAttemptPrepared(attempt.clone());
            self.commit_checkpointed(vec![event], sink)?;
            sink.emit(CodingAgentEvent::ModelStarted { attempt: number });
            let cancellation = sink.cancellation_token();
            let mut model_sink = AgentModelEventSink { sink };
            let generated = self
                .model
                .generate_blocking(&attempt.request, &mut model_sink, cancellation)
                .map(|output| (output, attempt_id.clone()))
                .map_err(|error| (error, attempt_id));
            let elapsed_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            sink.emit(CodingAgentEvent::ModelFinished {
                attempt: number,
                elapsed_millis,
            });
            match generated {
                Ok((output, attempt_id)) => {
                    let output = ModelOutputRecord::new(attempt_id.clone(), output);
                    let output_id = output.id().clone();
                    let mut message = output.message.clone();
                    let mut projection = ResponseProjection::Identity;
                    if !message.has_tool_calls() {
                        let content = message.content().to_owned();
                        if let Ok(Some(binding_index)) = self.surface.text_binding(&content) {
                            let name = self
                                .surface
                                .synthetic_name(binding_index)
                                .unwrap_or("presented_command")
                                .to_owned();
                            message = AssistantMessage::new(
                                &content,
                                vec![ToolCall::new(
                                    format!("{TEXT_CALL_ID_PREFIX}{turn}_{number}"),
                                    &name,
                                    serde_json::json!({"command": content}).to_string(),
                                )],
                            );
                            projection = ResponseProjection::TextBinding {
                                binding_index,
                                synthetic_tool_name: name,
                            };
                        }
                    }
                    let tool_call_count = message.tool_calls().len();
                    let response = ModelResponse {
                        attempt_id: attempt_id.clone(),
                        output_id,
                        message,
                        projection,
                    };
                    let validation = self.session.prepare_checkpoint(vec![
                        SessionEvent::ModelOutputReceived(output.clone()),
                        SessionEvent::ModelResponded(response),
                    ]);
                    match validation {
                        Ok(checkpoint) => {
                            self.commit_prepared_checkpoint(checkpoint, sink)?;
                            break (attempt_id, tool_call_count);
                        }
                        Err(error) => {
                            let model_error = ModelError::InvalidResponse {
                                message: format!(
                                    "assistant message violated conversation protocol: {error}"
                                ),
                            };
                            if let Some(failure) = self.record_model_failure(
                                attempt_id,
                                Some(output),
                                number,
                                attempts,
                                model_error.clone(),
                                sink,
                            )? {
                                return Err(failure);
                            }
                            sink.emit(CodingAgentEvent::ModelRetry {
                                attempt: number,
                                error: model_error.to_string(),
                            });
                        }
                    }
                }
                Err((error, attempt_id)) => {
                    if let Some(failure) = self.record_model_failure(
                        attempt_id,
                        None,
                        number,
                        attempts,
                        error.clone(),
                        sink,
                    )? {
                        return Err(failure);
                    }
                    sink.emit(CodingAgentEvent::ModelRetry {
                        attempt: number,
                        error: error.to_string(),
                    });
                }
            }
        };

        let assistant_message_index = self.conversation().messages().len() - 1;
        let terminal = tool_call_count == 0;
        if terminal {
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
            let is_error = if call_index >= self.recovery.tool_calls_per_turn() {
                let result = ModelVisibleResult::error(
                    ModelResultErrorCode::CallLimit,
                    format!(
                        "only {} tool calls may execute in one assistant turn",
                        self.recovery.tool_calls_per_turn()
                    ),
                );
                self.record_presented_result(&call, result, Vec::new(), None, sink)?
            } else {
                self.execute_presented_call(
                    &call,
                    call_index,
                    &attempt_id,
                    assistant_message_index,
                    &action_domain,
                    sink,
                )?
            };
            tool_errors += usize::from(is_error);
        }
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
            .record_infallible(SessionEvent::SkillCatalogObserved(
                self.skill_catalog.clone(),
            ));
        let message = message.into();
        let mut names = Vec::new();
        for manifest in &self.skill_catalog.effective {
            names.push(manifest.name.clone());
        }
        for name in names {
            if mentions_skill(&message, &name) {
                self.activate_skill_name(&name);
            }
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
        let executed_action = action.clone();
        let effect = action_retry_policy(&action)
            .map(|retry_policy| (EffectId::user_action(self.session.cursor()), retry_policy));
        if let Some((id, retry_policy)) = &effect {
            self.commit_checkpointed(
                vec![
                    SessionEvent::EffectRecorded(EffectEvent::Planned {
                        id: id.clone(),
                        target: EffectTarget::Action(action.clone()),
                        retry_policy: retry_policy.clone(),
                    }),
                    SessionEvent::EffectRecorded(EffectEvent::Started { id: id.clone() }),
                ],
                sink,
            )?;
        }
        sink.emit(CodingAgentEvent::ActionStarted(action.clone()));
        let effect_id = effect.as_ref().map(|(id, _retry_policy)| id.clone());
        let cancellation = sink.cancellation_token();
        let execution = match self.tools.execute_action(action, &cancellation) {
            Ok(execution) => execution,
            Err(error) => {
                if let Some(id) = effect_id {
                    self.commit_effect_outcome(
                        vec![SessionEvent::EffectRecorded(EffectEvent::Failed {
                            id: id.clone(),
                            error: error.to_string(),
                        })],
                        id,
                        sink,
                    )?;
                }
                return Err(CodingAgentError::Observation {
                    code: ModelResultErrorCode::Io,
                    message: error.to_string(),
                });
            }
        };
        let observation = execution.primary;
        let mut projected_knowledge = self.knowledge().clone();
        projected_knowledge.apply(&observation);
        let mut observations = vec![observation.clone()];
        let mut events = vec![SessionEvent::KnowledgeObserved(observation.clone())];
        let refresh_error = match execution.refresh {
            WorkspaceRefresh::NotRequired => None,
            WorkspaceRefresh::Observed(workspace) => {
                let ambient = Observation::WorkspaceObserved(workspace);
                projected_knowledge.apply(&ambient);
                events.push(SessionEvent::KnowledgeObserved(ambient.clone()));
                observations.push(ambient);
                None
            }
            WorkspaceRefresh::Failed(error) => Some(error.to_string()),
        };
        if let Some(id) = &effect_id {
            events.push(SessionEvent::EffectRecorded(EffectEvent::Completed {
                id: id.clone(),
                outcome: EffectOutcome::Observations(observations.clone()),
            }));
        }
        let mut context =
            render_user_action_context(&executed_action, &observation, &projected_knowledge);
        if let Some(error) = refresh_error {
            context.push_str(&format!(
                "\nThe action completed, but workspace refresh failed: {error}"
            ));
        }
        let context_message_index = self.conversation().messages().len();
        events.push(SessionEvent::MessageAppended(ConversationMessage::User(
            UserMessage::new(context),
        )));
        events.push(SessionEvent::UserActionRecorded(
            UserActionTrace::Semantic {
                action: executed_action,
                observations: observations.clone(),
                context_message_index,
            },
        ));
        match effect_id {
            Some(effect_id) => {
                self.commit_effect_outcome(events, effect_id, sink)?;
            }
            None => self.session.record_batch(events)?,
        }
        for observation in observations {
            sink.emit(CodingAgentEvent::Observation(observation));
        }
        Ok(observation)
    }

    fn commit_checkpointed(
        &mut self,
        events: Vec<SessionEvent>,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<(), CodingAgentError> {
        let checkpoint = self.session.prepare_checkpoint(events)?;
        self.commit_prepared_checkpoint(checkpoint, sink)
    }

    fn commit_prepared_checkpoint(
        &mut self,
        checkpoint: RuntimeCheckpoint,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<(), CodingAgentError> {
        sink.checkpoint(&checkpoint)
            .map_err(|message| CodingAgentError::Checkpoint { message })?;
        self.session.apply_checkpoint(checkpoint);
        Ok(())
    }

    fn commit_effect_outcome(
        &mut self,
        events: Vec<SessionEvent>,
        effect_id: EffectId,
        sink: &mut dyn CodingAgentEventSink,
    ) -> Result<(), CodingAgentError> {
        let checkpoint = self.session.prepare_checkpoint(events)?;
        sink.checkpoint(&checkpoint)
            .map_err(|message| CodingAgentError::EffectOutcomeUncertain { effect_id, message })?;
        self.session.apply_checkpoint(checkpoint);
        Ok(())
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
        let cancellation = sink.cancellation_token();
        let execution = self
            .tools
            .execute_action(action, &cancellation)
            .map_err(|error| CodingAgentError::Observation {
                code: ModelResultErrorCode::Io,
                message: error.to_string(),
            })?;
        let observation = execution.primary;
        sink.emit(CodingAgentEvent::Observation(observation.clone()));
        match execution.refresh {
            WorkspaceRefresh::NotRequired => {}
            WorkspaceRefresh::Observed(workspace) => sink.emit(CodingAgentEvent::Observation(
                Observation::WorkspaceObserved(workspace),
            )),
            WorkspaceRefresh::Failed(error) => sink.emit(CodingAgentEvent::ExecutionFailed {
                error: format!("action completed, but workspace refresh failed: {error}"),
            }),
        }
        Ok(observation)
    }

    /// Builds the exact next provider-neutral prompt without mutating agent state.
    ///
    /// The preview performs a fresh workspace observation so its action domain
    /// and prompt match what generation would use at that moment.
    ///
    /// # Errors
    ///
    /// Returns an observation error when the world cannot be inspected, or a
    /// prompt or compilation error when the next prompt cannot be built.
    pub fn preview_prompt(&mut self) -> Result<PromptPreview, CodingAgentError> {
        let ambient = self.observe_knowledge()?;
        let mut knowledge = self.knowledge().clone();
        knowledge.apply(&ambient);
        let (projection, action_domain, schema_mode) = self.project_prompt(&knowledge)?;
        Ok(PromptPreview {
            prompt: projection.prompt,
            action_domain,
            schema_mode,
        })
    }

    /// Returns the canonical root used by the session environment.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns the append-only provider-neutral transcript.
    #[must_use]
    pub fn conversation(&self) -> &Conversation {
        self.session.projection().conversation()
    }

    /// Returns the possibly transformed conversation used for model requests.
    #[must_use]
    pub fn model_conversation(&self) -> &Conversation {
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

    /// Derives semantic domains, actions, and observations from retained events.
    ///
    /// Ephemeral sessions retain their complete stream. After an explicit
    /// release, persisted callers must inspect released history through their
    /// durable session store.
    #[must_use]
    pub fn trajectory(&self) -> Trajectory {
        Trajectory::from_events(self.session.events())
    }

    /// Returns retained exact model attempts in provider-dispatch order.
    #[must_use]
    pub fn model_attempts(&self) -> &[ModelAttempt] {
        self.session.projection().attempts()
    }

    /// Returns retained exact provider outputs in receipt order.
    #[must_use]
    pub fn model_outputs(&self) -> &[ModelOutputRecord] {
        self.session.projection().outputs()
    }

    /// Returns retained model attempts that did not yield accepted responses.
    #[must_use]
    pub fn model_failures(&self) -> &[ModelFailure] {
        self.session.projection().failures()
    }

    /// Returns retained accepted model responses in session order.
    #[must_use]
    pub fn model_responses(&self) -> &[ModelResponse] {
        self.session.projection().responses()
    }

    /// Returns retained lowered model actions in execution order.
    #[must_use]
    pub fn action_executions(&self) -> &[ActionExecution] {
        self.session.projection().executions()
    }

    /// Returns retained durable external-effect lifecycle facts.
    #[must_use]
    pub fn effect_events(&self) -> &[EffectEvent] {
        self.session.projection().effect_events()
    }

    /// Returns retained context transformations in application order.
    #[must_use]
    pub fn context_transforms(&self) -> &[ContextTransform] {
        self.session.projection().context_transforms()
    }

    /// Settles every incomplete fact from an interrupted model turn.
    ///
    /// # Errors
    ///
    /// Returns a conversation error if the recovered facts cannot extend the
    /// replayed session.
    pub fn recover_interrupted_turn(&mut self) -> Result<(), CodingAgentError> {
        let attempts = self.session.projection().interrupted_attempts();
        let interrupted = self.session.projection().interrupted_effects();
        let pending_calls = self.session.projection().pending_calls();
        let mut events = Vec::new();
        for (attempt_id, output_id) in attempts {
            events.push(SessionEvent::ModelAttemptFailed(ModelFailure {
                attempt_id,
                output_id,
                retryable: false,
                error: "model attempt was interrupted before an outcome was recorded".to_owned(),
            }));
        }
        for id in interrupted {
            events.push(SessionEvent::EffectRecorded(EffectEvent::Ambiguous { id }));
        }
        for (id, name) in pending_calls {
            let result = ToolResultMessage::error(
                id,
                name,
                "execution was interrupted; the external outcome is unknown",
            );
            events.push(SessionEvent::MessageAppended(
                ConversationMessage::ToolResult(result),
            ));
        }
        if self.state() == AgentState::Running {
            events.push(SessionEvent::StateChanged(AgentState::AwaitingUser));
        }
        self.session.record_batch(events)?;
        Ok(())
    }

    /// Returns retained explicit user actions recorded outside model generation.
    #[must_use]
    pub fn user_actions(&self) -> &[UserActionTrace] {
        self.session.projection().user_actions()
    }

    /// Returns the retained tail of orchestration events.
    ///
    /// Ephemeral callers that never invoke [`Self::release_session_events`]
    /// observe the complete session stream.
    #[must_use]
    pub fn session_events(&self) -> &[SessionEvent] {
        self.session.events()
    }

    /// Returns the absolute end position of the orchestration journal.
    #[must_use]
    pub fn session_event_cursor(&self) -> usize {
        self.session.cursor()
    }

    /// Returns retained events appended after an absolute journal position.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::JournalCursorMismatch`] when the position
    /// precedes the retained tail or lies beyond the journal end.
    pub fn session_events_since(
        &self,
        cursor: usize,
    ) -> Result<Vec<SessionEvent>, CodingAgentError> {
        let Some(events) = self.session.events_since(cursor) else {
            return Err(CodingAgentError::JournalCursorMismatch {
                message: "session-event cursor is outside the retained journal tail".to_owned(),
            });
        };
        Ok(events.to_vec())
    }

    /// Releases a retained event prefix after its durable commit succeeds.
    ///
    /// Current conversation, knowledge, state, effect recovery, prompt
    /// behavior, and the absolute journal cursor remain unchanged. Exact
    /// projected history is retained only for the remaining event tail and is
    /// no longer returned by the history accessors or [`Self::trajectory`].
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::JournalCursorMismatch`] when `up_to`
    /// precedes the retained tail or lies beyond the journal end.
    pub fn release_session_events(&mut self, up_to: usize) -> Result<(), CodingAgentError> {
        if !self.session.release(up_to) {
            return Err(CodingAgentError::JournalCursorMismatch {
                message: "release cursor is outside the retained journal tail".to_owned(),
            });
        }
        Ok(())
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
        self.session.record_batch(events.to_vec())?;
        Ok(())
    }

    /// Applies already-persisted events without retaining their payloads.
    ///
    /// The persisted events advance the projection and absolute cursor. This
    /// path is intended for ordered lineage replay before new events are
    /// recorded in the retained tail.
    ///
    /// # Errors
    ///
    /// Returns [`CodingAgentError::JournalCursorMismatch`] while the retained
    /// tail is nonempty, or a conversation error if the persisted lineage
    /// violates provider-neutral message ordering.
    pub fn apply_persisted_session_events(
        &mut self,
        events: &[SessionEvent],
    ) -> Result<(), CodingAgentError> {
        if !self.session.events().is_empty() {
            return Err(CodingAgentError::JournalCursorMismatch {
                message: "persisted events require an empty retained journal tail".to_owned(),
            });
        }
        self.session.apply_persisted(events)?;
        Ok(())
    }

    pub(crate) fn apply_persisted_projection_facts(
        &mut self,
        facts: &[PersistedProjectionFact],
    ) -> Result<(), CodingAgentError> {
        if !self.session.events().is_empty() {
            return Err(CodingAgentError::JournalCursorMismatch {
                message: "persisted facts require an empty retained journal tail".to_owned(),
            });
        }
        self.session.apply_persisted_facts(facts)?;
        Ok(())
    }

    /// Returns the exact system prompt supplied separately to the model.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Returns the configured deterministic context policy.
    #[must_use]
    pub const fn prompt_transform(&self) -> &PromptTransform {
        &self.prompt_transform
    }

    /// Returns the process-selected skill catalog.
    #[must_use]
    pub const fn skill_catalog(&self) -> &SkillCatalogSnapshot {
        &self.skill_catalog
    }

    /// Returns immutable active manifests in durable activation order.
    #[must_use]
    pub fn active_skills(&self) -> &[SkillManifest] {
        self.session.projection().active_skills()
    }

    /// Returns exact durable resource reads in model-visible order.
    #[must_use]
    pub fn skill_resource_reads(&self) -> &[SkillResourceRead] {
        self.session.projection().skill_resource_reads()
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

fn mentions_skill(message: &str, name: &str) -> bool {
    let needle = format!("${}", name);
    let mut remainder = message;
    while let Some(index) = remainder.find(&needle) {
        let before = remainder[..index].chars().next_back();
        let after = remainder[index.saturating_add(needle.len())..]
            .chars()
            .next();
        let before_valid = before.is_none_or(|character| {
            !character.is_ascii_alphanumeric() && character != '_' && character != '-'
        });
        let after_valid = after.is_none_or(|character| {
            !character.is_ascii_alphanumeric() && character != '_' && character != '-'
        });
        if before_valid && after_valid {
            return true;
        }
        remainder = &remainder[index.saturating_add(needle.len())..];
    }
    false
}
