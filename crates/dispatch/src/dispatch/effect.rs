//! Effects and the claims that deliver them.
//!
//! An effect is egress a session asks the runtime to perform; its semantics say
//! whether a delivery may be retried.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::identity::{ClaimToken, QueueItemId};

/// Names the retry guarantee declared for an external effect.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectDeliverySemantics {
    /// A stable provider key deduplicates repeated delivery.
    IdempotentWithKey,
    /// The connector owns deduplication across retries.
    ConnectorDeduplicated,
    /// Repeated delivery is explicitly permitted.
    AtLeastOnce,
    /// An interrupted delivery requires manual resolution.
    UnsafeToRetry,
}

/// Describes the journaled lifecycle of one external effect.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    /// The operation is durable but has not crossed its delivery barrier.
    Planned,
    /// External delivery may have begun.
    Started,
    /// External delivery succeeded.
    Completed,
    /// A retry-safe external delivery failed.
    Failed,
    /// An unsafe delivery may have happened and must not be retried.
    Ambiguous,
}

/// Describes one durable external-effect read model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Effect {
    pub(crate) key: String,
    pub(crate) operation: String,
    pub(crate) semantics: EffectDeliverySemantics,
    pub(crate) scope: String,
    pub(crate) queue_item_id: Option<QueueItemId>,
    pub(crate) params: Map<String, Value>,
    pub(crate) status: EffectStatus,
    pub(crate) result: Option<Map<String, Value>>,
    pub(crate) planned_event_id: String,
    pub(crate) terminal_event_id: Option<String>,
    pub(crate) updated_at: i64,
    pub(crate) delivery_attempts: u32,
    pub(crate) available_at: Option<i64>,
}

impl Effect {
    /// Returns the attempt-independent logical operation key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns the provider-qualified operation name.
    pub fn operation(&self) -> &str {
        &self.operation
    }

    /// Returns the declared retry guarantee.
    pub fn semantics(&self) -> EffectDeliverySemantics {
        self.semantics
    }

    /// Returns the caller-defined identity scope.
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Returns the owning queue item when the scope identifies one.
    pub fn queue_item_id(&self) -> Option<&QueueItemId> {
        self.queue_item_id.as_ref()
    }

    /// Returns the canonical operation parameters.
    pub fn params(&self) -> &Map<String, Value> {
        &self.params
    }

    /// Returns the latest durable lifecycle state.
    pub fn status(&self) -> EffectStatus {
        self.status
    }

    /// Returns the provider result after a terminal observation.
    pub fn result(&self) -> Option<&Map<String, Value>> {
        self.result.as_ref()
    }

    /// Returns the first durable planning fact.
    pub fn planned_event_id(&self) -> &str {
        &self.planned_event_id
    }

    /// Returns the completed, failed, or ambiguous fact when terminal.
    pub fn terminal_event_id(&self) -> Option<&str> {
        self.terminal_event_id.as_deref()
    }

    /// Returns the latest lifecycle time in Unix milliseconds.
    pub fn updated_at(&self) -> i64 {
        self.updated_at
    }

    /// Returns the number of connector delivery attempts for this effect.
    pub fn delivery_attempts(&self) -> u32 {
        self.delivery_attempts
    }

    /// Returns the earliest time when a failed delivery may run again.
    pub fn available_at(&self) -> Option<i64> {
        self.available_at
    }
}

/// Describes one live claim for a connector egress delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressDeliveryClaim {
    pub(crate) effect_key: String,
    pub(crate) worker_name: String,
    pub(crate) token: ClaimToken,
    pub(crate) claimed_until: i64,
}

impl EgressDeliveryClaim {
    /// Returns the durable effect identity for the claimed delivery.
    pub fn effect_key(&self) -> &str {
        &self.effect_key
    }

    /// Returns the worker identity that owns the delivery.
    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }

    /// Returns the claim fence token.
    pub fn token(&self) -> &ClaimToken {
        &self.token
    }

    /// Returns the exclusive claim deadline in Unix milliseconds.
    pub fn claimed_until(&self) -> i64 {
        self.claimed_until
    }
}
