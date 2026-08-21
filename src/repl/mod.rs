//! Provides the interactive terminal and backend boundary for an agent runtime.
//!
//! The module parses user input, reads edited lines with [`reedline`], and
//! renders narrow runtime events. [`AnsiAgentBackend`] connects those events to
//! a coding agent without coupling terminal mechanics to model execution.

mod activity;
mod backend;
mod command;
mod input;
pub(crate) mod log;
mod output;
mod presentation;
pub(crate) mod render;
mod terminal;

pub use crate::runtime::agent::UserShellInvocation;
pub use command::{MagicCommandName, magic_command_completions, magic_command_help};
pub use input::{MagicCommand, ParseReplInputError, ReplInput, UserShellCommand, parse_input};
pub use output::{
    ActivityKind, CommandOutcome, CommandResult, OutputStyle, ReplActivity, ReplOutput,
    ReplRenderer,
};
pub(crate) use output::{DEFAULT_COMMAND_COLUMNS, command_preview};
pub(crate) use presentation::{HumanTurnPresenter, PresentationMode, TurnCompletion};
pub use terminal::TerminalRepl;

/// Holds the host-controlled session label and next turn number.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplSession {
    header: String,
    session_name: String,
    next_turn: u64,
}

impl ReplSession {
    /// Creates prompt state supplied by the enclosing runtime.
    ///
    /// The displayed header is `<header> · <session_name>`.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::repl::ReplSession;
    ///
    /// let session = ReplSession::new("~/src/harness · codex", "main", 12);
    /// assert_eq!(session.display_header(), "~/src/harness · codex · main");
    /// assert_eq!(session.next_turn(), 12);
    /// ```
    pub fn new(header: impl Into<String>, session_name: impl Into<String>, next_turn: u64) -> Self {
        Self {
            header: header.into(),
            session_name: session_name.into(),
            next_turn,
        }
    }

    /// Returns the complete session header shown above the prompt.
    #[must_use]
    pub fn display_header(&self) -> String {
        if self.session_name.is_empty() {
            return self.header.clone();
        }
        format!("{} · {}", self.header, self.session_name)
    }

    /// Returns the turn number assigned to the next text or shell submission.
    #[must_use]
    pub const fn next_turn(&self) -> u64 {
        self.next_turn
    }

    /// Updates the next turn number after the runtime accepts a submission.
    pub const fn set_next_turn(&mut self, next_turn: u64) {
        self.next_turn = next_turn;
    }

    /// Updates the current session name after a host-side switch or fork.
    pub fn set_session_name(&mut self, session_name: impl Into<String>) {
        self.session_name = session_name.into();
    }
}

/// Couples parsed input with its optional numbered turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplSubmission {
    input: ReplInput,
    turn: Option<u64>,
}

impl ReplSubmission {
    fn new(input: ReplInput, next_turn: u64) -> Self {
        let turn = if input.consumes_turn() {
            Some(next_turn)
        } else {
            None
        };
        Self { input, turn }
    }

    /// Returns the parsed input.
    #[must_use]
    pub const fn input(&self) -> &ReplInput {
        &self.input
    }

    /// Consumes the submission and returns its parsed input.
    #[must_use]
    pub fn into_input(self) -> ReplInput {
        self.input
    }

    /// Returns the assigned turn, or [`None`] for a magic command.
    #[must_use]
    pub const fn turn(&self) -> Option<u64> {
        self.turn
    }
}

/// Represents an event emitted from the terminal frontend to its host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplEvent {
    /// Carries a parsed input submission.
    Submitted(ReplSubmission),
    /// Reports that Ctrl-C cleared the line currently being edited.
    InputCancelled,
    /// Requests cancellation of active runtime output.
    CancelRequested,
    /// Requests that the host quit or detach without terminating it directly.
    QuitRequested,
    /// Reports malformed input without terminating the REPL.
    ParseError(ParseReplInputError),
}

/// Identifies where a terminal interrupt occurred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterruptContext {
    /// Indicates that reedline is editing the current input buffer.
    Editing,
    /// Indicates that the host is producing runtime output.
    RuntimeOutput,
}

/// Maps Ctrl-C to the event the host should observe in the current context.
///
/// A host with an operating-system signal handler can call this function while
/// runtime output is active and forward the resulting cancellation request
/// through the same event interface used by [`TerminalRepl`].
///
/// # Examples
///
/// ```
/// use ansi::repl::{InterruptContext, ReplEvent, interrupt_event};
///
/// assert_eq!(
///     interrupt_event(InterruptContext::RuntimeOutput),
///     ReplEvent::CancelRequested
/// );
/// ```
#[must_use]
pub const fn interrupt_event(context: InterruptContext) -> ReplEvent {
    match context {
        InterruptContext::Editing => ReplEvent::InputCancelled,
        InterruptContext::RuntimeOutput => ReplEvent::CancelRequested,
    }
}

/// Converts a parsed input into a host event using the current turn number.
///
/// # Examples
///
/// ```
/// use ansi::repl::{ReplEvent, parse_event};
///
/// let Some(ReplEvent::Submitted(submission)) = parse_event("hello", 12)? else {
///     panic!("expected a submission");
/// };
/// assert_eq!(submission.turn(), Some(12));
/// # Ok::<(), ansi::repl::ParseReplInputError>(())
/// ```
pub fn parse_event(input: &str, next_turn: u64) -> Result<Option<ReplEvent>, ParseReplInputError> {
    let Some(input) = parse_input(input)? else {
        return Ok(None);
    };
    Ok(Some(ReplEvent::Submitted(ReplSubmission::new(
        input, next_turn,
    ))))
}
pub use backend::{
    AnsiAgentBackend, BackendAction, ModelStepBudget, ReplBackend, ReplBackendError,
};
