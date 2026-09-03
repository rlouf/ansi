//! Runs stateful coding-agent sessions independently of user-interface concerns.
//!
//! A user interface depends on this module alone: every type it needs to
//! submit input, render events, or show history is defined or re-exported here.

mod activity;
mod coordinator;
mod driver;
mod event;
mod host;
pub(crate) mod inspect;
mod record;
mod request;
mod session_host;

pub use crate::runtime::agent::{PromptPreview, UserShellInvocation};
pub use crate::runtime::trajectory::ModelAttempt;
pub use crate::semantic::observation::CommandFinished;
pub use crate::skill::{SkillDiagnosticSeverity, SkillScope};
pub use crate::transcript::ShellInput;
pub use crate::transcript::output::{ActionSummary, CommandOutcome, CommandResult, RecordedOutput};
pub use driver::{Interpreter, InterpreterError, StepBudget};
pub use event::{
    ActivityKind, CommandOutputInspection, ContextPreview, InterpreterActivity, InterpreterEvent,
    InterpreterInspection, InterpreterSessionSummary, RequestInspection, SkillInspection,
    SkillSummary, TurnInspection, TurnOutcome, TurnSummary,
};
pub use host::{DetachedHost, HostError, HostProcessStatus, InterpreterHost};
pub use record::compact_command_result;
pub use request::{InterpreterCommand, InterpreterOutcome, InterpreterRequest};
pub use session_host::SessionHost;
