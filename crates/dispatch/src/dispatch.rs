//! Public durable runtime inputs and read models.
//!
//! Each concern's types live in a submodule and are re-exported here, so
//! callers name them as `crate::dispatch::X` whichever file defines them.

mod attempt;
mod cancellation;
mod delivery;
mod effect;
mod queue;
mod resource;
mod session;

pub use self::attempt::{
    Attempt, AttemptCompletion, AttemptCompletionDisposition, AttemptControl, AttemptFailure,
    StartedAttempt,
};
pub use self::cancellation::{
    CancellationFinalizationIdentities, CancellationIdentities, CancellationOutcome,
    CancellationStatus,
};
pub use self::delivery::{
    Delivery, DeliveryAborted, DeliveryConflicted, DeliveryMerged, DeliveryPrepared, DeliveryStatus,
};
pub use self::effect::{Effect, EffectDeliverySemantics, EffectStatus, EgressDeliveryClaim};
pub use self::queue::{LockLease, QueueClaim, QueueItem, RoutingOutcome};
pub use self::resource::{
    DeferredPublication, DeferredPublicationStatus, ResourceCancellationOutcome,
    ResourceCancellationStatus, ResourceKind, Wait, WaitStatus,
};
pub use self::session::{
    Session, SessionActiveWait, SessionActivityStatus, SessionLatestAttempt,
    SessionMessageIdentities, SessionMessageRequest, SubmittedSessionMessage,
};
use crate::identity::RuntimeIdParseError;

/// Supplies deterministic identity and time for one runtime-owned event.
///
/// Dispatch owns lifecycle payloads and journal metadata except for these two
/// nondeterministic values. Keeping them explicit makes retries and tests
/// independent of ambient clocks and random-number generators.
///
/// # Examples
///
/// ```
/// let identity = ansi_dispatch::RuntimeEventIdentity::new("evt_runtime_1", 42)?;
/// assert_eq!(identity.id(), "evt_runtime_1");
/// assert_eq!(identity.timestamp_ms(), 42);
/// # Ok::<(), ansi_dispatch::RuntimeIdParseError>(())
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeEventIdentity {
    id: String,
    timestamp_ms: i64,
}

impl RuntimeEventIdentity {
    /// Creates one runtime-event identity after rejecting an empty id.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeIdParseError`] when `id` is empty.
    pub fn new(id: impl Into<String>, timestamp_ms: i64) -> Result<Self, RuntimeIdParseError> {
        let id = id.into();
        if id.is_empty() {
            return Err(RuntimeIdParseError::new("runtime event"));
        }
        Ok(RuntimeEventIdentity { id, timestamp_ms })
    }

    /// Returns the caller-supplied opaque event id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the caller-supplied Unix time in milliseconds.
    pub fn timestamp_ms(&self) -> i64 {
        self.timestamp_ms
    }
}
