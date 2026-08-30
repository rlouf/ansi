//! Parses natural-language, shell, and magic-command input.

use std::error::Error;
use std::fmt;

use crate::interpreter::{InterpreterCommand, InterpreterRequest, ShellInput};
use crate::runtime::agent::UserShellInvocation;

use super::command::{MagicCommandName, magic_command_help, magic_command_name};

pub(crate) enum LineAction {
    Submit(InterpreterRequest),
    ShowHelp(String),
    Quit,
}

/// Represents input submitted from the agent prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplInput {
    /// Contains an ordinary natural-language instruction.
    Text(String),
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
            Self::Text(_) | Self::Shell(_) => true,
            Self::Magic(_) => false,
        }
    }

    pub(crate) fn into_action(self) -> LineAction {
        match self {
            Self::Text(text) => LineAction::Submit(InterpreterRequest::Text(text)),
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
            Self::Interpreter(command) => submit_command(command),
            Self::Quit => LineAction::Quit,
        }
    }
}

fn submit_command(command: InterpreterCommand) -> LineAction {
    LineAction::Submit(InterpreterRequest::Command(command))
}

/// Describes why a line could not be parsed as REPL input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseReplInputError {
    message: String,
}

impl ParseReplInputError {
    fn new(message: impl Into<String>) -> Self {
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
/// all other slash-prefixed input remains model text.
///
/// # Errors
///
/// Returns [`ParseReplInputError`] for an empty captured shell command or a
/// recognized slash command with missing, extra, or invalid arguments.
///
/// # Examples
///
/// ```
/// use ansi::interpreter::InterpreterCommand;
/// use ansi::ui::line::{MagicCommand, ReplInput, UserShellCommand, parse_input};
/// use ansi::runtime::agent::UserShellInvocation;
///
/// assert_eq!(
///     parse_input("!cargo test")?,
///     Some(ReplInput::Shell(UserShellCommand::Inherited(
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
    if let Some(command) = command.strip_prefix('/')
        && let Some(command) = parse_magic(command)?
    {
        return Ok(Some(ReplInput::Magic(command)));
    }

    Ok(Some(ReplInput::Text(input.to_owned())))
}

fn parse_magic(command: &str) -> Result<Option<MagicCommand>, ParseReplInputError> {
    let mut parts = command.split_whitespace();
    let Some(name) = parts.next() else {
        return Ok(None);
    };
    let Some(command) = magic_command_name(name) else {
        return Ok(None);
    };
    let mut arguments = Vec::new();
    for part in parts {
        arguments.push(part);
    }

    let command = match command {
        MagicCommandName::Help => help_argument(&arguments),
        MagicCommandName::History => no_arguments(name, &arguments, InterpreterCommand::History),
        MagicCommandName::Show => turn_argument(name, &arguments, InterpreterCommand::Show),
        MagicCommandName::Output => turn_argument(name, &arguments, InterpreterCommand::Output),
        MagicCommandName::Context => no_arguments(name, &arguments, InterpreterCommand::Context),
        MagicCommandName::Skills => no_arguments(name, &arguments, InterpreterCommand::Skills),
        MagicCommandName::Request => request_arguments(&arguments),
        MagicCommandName::Diff => no_arguments(name, &arguments, InterpreterCommand::Diff),
        MagicCommandName::Fork => turn_argument(name, &arguments, InterpreterCommand::Fork),
        MagicCommandName::Sessions => no_arguments(name, &arguments, InterpreterCommand::Sessions),
        MagicCommandName::Switch => session_argument(name, &arguments),
        MagicCommandName::Quit => quit_arguments(name, &arguments),
    }?;
    Ok(Some(command))
}

fn help_argument(arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Help(None));
    }
    let [topic] = arguments else {
        return Err(ParseReplInputError::new(
            "`/help` accepts at most one command name",
        ));
    };
    let topic = topic.trim_start_matches('/');
    let Some(topic) = magic_command_name(topic) else {
        return Err(ParseReplInputError::new(format!(
            "unknown help topic `{topic}`; use `/help` to list commands"
        )));
    };
    Ok(MagicCommand::Help(Some(topic)))
}

fn request_arguments(arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Interpreter(InterpreterCommand::Request(None)));
    }
    if let [turn] = arguments {
        let Ok(turn) = turn.parse::<u64>() else {
            return Err(ParseReplInputError::new(format!(
                "invalid turn number `{turn}` for `/request`"
            )));
        };
        return Ok(MagicCommand::Interpreter(InterpreterCommand::Request(
            Some(turn),
        )));
    }
    if let ["diff", before, after] = arguments {
        let Ok(before) = before.parse::<u64>() else {
            return Err(ParseReplInputError::new(format!(
                "invalid turn number `{before}` for `/request diff`"
            )));
        };
        let Ok(after) = after.parse::<u64>() else {
            return Err(ParseReplInputError::new(format!(
                "invalid turn number `{after}` for `/request diff`"
            )));
        };
        return Ok(MagicCommand::Interpreter(InterpreterCommand::RequestDiff {
            before,
            after,
        }));
    }
    Err(ParseReplInputError::new(
        "`/request` accepts no arguments, one turn, or `diff BEFORE AFTER`",
    ))
}

fn no_arguments(
    name: &str,
    arguments: &[&str],
    command: InterpreterCommand,
) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Interpreter(command));
    }
    Err(ParseReplInputError::new(format!(
        "`/{name}` does not accept arguments"
    )))
}

fn quit_arguments(name: &str, arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(MagicCommand::Quit);
    }
    Err(ParseReplInputError::new(format!(
        "`/{name}` does not accept arguments"
    )))
}

fn turn_argument(
    name: &str,
    arguments: &[&str],
    command: fn(u64) -> InterpreterCommand,
) -> Result<MagicCommand, ParseReplInputError> {
    let [turn] = arguments else {
        return Err(ParseReplInputError::new(format!(
            "`/{name}` requires one turn number"
        )));
    };
    let Ok(turn) = turn.parse::<u64>() else {
        return Err(ParseReplInputError::new(format!(
            "invalid turn number `{turn}` for `/{name}`"
        )));
    };
    Ok(MagicCommand::Interpreter(command(turn)))
}

fn session_argument(name: &str, arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    let [session] = arguments else {
        return Err(ParseReplInputError::new(format!(
            "`/{name}` requires one session name or ID"
        )));
    };
    Ok(MagicCommand::Interpreter(InterpreterCommand::Switch(
        (*session).to_owned(),
    )))
}
