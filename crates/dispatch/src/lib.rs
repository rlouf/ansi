#![doc = include_str!("../README.md")]

mod dispatch;
pub mod event_types;
mod identity;
mod routing;
mod sqlite;
mod state;

pub use dispatch::{
    Attempt, AttemptCompletion, AttemptCompletionDisposition, AttemptControl, AttemptFailure,
    CancellationFinalizationIdentities, CancellationIdentities, CancellationOutcome,
    CancellationStatus, DeferredPublication, DeferredPublicationStatus, Effect,
    EffectDeliverySemantics, EffectStatus, LockLease, MAILBOX_ARM, MailMessage, QueueClaim,
    QueueItem, ResourceCancellationOutcome, ResourceCancellationStatus, ResourceKind,
    RoutingOutcome, RuntimeEventIdentity, Session, SessionActiveWait, SessionActivityStatus,
    SessionLatestAttempt, SessionMessageIdentities, SessionMessageRequest, StartedAttempt,
    SubmittedSessionMessage, Wait, WaitArm, WaitMode, WaitStatus, Watch,
};
pub use identity::{
    AttemptId, ClaimToken, PublishHandle, QueueItemId, RunId, RuntimeIdParseError, SessionId,
    WaitHandle, attempt_id, attempt_idempotency_key, derived_run_id, effect_key,
    pending_queue_item_id, publish_event_handle, queue_item_attempt_idempotency_key, queue_item_id,
    queue_item_idempotency_key, run_id_for_attempt, safe_agent_id, unhandled_queue_item_id,
    unhandled_queue_item_idempotency_key, wait_handle,
};
pub use routing::{
    EventPattern, PayloadFilterError, Route, RouteDecision, SessionError, SessionRule,
    render_event_template, route_event, validate_payload_filter,
};
pub use sqlite::{
    Dispatch, DispatchError, EntriesAfter, JOURNAL_EXPORT_FORMAT, JOURNAL_LEVEL,
    JournalExportRecord, MAX_WATCHES, MailScan, QueueLane, RELEASE_STARTED_EVENT, Release,
    ReleaseEffect, StoreLayout,
};
pub use state::{
    AttemptFailureCode, AttemptStatus, FailureClass, QueueItemStatus, RetryPolicy,
    RetryPolicyError, StateParseError, TransitionError, classify_attempt_failure_code,
};
