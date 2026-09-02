//! Persists content-addressed objects and append-only session journals.
//!
//! Sessions are written through the interpreter; this module exposes the
//! maintenance operations a headless embedder or an operator needs on a
//! store file: listing, naming, deleting, verifying, rebuilding, pruning.

pub(crate) mod content;
pub(crate) mod journal;

pub use crate::transcript::{SessionError, SessionErrorKind};
pub use journal::{
    SessionDeletion, SessionSummary, StorePruneReport, StoreRebuildReport, StoreVerificationReport,
    delete_session, list_sessions, prune_store, rebuild_store, rename_session, short_session_id,
    validate_session_name, verify_store,
};
