//! Host-layer journal event type names (`ansi.*`), spelled once here so
//! writers, projections, recovery, and friction analysis cannot drift.

pub(crate) const ANSI_EVENT_PREFIX: &str = "ansi.";
pub(crate) const RUNTIME_EVENT_PREFIX: &str = "runtime.";

pub(crate) const MODEL_CALL_COMPLETED: &str = "ansi.model_call.completed";
pub(crate) const TOOL_CALL_STARTED: &str = "ansi.tool_call.started";
pub(crate) const TOOL_CALL_COMPLETED: &str = "ansi.tool_call.completed";
pub(crate) const TOOL_CALL_FAILED: &str = "ansi.tool_call.failed";
pub(crate) const TURN_FAILED: &str = "ansi.turn.failed";

pub(crate) const CONTEXT_COMPACTED: &str = "ansi.context.compacted";
pub(crate) const CONTEXT_RESTORED: &str = "ansi.context.restored";
pub(crate) const CONTEXT_PINNED: &str = "ansi.context.pinned";
pub(crate) const CONTEXT_UNPINNED: &str = "ansi.context.unpinned";

pub(crate) const SESSION_FORKED: &str = "ansi.session.forked";
pub(crate) const SESSION_NAMED: &str = "ansi.session.named";
pub(crate) const SHELL_BOUND: &str = "ansi.shell.bound";
pub(crate) const SHELL_COMMAND: &str = "ansi.shell.command";

pub(crate) const JOB_PREFIX: &str = "ansi.job.";
pub(crate) const JOB_LIMITS: &str = "ansi.job.limits";
pub(crate) const JOB_PREPARING: &str = "ansi.job.preparing";
pub(crate) const JOB_SETUP_FAILED: &str = "ansi.job.setup_failed";
pub(crate) const JOB_HISTORY_NOTICE: &str = "ansi.job.history_notice";
pub(crate) const JOB_EXECUTOR_STARTED: &str = "ansi.job.executor_started";
pub(crate) const JOB_EXECUTOR_CLOSED: &str = "ansi.job.executor_closed";
pub(crate) const JOB_QUESTION: &str = "ansi.job.question";
pub(crate) const JOB_ANSWER: &str = "ansi.job.answer";
pub(crate) const JOB_INPUT_CLAIMED: &str = "ansi.job.input_claimed";
pub(crate) const JOB_QUESTION_CLOSED: &str = "ansi.job.question_closed";
pub(crate) const JOB_BLOCKED: &str = "ansi.job.blocked";
pub(crate) const JOB_INTERRUPTED: &str = "ansi.job.interrupted";
pub(crate) const JOB_CANCELLED: &str = "ansi.job.cancelled";
pub(crate) const JOB_RUN_CANCELLED: &str = "ansi.job.run_cancelled";
pub(crate) const JOB_RESULT: &str = "ansi.job.result";
pub(crate) const JOB_JOINED: &str = "ansi.job.joined";

pub(crate) const LEARN_OUTCOME: &str = "ansi.learn.outcome";
