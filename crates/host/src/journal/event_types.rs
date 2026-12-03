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
/// Recorded while a delegated child workspace is being prepared.
pub const JOB_PREPARING: &str = "ansi.job.preparing";
/// Recorded when delegated child setup fails before execution.
pub const JOB_SETUP_FAILED: &str = "ansi.job.setup_failed";
/// Recorded with a history-truncation notice on a delegated child.
pub const JOB_HISTORY_NOTICE: &str = "ansi.job.history_notice";
/// Recorded when a delegated child opens an executor lease.
pub const JOB_EXECUTOR_STARTED: &str = "ansi.job.executor_started";
/// Recorded when a delegated child closes its executor lease.
pub const JOB_EXECUTOR_CLOSED: &str = "ansi.job.executor_closed";
/// Recorded when a delegated child asks the user or parent a question.
pub const JOB_QUESTION: &str = "ansi.job.question";
/// Recorded when an answer is supplied to a pending child question.
pub const JOB_ANSWER: &str = "ansi.job.answer";
/// Recorded when terminal input is claimed for a child question.
pub const JOB_INPUT_CLAIMED: &str = "ansi.job.input_claimed";
/// Recorded when a child question is closed.
pub const JOB_QUESTION_CLOSED: &str = "ansi.job.question_closed";
/// Recorded when a delegated child enters a blocked state.
pub const JOB_BLOCKED: &str = "ansi.job.blocked";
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
