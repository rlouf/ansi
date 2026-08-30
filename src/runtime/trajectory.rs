//! Exact semantic turn records used for inspection and evaluation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::provider::conversation::{AssistantMessage, ConversationCursor};
use crate::provider::model::{
    ModelOutput, ModelRequest, ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage,
    ProviderResponseArtifact,
};
use crate::semantic::action::Action;
use crate::semantic::domain::ActionDomain;
use crate::semantic::observation::Observation;
use crate::semantic::refs::WorkspaceRevision;
use crate::skill::SkillDigest;
use crate::surface::compiler::SchemaConstraintMode;

use super::session::SessionEvent;

const MODEL_ATTEMPT_ID_DOMAIN: &str = "ansi 2026-08 model attempt v2";
const MODEL_OUTPUT_ID_DOMAIN: &str = "ansi 2026-08 model output";

/// Identifies one exact prepared model attempt.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelAttemptId(String);

impl ModelAttemptId {
    /// Returns the domain-separated attempt identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Records one numbered execution of an exact model request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAttempt {
    id: ModelAttemptId,
    /// Stores the one-based runtime turn number.
    pub turn: usize,
    /// Stores this attempt's one-based number within the turn.
    pub number: usize,
    /// Stores the exact semantic authorization domain.
    pub action_domain: ActionDomain,
    /// Stores the selected generation-constraint mode.
    pub schema_mode: SchemaConstraintMode,
    /// Stores the exact selected skill catalog digest when skills are enabled.
    pub skill_catalog_digest: Option<SkillDigest>,
    /// Stores ordered active manifest digests.
    pub active_skill_digests: Vec<SkillDigest>,
    /// Stores the exact model request prepared for dispatch.
    pub request: ModelRequest,
}

impl ModelAttempt {
    /// Creates a stable attempt record from one prepared request.
    #[must_use]
    pub fn new(
        turn: usize,
        number: usize,
        action_domain: ActionDomain,
        schema_mode: SchemaConstraintMode,
        skill_catalog_digest: Option<SkillDigest>,
        active_skill_digests: Vec<SkillDigest>,
        request: ModelRequest,
    ) -> Self {
        let identity = identity_bytes(&(
            &request,
            &action_domain,
            schema_mode,
            &skill_catalog_digest,
            &active_skill_digests,
        ));
        let mut hasher = blake3::Hasher::new_derive_key(MODEL_ATTEMPT_ID_DOMAIN);
        hasher.update(&identity);
        let id = ModelAttemptId(format!("attempt:{}", hasher.finalize().to_hex()));
        Self {
            id,
            turn,
            number,
            action_domain,
            schema_mode,
            skill_catalog_digest,
            active_skill_digests,
            request,
        }
    }

    /// Returns the stable identity of this attempt.
    #[must_use]
    pub const fn id(&self) -> &ModelAttemptId {
        &self.id
    }
}

/// Identifies one exact provider output before runtime acceptance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelOutputId(String);

impl ModelOutputId {
    /// Returns the domain-separated provider-output identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Records one exact provider output before runtime acceptance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOutputRecord {
    id: ModelOutputId,
    /// Identifies the request content that produced this output.
    pub attempt_id: ModelAttemptId,
    /// Stores the provider-normalized assistant message without runtime projection.
    pub message: AssistantMessage,
    /// Stores provider usage metadata when available.
    pub usage: Option<ModelUsage>,
    /// Stores provider timing metadata when available.
    pub timing: Option<ModelTiming>,
    /// Stores the parsed successful provider response when available.
    pub provider_response: Option<ProviderResponseArtifact>,
}

