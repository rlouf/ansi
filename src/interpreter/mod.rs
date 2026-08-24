//! Runs stateful coding-agent sessions independently of user-interface concerns.

mod activity;
mod driver;
mod event;
mod host;
pub(crate) mod projection;
mod request;

pub use crate::session::output::{CommandOutcome, CommandResult, RecordedOutput};
pub use crate::session::transcript::ShellInput;
pub use driver::{Interpreter, InterpreterBackend, InterpreterError, StepBudget};
pub use event::{ActivityKind, InterpreterActivity, InterpreterEvent};
pub use host::{HostError, HostProcessStatus, InterpreterHost};
pub use request::{InterpreterCommand, InterpreterOutcome, InterpreterRequest};
