//! Exact semantic turn records used for inspection and evaluation.

use serde::{Deserialize, Serialize};

use crate::provider::conversation::ConversationCursor;
use crate::provider::model::{
    ModelRequest, ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage,
};
use crate::semantic::action::Action;
use crate::semantic::domain::ActionDomain;
use crate::semantic::observation::Observation;
use crate::semantic::refs::WorkspaceRevision;
use crate::skill::SkillDigest;
use crate::surface::compiler::SchemaConstraintMode;

const MODEL_ATTEMPT_ID_DOMAIN: &str = "ansi 2026-08 model attempt";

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
        let mut hasher = blake3::Hasher::new_derive_key(MODEL_ATTEMPT_ID_DOMAIN);
        hasher.update(&turn.to_le_bytes());
        hasher.update(&number.to_le_bytes());
        hasher.update(request.conversation().cursor().chain_digest().as_bytes());
        if let Some(revision) = action_domain.workspace_revision() {
            hasher.update(revision.as_str().as_bytes());
        }
        hasher.update(request.payload_hash().as_bytes());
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

/// Records a model attempt that did not produce an accepted response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFailure {
    /// Identifies the failed attempt.
    pub attempt_id: ModelAttemptId,
    /// Stores bounded provider or protocol diagnostics.
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActionExecutionTrace {
    pub(crate) tool_call_id: String,
    pub(crate) action: Action,
    pub(crate) observations: Vec<Observation>,
}

/// One model turn with the exact semantic domain and resulting world events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTrace {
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
    pub(crate) executions: Vec<ActionExecutionTrace>,
    /// Provider usage metadata when available.
    pub usage: Option<ModelUsage>,
    /// Provider timing metadata when available.
    pub timing: Option<ModelTiming>,
}

/// Complete append-only semantic trajectory for one task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trajectory {
    pub(crate) turns: Vec<TurnTrace>,
}

impl Trajectory {
    /// Creates an empty trajectory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns exact semantic turn records.
    #[must_use]
    pub fn turns(&self) -> &[TurnTrace] {
        &self.turns
    }

    pub(crate) fn push(&mut self, turn: TurnTrace) {
        self.turns.push(turn);
    }
}
