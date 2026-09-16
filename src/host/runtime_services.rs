//! Reexports focused host services while preserving the existing public API.

mod delegation;
pub use delegation::{Delegation, TreeLimits};
pub(crate) use delegation::{
    child_questions, delegated_session_status, delegation_of, delegations, incomplete_delegations,
    session_status,
};

mod lifecycle;
pub use lifecycle::{
    RuntimeLease, RuntimeLifecycleError, RuntimeLifecycleErrorKind, RuntimeMetadata,
    RuntimeOwnerMode, RuntimePaths, RuntimePhase, RuntimeSocketDisposition,
    RuntimeSocketReconciliation,
};
pub(crate) use lifecycle::{prepare_socket_dir, runtime_dir};

mod scheduler;
pub use scheduler::{ScheduleStatus, Scheduler, SchedulerError, SchedulerErrorKind};

mod invocation;
pub(crate) use invocation::InvocationProfile;
pub use invocation::{
    ExecutorSelection, InvocationInputs, PrepareAgentError, PrepareAgentErrorKind, PreparedAgent,
    prepare_agent,
};

mod adapters;
pub use adapters::{
    CallbackDraftRecorder, CallbackObserver, CancellationToken, SystemClock, UuidIdSource,
};