impl ModelOutputRecord {
    /// Creates a stable provider-output record from one completed generation.
    #[must_use]
    pub fn new(attempt_id: ModelAttemptId, output: ModelOutput) -> Self {
        let ModelOutput {
            message,
            usage,
            timing,
            provider_response,
        } = output;
        let identity =
            identity_bytes(&(&attempt_id, &message, &usage, &timing, &provider_response));
        let mut hasher = blake3::Hasher::new_derive_key(MODEL_OUTPUT_ID_DOMAIN);
        hasher.update(&identity);
        let id = ModelOutputId(format!("output:{}", hasher.finalize().to_hex()));
        Self {
            id,
            attempt_id,
            message,
            usage,
            timing,
            provider_response,
        }
    }

    /// Returns the stable identity of this exact provider output.
    #[must_use]
    pub const fn id(&self) -> &ModelOutputId {
        &self.id
    }
}

fn identity_bytes(value: &impl Serialize) -> Vec<u8> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).expect("runtime content identity must serialize");
    bytes
}

/// Records a model attempt that did not produce an accepted response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFailure {
    /// Identifies the failed attempt.
    pub attempt_id: ModelAttemptId,
    /// Identifies provider output rejected after successful generation.
    pub output_id: Option<ModelOutputId>,
    /// Indicates whether retrying the unchanged request is safe.
    pub retryable: bool,
    /// Stores bounded provider or protocol diagnostics.
    pub error: String,
}

/// Describes how runtime acceptance changed one provider output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponseProjection {
    /// Accepts the provider message without changing it.
    Identity,
    /// Converts provider text into one synthetic call from a text binding.
    TextBinding {
        /// Identifies the selected binding in the exact model surface.
        binding_index: usize,
        /// Stores the synthetic accepted tool name.
        synthetic_tool_name: String,
    },
}

/// Records one accepted response from an exact model attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    /// Identifies the attempt that produced this response.
    pub attempt_id: ModelAttemptId,
    /// Identifies the exact provider output accepted by runtime.
    pub output_id: ModelOutputId,
    /// Stores the normalized assistant message accepted into the conversation.
    pub message: AssistantMessage,
    /// Stores the runtime projection from provider output to accepted message.
    pub projection: ResponseProjection,
}

/// Records one lowered action and the observations produced by its execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionExecution {
    /// Identifies the model attempt that requested the action.
    pub attempt_id: ModelAttemptId,
    /// Identifies the provider tool call that was lowered.
    pub tool_call_id: String,
    /// Stores the exact lowered semantic action.
    pub action: Action,
    /// Stores the authoritative observations produced by the action.
    pub observations: Vec<Observation>,
    /// Stores a post-action ambient refresh failure separately from the primary outcome.
    pub refresh_error: Option<String>,
}

/// Represents one model turn derived from authoritative session facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTurn {
    /// One-based runtime turn number.
    pub turn: usize,
    /// Identifies the exact model attempt that completed this turn.
    pub attempt_id: ModelAttemptId,
    /// Exact conversation prefix supplied to the model.
    pub conversation: ConversationCursor,
    /// Workspace revision used to derive the action domain.
    pub workspace_revision: Option<WorkspaceRevision>,
    /// Exact knowledge-derived semantic action domain.
    pub action_domain: ActionDomain,
    /// Exact provider-visible structured definitions.
    pub surface: Vec<ModelToolDefinition>,
    /// Generation constraint condition selected for this turn.
    pub schema_mode: SchemaConstraintMode,
    /// Provider, model, and options that affect the exact request.
    pub request_metadata: ModelRequestMetadata,
    /// Conversation index of the generated assistant message.
    pub assistant_message_index: usize,
    /// Canonical actions successfully lowered from this model turn.
    pub actions: Vec<Action>,
    /// Typed world observations produced by those actions and refreshes.
    pub observations: Vec<Observation>,
    /// Provider usage metadata when available.
    pub usage: Option<ModelUsage>,
    /// Provider timing metadata when available.
    pub timing: Option<ModelTiming>,
}

/// Represents the semantic trajectory derived for one task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trajectory {
    turns: Vec<ModelTurn>,
}

impl Trajectory {
    /// Creates an empty trajectory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns exact semantic turn records.
    #[must_use]
    pub fn turns(&self) -> &[ModelTurn] {
        &self.turns
    }

