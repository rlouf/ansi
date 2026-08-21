//! Exact semantic turn records used for inspection and evaluation.

use serde::{Deserialize, Serialize};

use crate::provider::conversation::ConversationCursor;
use crate::provider::model::{ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage};
use crate::semantic::action::Action;
use crate::semantic::domain::ActionDomain;
use crate::semantic::observation::Observation;
use crate::semantic::refs::WorkspaceRevision;
use crate::surface::compiler::SchemaConstraintMode;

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
    /// Exact conversation prefix supplied to the model.
    pub conversation: ConversationCursor,
    /// Workspace revision used to derive the action domain.
    pub workspace_revision: Option<WorkspaceRevision>,
    /// Exact knowledge-derived semantic action domain.
    #[serde(alias = "contract")]
    pub action_domain: ActionDomain,
    /// Exact provider-visible structured definitions.
    pub surface: Vec<ModelToolDefinition>,
    /// Generation constraint condition selected for this turn.
    #[serde(alias = "constraint_mode")]
    pub schema_mode: SchemaConstraintMode,
    /// Provider, model, and options that affect the exact request.
    #[serde(default)]
    pub request_metadata: ModelRequestMetadata,
    /// Conversation index of the generated assistant message.
    pub assistant_message_index: usize,
    /// Canonical actions successfully lowered from this model turn.
    pub actions: Vec<Action>,
    /// Typed world observations produced by those actions and refreshes.
    pub observations: Vec<Observation>,
    #[serde(default)]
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
