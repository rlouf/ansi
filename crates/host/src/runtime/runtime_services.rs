//! The services a runtime is assembled from, each testable without an actor:
//! who owns a runtime and where its files live (`lifecycle`), when declared
//! schedules fire (`scheduler`), the adapters that give the agent crate a
//! clock, ids, and sinks (`adapters`), and what the journal says about a
//! session's children (`delegation`).
//!
//! The re-exports below are the names the rest of the host and the binary
//! use, so a service can be split without its callers changing.

use ansi_session::delegation;
pub use delegation::{
    ChildWorkspace, Delegation, TreeLimits, delegation_of, delegations, session_status,
};

use ansi_frontend::lifecycle;
pub use lifecycle::{
    DEFAULT_TRIAL_PERIOD, FailedRelease, GoBack, GoBackError, ReleaseError, ReleaseList,
    ReleaseRecord, ReleaseStore, RuntimeLease, RuntimeLifecycleError, RuntimeLifecycleErrorKind,
    RuntimeMetadata, RuntimeOwnerMode, RuntimePaths, RuntimePhase, RuntimeSocketDisposition,
    RuntimeSocketReconciliation, Snapshot, StartDecision, Started, Trial, TrialFailure,
    forget_failure, journal_cannot_be_saved, make_permanent, permanent_runtime, record_clean_stop,
    record_failed_start, record_start, record_unhealthy, release_digest_at, running_release_digest,
};
pub(crate) use lifecycle::{prepare_socket_dir, runtime_dir};

mod scheduler;
pub use scheduler::{ScheduleStatus, Scheduler, SchedulerError, SchedulerErrorKind};

mod adapters;
pub use adapters::{CancellationToken, SystemClock, UuidIdSource};
