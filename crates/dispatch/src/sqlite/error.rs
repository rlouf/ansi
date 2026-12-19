//! The one error type every Dispatch operation returns.
//!
//! Its variants, messages, and conversions live together so a caller can match
//! on a failure without knowing which table or event produced it.

use std::fmt;

use ansi_journal::{AppendError, VerificationError};
use rusqlite::ffi::ErrorCode;

use crate::identity::{QueueItemId, SessionId};
use crate::routing::SessionError;
use crate::state::TransitionError;

/// Reports a structured Dispatch persistence or journal failure.
#[derive(Debug)]
pub enum DispatchError {
    /// A new event violates journal-v0 append rules.
    Append(AppendError),
    /// Full verification found a semantic journal divergence.
    Verification(VerificationError),
    /// A non-empty database does not declare the Dispatch base schema.
    MissingBaseSchema,
    /// The database belongs to another clean base-schema epoch.
    BaseSchemaEpoch {
        /// Carries the only epoch understood by this crate.
        expected: i64,
        /// Carries the stored unsupported epoch.
        actual: i64,
    },
    /// A read-only open found projections with another layout. Only the
    /// owner of the store rebuilds them.
    ProjectionSchemaEpoch {
        /// Carries the only projection epoch understood by this crate.
        expected: i64,
        /// Carries the stored unsupported projection epoch.
        actual: i64,
    },
    /// A newer release wrote journal entries that this release cannot read.
    JournalLevel {
        /// Carries the highest journal level this release reads.
        supported: i64,
        /// Carries the journal level recorded in the store.
        actual: i64,
    },
    /// External ingress tried to author runtime-owned lifecycle state.
    ReservedRuntimeEvent {
        /// Carries the rejected event type.
        event_type: String,
    },
    /// Routing could not find the triggering durable event.
    IngressEventNotFound {
        /// Carries the requested event id.
        event_id: String,
    },
    /// Routing received the wrong number of explicit lifecycle identities.
    RuntimeEventIdentityCount {
        /// Carries the number required by the deterministic route plan.
        expected: usize,
        /// Carries the number supplied by the caller.
        actual: usize,
    },
    /// One route operation reused the same generated event id.
    DuplicateRuntimeEventIdentity {
        /// Carries the repeated generated id.
        event_id: String,
    },
    /// A generated id already names a different retained journal event.
    RuntimeEventIdentityCollision {
        /// Carries the colliding generated id.
        event_id: String,
    },
    /// A different durable routing decision already closed the ingress item.
    IngressAlreadyRouted {
        /// Carries the triggering event id.
        event_id: String,
    },
    /// An ingress event id extends another's by `_`, so their queue item ids
    /// could collide.
    IngressEventIdOverlaps {
        /// Carries the refused event id.
        event_id: String,
        /// Carries the retained event id it overlaps.
        existing_event_id: String,
    },
    /// A runtime-owned lifecycle event is missing or mistypes one field.
    InvalidLifecycleEvent {
        /// Carries the malformed lifecycle event id.
        event_id: String,
        /// Names the rejected field.
        field: &'static str,
    },
    /// A projected lifecycle fact requested an illegal state-machine edge.
    Transition(TransitionError),
    /// A matched route could not resolve its session template.
    Session(SessionError),
    /// No durable queue, attempt, or wait record names a requested session.
    SessionNotFound {
        /// Carries the unknown session identity.
        session_id: SessionId,
    },
    /// Durable records disagree about the agent that owns a session.
    SessionOwnerConflict {
        /// Carries the ambiguous session identity.
        session_id: SessionId,
        /// Carries every observed owner in lexical order.
        agent_ids: Vec<String>,
    },
    /// A derived read-model row cannot be rehydrated as its public type.
    CorruptProjection {
        /// Names the malformed projection table.
        table: &'static str,
        /// Names the malformed column.
        field: &'static str,
    },
    /// A claim or lease input cannot identify safe live ownership.
    InvalidCoordinationInput {
        /// Names the invalid field.
        field: &'static str,
    },
    /// A fenced mutation no longer owns the queue item.
    ClaimNotCurrent {
        /// Carries the queue item whose ownership check failed.
        queue_item_id: QueueItemId,
    },
    /// A cancellation caller named a session that does not own the work.
    CancellationSessionMismatch {
        /// Carries the session asserted by the caller.
        expected: String,
        /// Carries the queue item's actual session when it has one.
        actual: Option<String>,
    },
    /// A cancellation handle does not identify a supported resource kind.
    InvalidCancellationHandle {
        /// Carries the malformed handle.
        handle: String,
    },
    /// No durable cancellable resource has the requested handle.
    CancellationResourceNotFound {
        /// Carries the unknown handle.
        handle: String,
    },
    /// An asserted agent or session does not own the resource.
    CancellationAuthorityMismatch {
        /// Carries the resource protected by the ownership check.
        handle: String,
    },
    /// A proposed successful result cannot be committed safely.
    InvalidCompletion {
        /// Names the malformed or unsupported result field.
        field: &'static str,
    },
    /// A trace value does not match its claimed immutable address.
    /// A journal read travelled through a transport that failed or answered
    /// with something the reader could not decode.
    Transport {
        /// Describes the failed read.
        detail: String,
    },
    InvalidTrace {
        /// Carries the claimed immutable address.
        identifier: String,
        /// Names the rejected trace field.
        field: &'static str,
    },
    /// A stored immutable trace value cannot be rehydrated safely.
    CorruptTrace {
        /// Carries the stored immutable address.
        identifier: String,
        /// Names the rejected trace field.
        field: &'static str,
    },
    /// A retained journal row cannot reconstruct its logical proof value.
    CorruptJournal {
        /// Locates the malformed row when its cursor was readable.
        cursor: Option<u64>,
        /// Names the malformed storage field.
        field: &'static str,
    },
    /// SQLite could not acquire a required lock before the configured timeout.
    StorageBusy {
        /// Names the operation that could not acquire ownership.
        operation: &'static str,
    },
    /// SQLite rejected or could not complete a storage operation.
    Database {
        /// Names the failed storage operation.
        operation: &'static str,
        /// The storage backend's own error, kept as the source without
        /// exposing its type.
        source: Box<dyn std::error::Error + Send + Sync>,
    },
}

