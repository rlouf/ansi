//! The names of the journal events Dispatch writes that callers read back.
//! They are format identities, part of the journal, so they are spelled
//! once, here, where they are written.

/// A turn requested in a session.
pub const SESSION_MESSAGE_REQUESTED: &str = "session.message.requested";
/// An attempt at a queue item began.
pub const ATTEMPT_STARTED: &str = "runtime.attempt.started";
/// An attempt finished its work.
pub const ATTEMPT_COMPLETED: &str = "runtime.attempt.completed";
/// An attempt failed.
pub const ATTEMPT_FAILED: &str = "runtime.attempt.failed";
/// An attempt was cancelled.
pub const ATTEMPT_CANCELLED: &str = "runtime.attempt.cancelled";
/// A staged workspace delivery was prepared for an attempt.
pub const DELIVERY_PREPARED: &str = "runtime.delivery.prepared";
/// A staged workspace delivery landed cleanly.
pub const DELIVERY_MERGED: &str = "runtime.delivery.merged";
/// A staged workspace delivery hit a write-scope violation or merge conflict.
pub const DELIVERY_CONFLICTED: &str = "runtime.delivery.conflicted";
/// A staged workspace delivery was aborted after failure, cancellation, or crash recovery.
pub const DELIVERY_ABORTED: &str = "runtime.delivery.aborted";
/// An outbound connector effect was planned for delivery.
pub const EFFECT_PLANNED: &str = "runtime.effect.planned";
