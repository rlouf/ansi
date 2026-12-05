#![warn(missing_docs)]
//! The boundary between a user interface and the host that runs its sessions.
//!
//! A user interface depends on this module alone: every type it needs to
//! submit input, render events, or show history is defined or re-exported
//! here, and [`SessionHost`] is the one trait a host implements.

mod error;
mod event;
mod jsonl;
pub mod output;
mod request;
mod session_error;
mod session_host;

pub use error::InterpreterError;
pub use event::{
    ActiveModelStatus, ActivityKind, CommandOutputInspection, CostInspection, DiffInspection,
    InterpreterActivity, InterpreterEvent, InterpreterInspection, InterpreterSessionSummary,
    ModelProfileEntry, ModelSwitchedInspection, ModelsInspection, RequestInspection,
    SkillInspection, SkillSummary, SubagentActivity, TurnInspection, TurnOutcome, TurnSummary,
    TurnUsage,
};
pub use jsonl::{RUNTIME_EVENT_SCHEMA, runtime_event_value};
pub use output::{
    ActionSummary, CommandFinished, CommandOutcome, CommandResult, CommandTermination,
    RecordedOutput, compact_command_result,
};
pub use request::{InterpreterCommand, InterpreterOutcome, InterpreterRequest, ShowTarget};
pub use session_error::{SessionError, SessionErrorKind};
pub use session_host::{SessionHost, StepBudget};