impl DispatchError {
    /// Returns a stable machine-readable failure class.
    pub fn reason(&self) -> &'static str {
        match self {
            DispatchError::Append(_error) => "append",
            DispatchError::Verification(_error) => "verification",
            DispatchError::MissingBaseSchema => "missing_base_schema",
            DispatchError::BaseSchemaEpoch {
                expected: _expected,
                actual: _actual,
            } => "base_schema_epoch",
            DispatchError::ProjectionSchemaEpoch {
                expected: _expected,
                actual: _actual,
            } => "projection_schema_epoch",
            DispatchError::JournalLevel {
                supported: _supported,
                actual: _actual,
            } => "journal_level",
            DispatchError::ReservedRuntimeEvent {
                event_type: _event_type,
            } => "reserved_runtime_event",
            DispatchError::IngressEventNotFound {
                event_id: _event_id,
            } => "ingress_event_not_found",
            DispatchError::RuntimeEventIdentityCount {
                expected: _expected,
                actual: _actual,
            } => "runtime_event_identity_count",
            DispatchError::DuplicateRuntimeEventIdentity {
                event_id: _event_id,
            } => "duplicate_runtime_event_identity",
            DispatchError::RuntimeEventIdentityCollision {
                event_id: _event_id,
            } => "runtime_event_identity_collision",
            DispatchError::IngressAlreadyRouted {
                event_id: _event_id,
            } => "ingress_already_routed",
            DispatchError::IngressEventIdOverlaps {
                event_id: _event_id,
                existing_event_id: _existing_event_id,
            } => "ingress_event_id_overlaps",
            DispatchError::InvalidLifecycleEvent {
                event_id: _event_id,
                field: _field,
            } => "invalid_lifecycle_event",
            DispatchError::Transition(TransitionError::Queue {
                previous: _previous,
                current: _current,
            }) => "queue_transition",
            DispatchError::Transition(TransitionError::Attempt {
                previous: _previous,
                current: _current,
            }) => "attempt_transition",
            DispatchError::Session(_error) => "session",
            DispatchError::SessionNotFound {
                session_id: _session_id,
            } => "session_not_found",
            DispatchError::SessionOwnerConflict {
                session_id: _session_id,
                agent_ids: _agent_ids,
            } => "session_owner_conflict",
            DispatchError::CorruptProjection {
                table: _table,
                field: _field,
            } => "corrupt_projection",
            DispatchError::InvalidCoordinationInput { field: _field } => {
                "invalid_coordination_input"
            }
            DispatchError::ClaimNotCurrent {
                queue_item_id: _queue_item_id,
            } => "claim_not_current",
            DispatchError::CancellationSessionMismatch {
                expected: _expected,
                actual: _actual,
            } => "cancellation_session_mismatch",
            DispatchError::InvalidCancellationHandle { handle: _handle } => {
                "invalid_cancellation_handle"
            }
            DispatchError::CancellationResourceNotFound { handle: _handle } => {
                "cancellation_resource_not_found"
            }
            DispatchError::CancellationAuthorityMismatch { handle: _handle } => {
                "cancellation_authority_mismatch"
            }
            DispatchError::InvalidCompletion { field: _field } => "invalid_completion",
            DispatchError::Transport { detail: _detail } => "transport",
            DispatchError::InvalidTrace {
                identifier: _identifier,
                field: _field,
            } => "invalid_trace",
            DispatchError::CorruptTrace {
                identifier: _identifier,
                field: _field,
            } => "corrupt_trace",
            DispatchError::CorruptJournal {
                cursor: _cursor,
                field: _field,
            } => "corrupt_journal",
            DispatchError::StorageBusy {
                operation: _operation,
            } => "storage_busy",
            DispatchError::Database {
                operation: _operation,
                source: _source,
            } => "database",
        }
    }
}

