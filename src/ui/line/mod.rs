//! Provides the line-oriented terminal interface for the interpreter.
//!
//! The module parses user input, reads edited lines with [`reedline`], and
//! renders structured interpreter events. It depends on [`crate::interpreter`]
//! alone, so another interface can be built against the same surface.

mod command;
mod host;
mod input;
mod inspection;
mod renderer;
mod summary;
mod terminal;

pub use crate::interpreter::{
    ActivityKind, CommandOutcome, CommandResult, InterpreterActivity, InterpreterEvent, ShellInput,
    TurnOutcome, UserShellInvocation,
};
pub use command::{MagicCommandName, magic_command_completions, magic_command_help};
pub use host::TerminalHost;
pub use input::{LineAction, MagicCommand, ParseReplInputError, ReplInput, parse_input};
pub use inspection::render_inspection;
pub use renderer::{OutputStyle, ReplRenderer};
pub use summary::{DetailHint, HumanTurnPresenter, PresentationMode};
pub use terminal::TerminalRepl;

/// Holds the host-controlled header, context branch, and next turn number.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplSession {
    header: String,
    context: Option<String>,
    next_turn: u64,
}

impl ReplSession {
    /// Creates prompt state supplied by the enclosing runtime.
    ///
    /// The header shows the workspace and model alone until the interface
    /// selects a context branch with [`ReplSession::set_context`]; a branch
    /// label in the position of a Git branch would mislead outside Git, so
    /// it appears only once more than one branch exists.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::ui::line::ReplSession;
    ///
    /// let mut session = ReplSession::new("~/src/harness · codex", 12);
    /// assert_eq!(session.display_header(), "~/src/harness · codex");
    /// assert_eq!(session.next_turn(), 12);
    /// session.set_context("fork-1");
    /// assert_eq!(session.display_header(), "~/src/harness · codex · context fork-1");
    /// ```
    pub fn new(header: impl Into<String>, next_turn: u64) -> Self {
        Self {
            header: header.into(),
            context: None,
            next_turn,
        }
    }

    /// Returns the complete session header shown above the prompt.
    #[must_use]
    pub fn display_header(&self) -> String {
        let Some(context) = &self.context else {
            return self.header.clone();
        };
        format!("{} · context {context}", self.header)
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

    /// Labels the header with the context branch after a fork or switch.
    pub fn set_context(&mut self, context: impl Into<String>) {
        self.context = Some(context.into());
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
/// use ansi::ui::line::{InterruptContext, ReplEvent, interrupt_event};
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
/// use ansi::ui::line::{ReplEvent, parse_event};
///
/// let Some(ReplEvent::Submitted(submission)) = parse_event("hello", 12)? else {
///     panic!("expected a submission");
/// };
/// assert_eq!(submission.turn(), Some(12));
/// # Ok::<(), ansi::ui::line::ParseReplInputError>(())
/// ```
pub fn parse_event(input: &str, next_turn: u64) -> Result<Option<ReplEvent>, ParseReplInputError> {
    let Some(input) = parse_input(input)? else {
        return Ok(None);
    };
    Ok(Some(ReplEvent::Submitted(ReplSubmission::new(
        input, next_turn,
    ))))
}
