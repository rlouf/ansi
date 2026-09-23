//! The services a runtime is assembled from, each testable without an actor:
//! who owns a runtime and where its files live (`lifecycle`), when declared
//! schedules fire (`scheduler`), how an agent invocation is prepared
//! (`invocation`), the adapters that give the agent crate a clock, ids, and
//! sinks (`adapters`), and what the journal says about a session's children
//! (`delegation`).
//!
//! The re-exports below are the names the rest of the host and the binary
//! use, so a service can be split without its callers changing.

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