impl fmt::Display for DispatchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DispatchError::Append(error) => error.fmt(formatter),
            DispatchError::Verification(error) => error.fmt(formatter),
            DispatchError::MissingBaseSchema => {
                formatter.write_str("non-empty database has no Dispatch base schema")
            }
            DispatchError::BaseSchemaEpoch { expected, actual } => write!(
                formatter,
                "unsupported Dispatch base schema epoch {actual}; expected {expected}"
            ),
            DispatchError::ProjectionSchemaEpoch { expected, actual } => write!(
                formatter,
                "the store has Dispatch projection schema epoch {actual} and this reader needs \
                 {expected}; the runtime that owns the store rebuilds its projections at start"
            ),
            DispatchError::JournalLevel { supported, actual } => write!(
                formatter,
                "the store is at journal level {actual}; this release reads up to level \
                 {supported}; use a newer release of ansi"
            ),
            DispatchError::ReservedRuntimeEvent { event_type } => write!(
                formatter,
                "external event ingress cannot accept runtime-owned type {event_type:?}"
            ),
            DispatchError::IngressEventNotFound { event_id } => {
                write!(formatter, "ingress event {event_id:?} was not found")
            }
            DispatchError::RuntimeEventIdentityCount { expected, actual } => write!(
                formatter,
                "routing requires {expected} runtime event identities, got {actual}"
            ),
            DispatchError::DuplicateRuntimeEventIdentity { event_id } => write!(
                formatter,
                "route operation repeats runtime event identity {event_id:?}"
            ),
            DispatchError::RuntimeEventIdentityCollision { event_id } => write!(
                formatter,
                "runtime event identity {event_id:?} already names different content"
            ),
            DispatchError::IngressAlreadyRouted { event_id } => write!(
                formatter,
                "ingress event {event_id:?} already has a different durable route"
            ),
            DispatchError::IngressEventIdOverlaps {
                event_id,
                existing_event_id,
            } => write!(
                formatter,
                "ingress event id {event_id:?} overlaps retained event id \
                 {existing_event_id:?}: one extends the other by `_`, so their \
                 queue item ids could collide"
            ),
            DispatchError::InvalidLifecycleEvent { event_id, field } => write!(
                formatter,
                "runtime lifecycle event {event_id:?} has invalid field {field:?}"
            ),
            DispatchError::Transport { detail } => formatter.write_str(detail),
            DispatchError::InvalidTrace { identifier, field } => write!(
                formatter,
                "trace value {identifier:?} has invalid field {field:?}"
            ),
            DispatchError::CorruptTrace { identifier, field } => write!(
                formatter,
                "stored trace value {identifier:?} has corrupt field {field:?}"
            ),
            DispatchError::Transition(error) => error.fmt(formatter),
            DispatchError::Session(error) => error.fmt(formatter),
            DispatchError::SessionNotFound { session_id } => {
                write!(formatter, "unknown session {session_id:?}")
            }
            DispatchError::SessionOwnerConflict {
                session_id,
                agent_ids,
            } => write!(
                formatter,
                "session {session_id:?} has conflicting owners: {}",
                agent_ids.join(", ")
            ),
            DispatchError::CorruptProjection { table, field } => {
                write!(formatter, "corrupt projection field {table}.{field}")
            }
            DispatchError::InvalidCoordinationInput { field } => {
                write!(formatter, "invalid coordination input {field:?}")
            }
            DispatchError::ClaimNotCurrent { queue_item_id } => {
                write!(
                    formatter,
                    "claim for queue item {queue_item_id} is not current"
                )
            }
            DispatchError::CancellationSessionMismatch { expected, actual } => write!(
                formatter,
                "cancellation session {expected:?} does not own queue session {actual:?}"
            ),
            DispatchError::InvalidCancellationHandle { handle } => write!(
                formatter,
                "cancellation handle {handle:?} must identify a wait or deferred publication"
            ),
            DispatchError::CancellationResourceNotFound { handle } => {
                write!(formatter, "unknown cancellation resource {handle:?}")
            }
            DispatchError::CancellationAuthorityMismatch { handle } => {
                write!(formatter, "cancellation caller does not own {handle:?}")
            }
            DispatchError::InvalidCompletion { field } => {
                write!(formatter, "invalid attempt completion field {field:?}")
            }
            DispatchError::CorruptJournal { cursor, field } => {
                write!(
                    formatter,
                    "corrupt journal field {field:?} at cursor {cursor:?}"
                )
            }
            DispatchError::StorageBusy { operation } => {
                write!(
                    formatter,
                    "Dispatch storage remained busy during {operation}"
                )
            }
            DispatchError::Database { operation, source } => {
                write!(
                    formatter,
                    "Dispatch database failed during {operation}: {source}"
                )
            }
        }
    }
}

