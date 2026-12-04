//! Defines the requests a user interface submits to the interpreter.

/// Represents one UI-independent request submitted to an interpreter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterRequest {
    /// Submits an ordinary natural-language instruction.
    Text(String),
    /// Executes a session or inspection command.
    Command(InterpreterCommand),
}

/// Selects what `/show` inspects inside an interactive session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShowTarget {
    /// Replays a submitted turn (or the most recent turn when omitted).
    Turn(Option<u64>),
    /// Shows captured shell-command output for a turn (or the most recent turn).
    Output(Option<u64>),
    /// Shows the last dispatched model request for a turn (or the most recent turn).
    Request(Option<u64>),
}

/// Represents a UI-independent session or inspection command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InterpreterCommand {
    /// Starts a new session that shares history up to and including one turn.
    Fork(u64),
    /// Lists the skills the agent sees and the diagnostics of the ones it cannot.
    Skills,
    /// Displays the active model and configured profiles, or switches to a named profile.
    Model(Option<String>),
    /// Displays `git status` and a bounded `git diff` of the current workspace.
    Diff,
    /// Asks the agent to compact older conversation turns, with optional focus guidance.
    Compact(Option<String>),
    /// Reports cumulative token usage and model calls recorded for the current session.
    Cost,
    /// Inspects a recorded turn, its captured command output, or its dispatched model request.
    Show(ShowTarget),
}

impl InterpreterRequest {
    /// Reports whether the request consumes a numbered turn.
    #[must_use]
    pub const fn consumes_turn(&self) -> bool {
        match self {
            Self::Text(_text) => true,
            Self::Command(InterpreterCommand::Compact(_)) => true,
            Self::Command(_) => false,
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
