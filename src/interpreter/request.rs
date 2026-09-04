//! Defines the requests a user interface submits to the interpreter.

use crate::transcript::ShellInput;

/// Represents one UI-independent request submitted to an interpreter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterRequest {
    /// Submits an ordinary natural-language instruction.
    Text(String),
    /// Submits a human or captured shell request.
    Shell(ShellInput),
    /// Executes a session or inspection command.
    Command(InterpreterCommand),
}

/// Represents a UI-independent session or inspection command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterCommand {
    /// Selects the active session history.
    History,
    /// Selects one numbered turn and its recorded output.
    Show(u64),
    /// Selects complete captured command output for one turn.
    Output(u64),
    /// Forks the active session from one numbered turn.
    Fork(u64),
    /// Lists known sessions.
    Sessions,
    /// Names the current session, or clears its name.
    Name(Option<String>),
    /// Switches to a session selected by name or identifier.
    Switch(String),
    /// Selects the next provider request context.
    Context,
    /// Selects discovered, active, shadowed, and invalid skills.
    Skills,
    /// Selects the latest request or the latest attempt for one turn.
    Request(Option<u64>),
    /// Compares the latest requests for two turns.
    RequestDiff {
        /// Selects the earlier turn.
        before: u64,
        /// Selects the later turn.
        after: u64,
    },
    /// Requests the current workspace diff.
    Diff,
}

impl InterpreterRequest {
    /// Reports whether the request consumes a numbered turn.
    #[must_use]
    pub const fn consumes_turn(&self) -> bool {
        match self {
            Self::Text(_text) => true,
            Self::Shell(_shell) => true,
            Self::Command(_command) => false,
        }
    }
}

/// Reports the state transition produced by a successful interpreter request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterOutcome {
    /// Keeps the current session active.
    Continue,
    /// Reports that the request selected another named session.
    SessionChanged(String),
}
