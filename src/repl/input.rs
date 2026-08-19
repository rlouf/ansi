//! Parses natural-language, shell, and magic-command input.

use std::error::Error;
use std::fmt;

/// Represents input submitted from the agent prompt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplInput {
    /// Contains an ordinary natural-language instruction.
    Text(String),
    /// Contains a shell command for the host to execute.
    Shell(String),
    /// Contains a typed REPL command for the host to handle.
    Magic(MagicCommand),
}

impl ReplInput {
    /// Reports whether the input consumes a numbered turn.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi::repl::{MagicCommand, ReplInput};
    ///
    /// assert!(ReplInput::Text("help".into()).consumes_turn());
    /// assert!(!ReplInput::Magic(MagicCommand::Help).consumes_turn());
    /// ```
    #[must_use]
    pub const fn consumes_turn(&self) -> bool {
        match self {
            Self::Text(_) | Self::Shell(_) => true,
            Self::Magic(_) => false,
        }
    }
}

/// Represents a typed percent-prefixed REPL command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MagicCommand {
    /// Displays command help.
    Help,
    /// Displays input history.
    History,
    /// Displays a numbered turn.
    Show(u64),
    /// Requests a session fork from a numbered turn.
    Fork(u64),
    /// Lists known sessions.
    Sessions,
    /// Switches to a named session.
    Switch(String),
    /// Displays the current model context.
    Context,
    /// Displays the current workspace diff.
    Diff,
    /// Requests that the REPL detach or quit.
    Quit,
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
/// text, while shell and magic command arguments are trimmed.
///
/// # Errors
///
/// Returns [`ParseReplInputError`] for empty shell commands, unknown magic
/// commands, missing arguments, extra arguments, and invalid turn numbers.
///
/// # Examples
///
/// ```
/// use ansi::repl::{MagicCommand, ReplInput, parse_input};
///
/// assert_eq!(
///     parse_input("!cargo test")?,
///     Some(ReplInput::Shell("cargo test".into()))
/// );
/// assert_eq!(
///     parse_input("%fork 12")?,
///     Some(ReplInput::Magic(MagicCommand::Fork(12)))
/// );
/// # Ok::<(), ansi::repl::ParseReplInputError>(())
/// ```
pub fn parse_input(input: &str) -> Result<Option<ReplInput>, ParseReplInputError> {
    if input.trim().is_empty() {
        return Ok(None);
    }

    let command = input.trim_start();
    if let Some(command) = command.strip_prefix('!') {
        let command = command.trim();
        if command.is_empty() {
            return Err(ParseReplInputError::new(
                "shell command after `!` cannot be empty",
            ));
        }
        return Ok(Some(ReplInput::Shell(command.to_owned())));
    }
    if let Some(command) = command.strip_prefix('%') {
        let command = parse_magic(command)?;
        return Ok(Some(ReplInput::Magic(command)));
    }

    Ok(Some(ReplInput::Text(input.to_owned())))
}

fn parse_magic(command: &str) -> Result<MagicCommand, ParseReplInputError> {
    let mut parts = command.split_whitespace();
    let Some(name) = parts.next() else {
        return Err(ParseReplInputError::new("magic command cannot be empty"));
    };
    let mut arguments = Vec::new();
    for part in parts {
        arguments.push(part);
    }

    match name {
        "help" => no_arguments(name, &arguments, MagicCommand::Help),
        "history" => no_arguments(name, &arguments, MagicCommand::History),
        "show" => turn_argument(name, &arguments, MagicCommand::Show),
        "fork" => turn_argument(name, &arguments, MagicCommand::Fork),
        "sessions" => no_arguments(name, &arguments, MagicCommand::Sessions),
        "switch" => session_argument(name, &arguments),
        "context" => no_arguments(name, &arguments, MagicCommand::Context),
        "diff" => no_arguments(name, &arguments, MagicCommand::Diff),
        "quit" => no_arguments(name, &arguments, MagicCommand::Quit),
        unknown => Err(ParseReplInputError::new(format!(
            "unknown magic command `%{unknown}`"
        ))),
    }
}

fn no_arguments(
    name: &str,
    arguments: &[&str],
    command: MagicCommand,
) -> Result<MagicCommand, ParseReplInputError> {
    if arguments.is_empty() {
        return Ok(command);
    }
    Err(ParseReplInputError::new(format!(
        "`%{name}` does not accept arguments"
    )))
}

fn turn_argument(
    name: &str,
    arguments: &[&str],
    command: fn(u64) -> MagicCommand,
) -> Result<MagicCommand, ParseReplInputError> {
    let [turn] = arguments else {
        return Err(ParseReplInputError::new(format!(
            "`%{name}` requires one turn number"
        )));
    };
    let Ok(turn) = turn.parse::<u64>() else {
        return Err(ParseReplInputError::new(format!(
            "invalid turn number `{turn}` for `%{name}`"
        )));
    };
    Ok(command(turn))
}

fn session_argument(name: &str, arguments: &[&str]) -> Result<MagicCommand, ParseReplInputError> {
    let [session] = arguments else {
        return Err(ParseReplInputError::new(format!(
            "`%{name}` requires one session name"
        )));
    };
    Ok(MagicCommand::Switch((*session).to_owned()))
}
