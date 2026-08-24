//! Runs stateful coding-agent sessions independently of user-interface concerns.

mod activity;
mod driver;
mod event;
mod host;
pub(crate) mod projection;
mod request;
mod session;

pub use crate::session::output::{CommandOutcome, CommandResult, RecordedOutput};
pub use crate::session::transcript::ShellInput;
pub use driver::{Interpreter, InterpreterBackend, InterpreterError, StepBudget};
pub use event::{
    ActivityKind, CommandOutputInspection, ContextInspection, InterpreterActivity,
    InterpreterEvent, InterpreterInspection, InterpreterSessionSummary, SkillInspection,
    TurnInspection, TurnSummary,
};
pub use host::{HostError, HostProcessStatus, InterpreterHost};
pub use request::{InterpreterCommand, InterpreterOutcome, InterpreterRequest};
