//! Defines the requests a user interface submits to the interpreter.

/// Represents one UI-independent request submitted to an interpreter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterRequest {
    /// Submits an ordinary natural-language instruction.
    Text(String),
    /// Executes a session or inspection command.
    Command(InterpreterCommand),
}

/// Represents a UI-independent session or inspection command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterCommand {
    /// Starts a new session that shares history up to and including one turn.
    Fork(u64),
    /// Lists the skills the agent sees and the diagnostics of the ones it cannot.
    Skills,
}

impl InterpreterRequest {
    /// Reports whether the request consumes a numbered turn.
    #[must_use]
    pub const fn consumes_turn(&self) -> bool {
        match self {
            Self::Text(_text) => true,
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