    pub(crate) fn from_events(events: &[SessionEvent]) -> Self {
        let mut attempts = BTreeMap::new();
        let mut outputs = BTreeMap::new();
        let mut accepted = Vec::new();
        let mut executions = BTreeMap::<ModelAttemptId, Vec<&ActionExecution>>::new();
        let mut turn_start_observations = BTreeMap::new();
        let mut latest_observation = None;
        let mut conversation_messages = None;
        for event in events {
            match event {
                SessionEvent::ModelAttemptPrepared(attempt) => {
                    if conversation_messages.is_none() {
                        conversation_messages =
                            Some(attempt.request.prompt().conversation().messages().len());
                    }
                    attempts.insert(attempt.id().clone(), attempt);
                }
                SessionEvent::ModelOutputReceived(output) => {
                    outputs.insert(output.id().clone(), output);
                }
                SessionEvent::ModelAttemptFailed(_failure) => {}
                SessionEvent::ModelResponded(response) => {
                    let message_index = conversation_messages.unwrap_or(0);
                    conversation_messages = Some(message_index.saturating_add(1));
                    if let Some(attempt) = attempts.get(&response.attempt_id) {
                        accepted.push((*attempt, response, message_index));
                    }
                }
                SessionEvent::ActionExecuted(execution) => {
                    executions
                        .entry(execution.attempt_id.clone())
                        .or_default()
                        .push(execution);
                }
                SessionEvent::EffectRecorded(_effect) => {}
                SessionEvent::ContextTransformed(transform) => {
                    if conversation_messages.is_none() {
                        conversation_messages = Some(transform.source().messages().len());
                    }
                }
                SessionEvent::MessageAppended(_message) => {
                    let message_count = conversation_messages.unwrap_or(0);
                    conversation_messages = Some(message_count.saturating_add(1));
                }
                SessionEvent::KnowledgeObserved(observation) => {
                    latest_observation = Some(observation.clone());
                }
                SessionEvent::UserActionRecorded(_action) => {}
                SessionEvent::TurnStarted(turn) => {
                    if let Some(observation) = &latest_observation {
                        turn_start_observations.insert(*turn, observation.clone());
                    }
                }
                SessionEvent::StateChanged(_state) => {}
                SessionEvent::SkillCatalogObserved(_catalog) => {}
                SessionEvent::SkillActivated(_activation) => {}
                SessionEvent::SkillResourceRead(_resource) => {}
            }
        }

        let mut trajectory = Self::new();
        for (attempt, response, assistant_message_index) in accepted {
            let Some(output) = outputs.get(&response.output_id) else {
                continue;
            };
            let mut actions = Vec::new();
            let mut observations = Vec::new();
            if let Some(observation) = turn_start_observations.get(&attempt.turn) {
                observations.push(observation.clone());
            }
            let mut accepted_calls = BTreeSet::new();
            for call in response.message.tool_calls() {
                accepted_calls.insert(call.id());
            }
            if let Some(executions) = executions.get(&response.attempt_id) {
                for execution in executions {
                    if !accepted_calls.contains(execution.tool_call_id.as_str()) {
                        continue;
                    }
                    actions.push(execution.action.clone());
                    for observation in &execution.observations {
                        observations.push(observation.clone());
                    }
                }
            }
            trajectory.turns.push(ModelTurn {
                turn: attempt.turn,
                attempt_id: response.attempt_id.clone(),
                conversation: attempt.request.prompt().conversation().cursor(),
                workspace_revision: attempt.action_domain.workspace_revision().cloned(),
                action_domain: attempt.action_domain.clone(),
                surface: attempt.request.prompt().tools().to_vec(),
                schema_mode: attempt.schema_mode,
                request_metadata: attempt.request.metadata().clone(),
                assistant_message_index,
                actions,
                observations,
                usage: output.usage.clone(),
                timing: output.timing.clone(),
            });
        }
        trajectory
    }
}