impl std::error::Error for DispatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DispatchError::Append(error) => Some(error),
            DispatchError::Verification(error) => Some(error),
            DispatchError::MissingBaseSchema => None,
            DispatchError::BaseSchemaEpoch {
                expected: _expected,
                actual: _actual,
            } => None,
            DispatchError::ProjectionSchemaEpoch {
                expected: _expected,
                actual: _actual,
            } => None,
            DispatchError::JournalLevel {
                supported: _supported,
                actual: _actual,
            } => None,
            DispatchError::ReservedRuntimeEvent {
                event_type: _event_type,
            } => None,
            DispatchError::IngressEventNotFound {
                event_id: _event_id,
            } => None,
            DispatchError::RuntimeEventIdentityCount {
                expected: _expected,
                actual: _actual,
            } => None,
            DispatchError::DuplicateRuntimeEventIdentity {
                event_id: _event_id,
            } => None,
            DispatchError::RuntimeEventIdentityCollision {
                event_id: _event_id,
            } => None,
            DispatchError::IngressAlreadyRouted {
                event_id: _event_id,
            } => None,
            DispatchError::IngressEventIdOverlaps {
                event_id: _event_id,
                existing_event_id: _existing_event_id,
            } => None,
            DispatchError::InvalidLifecycleEvent {
                event_id: _event_id,
                field: _field,
            } => None,
            DispatchError::Transition(error) => Some(error),
            DispatchError::Session(error) => Some(error),
            DispatchError::SessionNotFound {
                session_id: _session_id,
            } => None,
            DispatchError::SessionOwnerConflict {
                session_id: _session_id,
                agent_ids: _agent_ids,
            } => None,
            DispatchError::CorruptProjection {
                table: _table,
                field: _field,
            } => None,
            DispatchError::InvalidCoordinationInput { field: _field } => None,
            DispatchError::ClaimNotCurrent {
                queue_item_id: _queue_item_id,
            } => None,
            DispatchError::CancellationSessionMismatch {
                expected: _expected,
                actual: _actual,
            } => None,
            DispatchError::InvalidCancellationHandle { handle: _handle } => None,
            DispatchError::CancellationResourceNotFound { handle: _handle } => None,
            DispatchError::CancellationAuthorityMismatch { handle: _handle } => None,
            DispatchError::InvalidCompletion { field: _field } => None,
            DispatchError::Transport { detail: _detail } => None,
            DispatchError::InvalidTrace {
                identifier: _identifier,
                field: _field,
            } => None,
            DispatchError::CorruptTrace {
                identifier: _identifier,
                field: _field,
            } => None,
            DispatchError::CorruptJournal {
                cursor: _cursor,
                field: _field,
            } => None,
            DispatchError::StorageBusy {
                operation: _operation,
            } => None,
            DispatchError::Database {
                operation: _operation,
                source,
            } => Some(source.as_ref()),
        }
    }
}

impl From<AppendError> for DispatchError {
    fn from(error: AppendError) -> Self {
        DispatchError::Append(error)
    }
}

impl From<TransitionError> for DispatchError {
    fn from(error: TransitionError) -> Self {
        DispatchError::Transition(error)
    }
}

impl From<SessionError> for DispatchError {
    fn from(error: SessionError) -> Self {
        DispatchError::Session(error)
    }
}

pub(super) fn database_error(operation: &'static str, error: rusqlite::Error) -> DispatchError {
    let code = error.sqlite_error_code();
    if code == Some(ErrorCode::DatabaseBusy) || code == Some(ErrorCode::DatabaseLocked) {
        return DispatchError::StorageBusy { operation };
    }
    DispatchError::Database {
        operation,
        source: Box::new(error),
    }
}
