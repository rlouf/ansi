//! Host-layer journal event type names (`ansi.*`), spelled once here so
//! writers, projections, recovery, and friction analysis cannot drift.

/// Prefix shared by all host-level journal event types.
pub const ANSI_EVENT_PREFIX: &str = "ansi.";
/// Prefix shared by runtime-level dispatch event types.
pub const RUNTIME_EVENT_PREFIX: &str = "runtime.";

/// Recorded when a model call finishes.
pub const MODEL_CALL_COMPLETED: &str = "ansi.model_call.completed";
/// Recorded when a tool call begins.
pub const TOOL_CALL_STARTED: &str = "ansi.tool_call.started";
/// Recorded when a tool call completes successfully.
pub const TOOL_CALL_COMPLETED: &str = "ansi.tool_call.completed";
/// Recorded when a tool call fails.
pub const TOOL_CALL_FAILED: &str = "ansi.tool_call.failed";
/// Recorded when a turn terminates in failure.
pub const TURN_FAILED: &str = "ansi.turn.failed";

/// Recorded when context compaction replaces a turn range with a summary.
pub const CONTEXT_COMPACTED: &str = "ansi.context.compacted";
/// Recorded when compacted context is restored.
pub const CONTEXT_RESTORED: &str = "ansi.context.restored";
/// Recorded when a turn or object is pinned in context.
pub const CONTEXT_PINNED: &str = "ansi.context.pinned";
/// Recorded when a context pin is removed.
pub const CONTEXT_UNPINNED: &str = "ansi.context.unpinned";

/// Recorded when a session is forked from an earlier turn.
pub const SESSION_FORKED: &str = "ansi.session.forked";
/// Recorded when a session is named or unnamed.
pub const SESSION_NAMED: &str = "ansi.session.named";
/// Recorded when a human shell binds to a session.
pub const SHELL_BOUND: &str = "ansi.shell.bound";
/// Recorded when a bound shell executes a command.
pub const SHELL_COMMAND: &str = "ansi.shell.command";
/// Recorded when an external runner binds a durable session/thread identifier.
pub const EXTERNAL_SESSION_BOUND: &str = "ansi.runner.external_session";

/// Prefix shared by delegated child job lifecycle events.
pub const JOB_PREFIX: &str = "ansi.job.";
/// Recorded with the tree limits admitted for a delegated child.
pub const JOB_LIMITS: &str = "ansi.job.limits";
/// Recorded when a delegated child is interrupted by a restart.
pub const JOB_INTERRUPTED: &str = "ansi.job.interrupted";
/// Recorded when a delegated child is cancelled.
pub const JOB_CANCELLED: &str = "ansi.job.cancelled";
/// Recorded when a single run of a delegated child is cancelled.
pub const JOB_RUN_CANCELLED: &str = "ansi.job.run_cancelled";
/// Recorded with the final result of a delegated child.
pub const JOB_RESULT: &str = "ansi.job.result";
/// Recorded when a finished child's result is joined into its parent.
pub const JOB_JOINED: &str = "ansi.job.joined";
