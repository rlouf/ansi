//! Queue items, routing outcomes, and the claims and locks that hold them.
//!
//! These are the read models of work waiting for, or held by, a worker.

use ansi_journal::Event;
use serde::{Deserialize, Serialize};

use crate::identity::{ClaimToken, QueueItemId, SessionId};
use crate::routing::RouteDecision;
use crate::state::QueueItemStatus;

/// Describes one durable event-to-agent routing read model.
///
/// Claims and leases are coordination state. Their visible owner and deadline
/// are included for inspection, but claim tokens are returned only by claim
/// operations.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QueueItem {
    #[serde(rename = "queue_item_id")]
    pub(crate) id: QueueItemId,
    pub(crate) event_id: String,
    pub(crate) target_agent: String,
    pub(crate) project_revision: Option<String>,
    pub(crate) session_id: Option<SessionId>,
    pub(crate) lock_keys: Vec<String>,
    pub(crate) input_cursor: u64,
    pub(crate) status: QueueItemStatus,
    pub(crate) available_at: Option<i64>,
    pub(crate) claimed_by: Option<String>,
    pub(crate) claimed_until: Option<i64>,
    pub(crate) cancellation_requested_event_id: Option<String>,
    pub(crate) cancellation_requested_at: Option<i64>,
    pub(crate) cancellation_reason: Option<String>,
    pub(crate) attempt_count: u32,
    pub(crate) last_error: Option<String>,
    pub(crate) updated_at: i64,
}

impl QueueItem {
    /// Returns the retry-stable queue item identity.
    pub fn id(&self) -> &QueueItemId {
        &self.id
    }

    /// Returns the triggering journal event id.
    pub fn event_id(&self) -> &str {
        &self.event_id
    }

    /// Returns the bound agent, or an empty string before routing.
    pub fn target_agent(&self) -> &str {
        &self.target_agent
    }

    /// Returns the authored project revision selected during routing.
    pub fn project_revision(&self) -> Option<&str> {
        self.project_revision.as_deref()
    }

    /// Returns the session resolved before execution.
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// Returns authored exclusion keys in declaration order.
    pub fn lock_keys(&self) -> &[String] {
        &self.lock_keys
    }

    /// Returns the triggering event's journal cursor.
    pub fn input_cursor(&self) -> u64 {
        self.input_cursor
    }

    /// Returns the projected lifecycle state.
    pub fn status(&self) -> QueueItemStatus {
        self.status
    }

    /// Returns the earliest execution time for available work.
    pub fn available_at(&self) -> Option<i64> {
        self.available_at
    }

    /// Returns the current coordination owner when one exists.
    pub fn claimed_by(&self) -> Option<&str> {
        self.claimed_by.as_deref()
    }

    /// Returns the current lease deadline in Unix milliseconds.
    pub fn claimed_until(&self) -> Option<i64> {
        self.claimed_until
    }

    /// Returns the durable cancellation-intent event when one exists.
    pub fn cancellation_requested_event_id(&self) -> Option<&str> {
        self.cancellation_requested_event_id.as_deref()
    }

    /// Returns when cancellation intent first became durable.
    pub fn cancellation_requested_at(&self) -> Option<i64> {
        self.cancellation_requested_at
    }

    /// Returns the first durable cancellation reason when supplied.
    pub fn cancellation_reason(&self) -> Option<&str> {
        self.cancellation_reason.as_deref()
    }

    /// Returns the largest started attempt number.
    pub fn attempt_count(&self) -> u32 {
        self.attempt_count
    }

    /// Returns the latest projected execution error.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns the lifecycle update time in Unix milliseconds.
    pub fn updated_at(&self) -> i64 {
        self.updated_at
    }
}

/// Returns the decisions and durable lifecycle events from one routing pass.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingOutcome {
    pub(crate) decisions: Vec<RouteDecision>,
    pub(crate) events: Vec<Event>,
}

/// Proves one worker's current live ownership of a queue item.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueueClaim {
    pub(crate) queue_item_id: QueueItemId,
    pub(crate) worker_name: String,
    pub(crate) token: ClaimToken,
    pub(crate) claimed_until: i64,
}

impl QueueClaim {
    /// Returns the owned queue item.
    pub fn queue_item_id(&self) -> &QueueItemId {
        &self.queue_item_id
    }

    /// Returns the worker name included in every fencing check.
    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }

    /// Returns the opaque fencing token.
    pub fn token(&self) -> &ClaimToken {
        &self.token
    }

    /// Returns the original lease deadline in Unix milliseconds.
    ///
    /// Renewing a claim updates durable coordination state, not this immutable
    /// receipt. Use [`crate::Dispatch::claim_is_current`] for authority.
    pub fn claimed_until(&self) -> i64 {
        self.claimed_until
    }

    /// Returns a receipt with another token for an explicit fencing check.
    pub fn with_token(&self, token: ClaimToken) -> Self {
        QueueClaim {
            queue_item_id: self.queue_item_id.clone(),
            worker_name: self.worker_name.clone(),
            token,
            claimed_until: self.claimed_until,
        }
    }
}

/// Describes one currently held mutual-exclusion key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockLease {
    pub(crate) key: String,
    pub(crate) owner: ClaimToken,
    pub(crate) acquired_at: i64,
    pub(crate) expires_at: i64,
}

impl LockLease {
    /// Returns the authored exclusion key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns the claim token that owns the lock.
    pub fn owner(&self) -> &ClaimToken {
        &self.owner
    }

    /// Returns the acquisition time in Unix milliseconds.
    pub fn acquired_at(&self) -> i64 {
        self.acquired_at
    }

    /// Returns the exclusive lease deadline in Unix milliseconds.
    pub fn expires_at(&self) -> i64 {
        self.expires_at
    }
}

impl RoutingOutcome {
    /// Returns decisions in normalized route declaration order.
    pub fn decisions(&self) -> &[RouteDecision] {
        &self.decisions
    }

    /// Returns retained lifecycle events in journal order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }
}
