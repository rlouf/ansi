//! Parses natural-language, shell, and magic-command input.

use std::error::Error;
use std::fmt;

use crate::interpreter::{InterpreterCommand, InterpreterRequest, ShellInput, UserShellInvocation};

use super::command::{MagicCommandName, magic_command_help, spec_named};

/// Tells the enclosing loop what one parsed input asks for.
///
/// Help and quit are handled by the interface itself; only [`LineAction::Submit`]
/// reaches the interpreter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LineAction {
    /// Submits a request to the interpreter.
    Submit(InterpreterRequest),
    /// Shows a notice, then submits the request; used when a lone `/word`
    /// names no command, so a typo is visible before it costs a turn.
    NoticeAndSubmit {
        /// Stores the one-line notice shown before the submission.
        notice: String,
        /// Stores the request submitted after the notice.
        request: InterpreterRequest,
    },
    /// Displays the rendered help text without consulting the interpreter.
    ShowHelp(String),
    /// Leaves the interactive loop.
    Quit,
}

/// Represents input submitted from the agent prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplInput {
    /// Contains an ordinary natural-language instruction.
    Text(String),
    /// Contains a lone slash-prefixed word that names no command; it is sent
    /// to the model as text after a notice.
    UnknownCommand(String),
    /// Contains a human or captured shell request.
    Shell(ShellInput),
    /// Contains a typed REPL command for the host to handle.
    Magic(MagicCommand),
}

impl ReplInput {
    /// Reports whether the input consumes a numbered turn.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::ui::line::{MagicCommand, ReplInput};
    ///
    /// assert!(ReplInput::Text("help".into()).consumes_turn());
    /// assert!(!ReplInput::Magic(MagicCommand::Help(None)).consumes_turn());
    /// ```
    #[must_use]
    pub const fn consumes_turn(&self) -> bool {
        match self {
            Self::Text(_) | Self::UnknownCommand(_) | Self::Shell(_) => true,
            Self::Magic(_) => false,
        }
    }

    /// Lowers the input into the action the enclosing loop performs.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::interpreter::InterpreterRequest;
    /// use ansi::ui::line::{LineAction, MagicCommand, ReplInput};
    ///
    /// assert_eq!(ReplInput::Magic(MagicCommand::Quit).into_action(), LineAction::Quit);
    /// assert_eq!(
    ///     ReplInput::UnknownCommand("/nosuch".into()).into_action(),
    ///     LineAction::NoticeAndSubmit {
    ///         notice: "unknown command /nosuch sent as prompt; /help lists commands".into(),
    ///         request: InterpreterRequest::Text("/nosuch".into()),
    ///     }
    /// );
    /// ```
    #[must_use]
    pub fn into_action(self) -> LineAction {
        match self {
            Self::Text(text) => LineAction::Submit(InterpreterRequest::Text(text)),
            Self::UnknownCommand(text) => LineAction::NoticeAndSubmit {
                notice: format!(
                    "unknown command {} sent as prompt; /help lists commands",
                    text.trim()
                ),
                request: InterpreterRequest::Text(text),
            },
            Self::Shell(shell) => LineAction::Submit(InterpreterRequest::Shell(shell)),
            Self::Magic(command) => command.into_action(),
        }
    }
}

/// Represents a typed slash-prefixed REPL command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MagicCommand {
    /// Displays command help.
    Help(Option<MagicCommandName>),
    /// Submits a UI-independent command to the interpreter.
    Interpreter(InterpreterCommand),
    /// Requests that the REPL detach or quit.
    Quit,
}

impl MagicCommand {
    fn into_action(self) -> LineAction {
        match self {
            Self::Help(topic) => LineAction::ShowHelp(magic_command_help(topic)),
            Self::Interpreter(command) => LineAction::Submit(InterpreterRequest::Command(command)),
            Self::Quit => LineAction::Quit,
        }
    }
}

/// Describes why a line could not be parsed as REPL input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseReplInputError {
    message: String,
}

impl ParseReplInputError {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ParseReplInputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ParseReplInputError {}

/// Parses one edited line into input for the enclosing runtime.
///
/// Blank input returns [`None`]. Leading whitespace is preserved for ordinary
/// text, while shell and slash-command arguments are trimmed. A slash prefix
/// is host-controlled only when the first token names a registered command;
/// all other slash-prefixed input remains model text. A lone `/word` that
/// names no command is returned as [`ReplInput::UnknownCommand`] so the
/// interface can warn about the likely typo before sending it.
///
/// # Errors
///
/// Returns [`ParseReplInputError`] for an empty captured shell command or a
/// recognized slash command with missing, extra, or invalid arguments.
///
/// # Examples
///
/// ```
/// use ansi::interpreter::{InterpreterCommand, UserShellInvocation};
/// use ansi::ui::line::{MagicCommand, ReplInput, ShellInput, parse_input};
///
/// assert_eq!(
///     parse_input("!cargo test")?,
///     Some(ReplInput::Shell(ShellInput::Inherited(
///         UserShellInvocation::Command("cargo test".into()),
///     )))
/// );
/// assert_eq!(
///     parse_input("/fork 12")?,
///     Some(ReplInput::Magic(MagicCommand::Interpreter(
///         InterpreterCommand::Fork(12)
///     )))
/// );
/// # Ok::<(), ansi::ui::line::ParseReplInputError>(())
/// ```
pub fn parse_input(input: &str) -> Result<Option<ReplInput>, ParseReplInputError> {
    if input.trim().is_empty() {
        return Ok(None);
    }

    let command = input.trim_start();
    if let Some(command) = command.strip_prefix("!!") {
        let command = command.trim();
        if command.is_empty() {
            return Err(ParseReplInputError::new(
                "captured shell command after `!!` cannot be empty",
            ));
        }
        return Ok(Some(ReplInput::Shell(ShellInput::Captured(
            command.to_owned(),
        ))));
    }
    if let Some(command) = command.strip_prefix('!') {
        let command = command.trim();
        let invocation = if command.is_empty() {
            UserShellInvocation::Interactive
        } else {
            UserShellInvocation::Command(command.to_owned())
        };
        return Ok(Some(ReplInput::Shell(ShellInput::Inherited(invocation))));
    }
    if let Some(command) = command.strip_prefix('/') {
        if let Some(command) = parse_magic(command)? {
            return Ok(Some(ReplInput::Magic(command)));
        }
        if is_lone_word(command) {
            return Ok(Some(ReplInput::UnknownCommand(input.to_owned())));
        }
    }

    Ok(Some(ReplInput::Text(input.to_owned())))
}

fn is_lone_word(command: &str) -> bool {
    let command = command.trim_end();
    !command.is_empty() && !command.contains(char::is_whitespace)
}

fn parse_magic(command: &str) -> Result<Option<MagicCommand>, ParseReplInputError> {
    let mut parts = command.split_whitespace();
    let Some(name) = parts.next() else {
        return Ok(None);
    };
    let Some(spec) = spec_named(name) else {
        return Ok(None);
    };
    let mut arguments = Vec::new();
    for part in parts {
        arguments.push(part);
    }
    Ok(Some(spec.parse(&arguments)?))
}
