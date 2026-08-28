//! Defines durable identities and retry contracts for external effects.

use serde::{Deserialize, Serialize};

use crate::capability::CapabilityInvocation;
use crate::runtime::trajectory::ModelAttemptId;
use crate::semantic::action::Action;
use crate::semantic::observation::Observation;

const EFFECT_ID_DOMAIN: &str = "ansi 2026-08 external effect";

/// Classifies whether an interrupted external effect can be attempted again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum RetryPolicy {
    /// Allows the same observation-only operation to run again.
    Repeatable,
    /// Allows the same revision-bound content transition to run again.
    ContentIdempotent,
    /// Forbids automatic retry because execution may have changed external state.
    Unsafe,
    /// Allows a provider to deduplicate attempts carrying the same key.
    ProviderDeduplicated(String),
}

/// Identifies one external effect independently of its lifecycle events.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EffectId(String);

impl EffectId {
    /// Derives an effect identity from its model attempt and tool-call position.
    #[must_use]
    pub fn for_model_tool_call(
        attempt: &ModelAttemptId,
        tool_call_id: &str,
        call_index: usize,
    ) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(EFFECT_ID_DOMAIN);
        hasher.update(attempt.as_str().as_bytes());
        hasher.update(tool_call_id.as_bytes());
        hasher.update(&call_index.to_le_bytes());
        Self(format!("eff:{}", hasher.finalize().to_hex()))
    }

    /// Derives an identity for one explicitly submitted user action.
    #[must_use]
    pub fn user_action(sequence: usize) -> Self {
        let mut hasher = blake3::Hasher::new_derive_key(EFFECT_ID_DOMAIN);
        hasher.update(b"user-action");
        hasher.update(&sequence.to_le_bytes());
        Self(format!("eff:{}", hasher.finalize().to_hex()))
    }

    /// Returns the domain-separated effect identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stores the authorized operation governed by an effect lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum EffectTarget {
    /// Executes one canonical semantic action.
    Action(Action),
    /// Executes one extension capability.
    Capability(CapabilityInvocation),
}

/// Stores the authoritative result returned by a completed external effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub enum EffectOutcome {
    /// Contains semantic-world observations.
    Observations(Vec<Observation>),
    /// Contains one extension-capability result.
    Capability(crate::capability::CapabilityOutcome),
}

/// Records one durable fact in an external effect's lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "payload", rename_all = "snake_case")]
pub enum EffectEvent {
    /// Commits the exact operation and retry contract before execution.
    Planned {
        /// Identifies the effect across retries and recovery.
        id: EffectId,
        /// Stores the authorized external operation.
        target: EffectTarget,
        /// Stores the retry contract selected before execution.
        retry_policy: RetryPolicy,
    },
    /// Commits that execution is about to cross the external boundary.
    Started {
        /// Identifies the planned effect.
        id: EffectId,
    },
    /// Records authoritative observations returned by a completed operation.
    Completed {
        /// Identifies the started effect.
        id: EffectId,
        /// Stores the authoritative result produced by the effect.
        outcome: EffectOutcome,
    },
    /// Records a known terminal failure.
    Failed {
        /// Identifies the started effect.
        id: EffectId,
        /// Stores bounded failure diagnostics.
        error: String,
    },
    /// Records a recovered start whose external outcome is unknown.
    Ambiguous {
        /// Identifies the interrupted effect.
        id: EffectId,
    },
}

impl EffectEvent {
    /// Returns the stable effect identity shared by every lifecycle event.
    #[must_use]
    pub const fn id(&self) -> &EffectId {
        match self {
            Self::Planned {
                id,
                target: _target,
                retry_policy: _retry_policy,
            } => id,
            Self::Started { id } => id,
            Self::Completed {
                id,
                outcome: _outcome,
            } => id,
            Self::Failed { id, error: _error } => id,
            Self::Ambiguous { id } => id,
        }
    }
}
