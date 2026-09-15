//! The boundary between a user interface and the host that runs its sessions.
//!
//! A user interface depends on this module alone: every type it needs to
//! submit input, render events, or show history is defined or re-exported
//! here, and [`SessionHost`] is the one trait a host implements.

mod error;
mod event;
mod jsonl;
mod request;
mod session_host;

pub use crate::transcript::output::{
    ActionSummary, CommandFinished, CommandOutcome, CommandResult, CommandTermination,
    RecordedOutput, compact_command_result,
};
pub use error::InterpreterError;
pub use event::{
    ActivityKind, CommandOutputInspection, ContextPreview, InterpreterActivity, InterpreterEvent,
    InterpreterInspection, InterpreterSessionSummary, RequestInspection, SkillInspection,
    SkillSummary, SubagentActivity, TurnInspection, TurnOutcome, TurnSummary,
};
pub(crate) use jsonl::{RUNTIME_EVENT_SCHEMA, runtime_event_value};
pub use request::{InterpreterCommand, InterpreterOutcome, InterpreterRequest};
pub use session_host::{SessionHost, StepBudget};
