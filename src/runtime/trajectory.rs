//! Exact semantic turn records used for inspection and evaluation.

use serde::{Deserialize, Serialize};

use crate::provider::conversation::ConversationCursor;
use crate::provider::model::{
    ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage, ProviderRequest,
};
use crate::semantic::action::Action;
use crate::semantic::domain::ActionDomain;
use crate::semantic::observation::Observation;
use crate::semantic::refs::WorkspaceRevision;
use crate::skill::SkillDigest;
use crate::surface::compiler::SchemaConstraintMode;

const INVOCATION_ID_DOMAIN: &str = "ansi 2026-08 model invocation";

/// Identifies one exact prepared model attempt.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InvocationId(String);

impl InvocationId {
    /// Returns the domain-separated invocation identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Holds the provider-neutral basis used to prepare one model attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInvocationBasis {
    /// Commits to the exact model-visible conversation prefix.
    pub conversation: ConversationCursor,
    /// Stores the workspace revision used to derive authorization.
    pub workspace_revision: Option<WorkspaceRevision>,
    /// Stores the exact semantic authorization domain.
    pub action_domain: ActionDomain,
    /// Stores the exact provider-visible tool definitions.
    pub surface: Vec<ModelToolDefinition>,
    /// Stores the selected generation-constraint mode.
    pub schema_mode: SchemaConstraintMode,
    /// Stores the exact selected skill catalog digest when skills are enabled.
    pub skill_catalog_digest: Option<SkillDigest>,
    /// Stores ordered active manifest digests.
    pub active_skill_digests: Vec<SkillDigest>,
}

/// Records everything that determined one provider request before dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInvocation {
    id: InvocationId,
    /// Stores the one-based runtime turn number.
    pub turn: usize,
    /// Stores the provider-attempt number within the turn.
    pub attempt: usize,
    /// Commits to the exact settled conversation prefix.
    pub conversation: ConversationCursor,
    /// Stores the workspace revision used to derive authorization.
    pub workspace_revision: Option<WorkspaceRevision>,
    /// Stores the exact semantic authorization domain.
    pub action_domain: ActionDomain,
    /// Stores the exact provider-visible tool definitions.
    pub surface: Vec<ModelToolDefinition>,
    /// Stores the selected generation-constraint mode.
    pub schema_mode: SchemaConstraintMode,
    /// Stores the exact selected skill catalog digest when skills are enabled.
    pub skill_catalog_digest: Option<SkillDigest>,
    /// Stores ordered active manifest digests.
    pub active_skill_digests: Vec<SkillDigest>,
    /// Stores the exact provider request prepared for dispatch.
    pub request: ProviderRequest,
}

impl ModelInvocation {
    /// Creates a stable invocation record from one prepared request.
    #[must_use]
    pub fn new(
        turn: usize,
        attempt: usize,
        basis: ModelInvocationBasis,
        request: ProviderRequest,
    ) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(INVOCATION_ID_DOMAIN);
        hasher.update(&turn.to_le_bytes());
        hasher.update(&attempt.to_le_bytes());
        hasher.update(basis.conversation.chain_digest().as_bytes());
        if let Some(revision) = &basis.workspace_revision {
            hasher.update(revision.as_str().as_bytes());
        }
        hasher.update(request.payload_hash().as_bytes());
        let id = InvocationId(format!("inv:{}", hasher.finalize().to_hex()));
        Self {
            id,
            turn,
            attempt,
            conversation: basis.conversation,
            workspace_revision: basis.workspace_revision,
            action_domain: basis.action_domain,
            surface: basis.surface,
            schema_mode: basis.schema_mode,
            skill_catalog_digest: basis.skill_catalog_digest,
            active_skill_digests: basis.active_skill_digests,
            request,
        }
    }

    /// Returns the stable identity of this attempt.
    #[must_use]
    pub const fn id(&self) -> &InvocationId {
        &self.id
    }
}

/// Records a prepared invocation that did not produce an accepted response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInvocationFailure {
    /// Identifies the failed invocation.
    pub invocation_id: InvocationId,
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
    /// Identifies the exact provider invocation that completed this turn.
    pub invocation_id: InvocationId,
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
