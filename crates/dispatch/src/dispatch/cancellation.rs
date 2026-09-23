//! Identities and outcomes of cancelling a run or queue item.
//!
//! Cancellation is requested and then finalized, so each step carries its own
//! event identities.

use ansi_journal::Event;

use super::RuntimeEventIdentity;
use crate::identity::QueueItemId;

/// Supplies event identities for cancellation intent and terminal closure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CancellationIdentities {
    pub(crate) requested: RuntimeEventIdentity,
    pub(crate) cancelled: RuntimeEventIdentity,
}

/// Supplies terminal identities when recovery closes requested cancellation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CancellationFinalizationIdentities {
    pub(crate) attempt_cancelled: RuntimeEventIdentity,
    pub(crate) queue_cancelled: RuntimeEventIdentity,
}

impl CancellationFinalizationIdentities {
    /// Creates attempt-then-queue identities in journal commit order.
    pub fn new(
        attempt_cancelled: RuntimeEventIdentity,
        queue_cancelled: RuntimeEventIdentity,
    ) -> Self {
        CancellationFinalizationIdentities {
            attempt_cancelled,
            queue_cancelled,
        }
    }
}

impl CancellationIdentities {
    /// Creates the two identities in journal commit order.
    pub fn new(requested: RuntimeEventIdentity, cancelled: RuntimeEventIdentity) -> Self {
        CancellationIdentities {
            requested,
            cancelled,
        }
    }
}

/// Describes the durable disposition of one cancellation request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancellationStatus {
    /// No queue item had the requested identity.
    Unknown,
    /// Intent is durable while a claimed attempt cooperatively stops.
    Cancelling,
    /// Queued work became terminal in the same transaction as intent.
    Cancelled,
    /// The item was already cancelled by the retained request.
    AlreadyCancelled,
    /// Another terminal outcome won before cancellation.
    AlreadyTerminal,
}

/// Returns cancellation status and any facts retained by this operation.
#[derive(Clone, Debug, PartialEq)]
pub struct CancellationOutcome {
    pub(crate) queue_item_id: Option<QueueItemId>,
    pub(crate) status: CancellationStatus,
    pub(crate) changed: bool,
    pub(crate) events: Vec<Event>,
}

impl CancellationOutcome {
    /// Returns the resolved queue item, or `None` for an unknown identity.
    pub fn queue_item_id(&self) -> Option<&QueueItemId> {
        self.queue_item_id.as_ref()
    }

    /// Returns the operation's stable disposition.
    pub fn status(&self) -> CancellationStatus {
        self.status
    }

    /// Reports whether this call committed any new fact.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Returns newly inserted or retained cancellation facts in journal order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }
}
