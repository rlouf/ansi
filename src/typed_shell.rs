//! Encodes and decodes the deliberately small typed-shell action language.

use std::error::Error;
use std::fmt;

use serde::{Deserialize, Serialize};

/// One semantic action supported by the typed-shell presentation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TypedShellAction {
    /// Reads one workspace file through canonical `cat PATH` syntax.
    Read {
        /// Stores the workspace-relative or absolute file path.
        path: String,
    },
    /// Searches workspace contents through canonical `rg QUERY` syntax.
    Search {
        /// Stores the nonempty search query.
        query: String,
    },
}

/// Reports why typed-shell text could not become one supported action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypedShellError {
    /// Shell-word syntax could not be parsed.
    MalformedSyntax,
    /// Parsed shell words were not written in the one canonical spelling.
    NonCanonicalSyntax,
    /// The command is outside the small typed language.
    UnsupportedCommand {
        /// Stores the unsupported command name.
        command: String,
    },
    /// A supported command received the wrong number of arguments.
    WrongArity {
        /// Stores the supported command name.
        command: &'static str,
    },
    /// A command contained an empty semantic value.
    EmptyArgument {
        /// Stores the supported command name.
        command: &'static str,
    },
    /// The selected model profile does not provide the decoded action.
    UnavailableAction {
        /// Stores the unavailable semantic action name.
        action: &'static str,
    },
}

impl fmt::Display for TypedShellError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedSyntax => formatter.write_str("malformed typed shell syntax"),
            Self::NonCanonicalSyntax => formatter.write_str("typed shell syntax is not canonical"),
            Self::UnsupportedCommand { command } => {
                write!(formatter, "unsupported typed shell command: {command}")
            }
            Self::WrongArity { command } => {
                write!(
                    formatter,
                    "{command} received the wrong number of arguments"
                )
            }
            Self::EmptyArgument { command } => {
                write!(formatter, "{command} received an empty argument")
            }
            Self::UnavailableAction { action } => {
                write!(formatter, "typed shell action is unavailable: {action}")
            }
        }
    }
}

impl Error for TypedShellError {}

/// Strict codec for canonical `cat PATH` and `rg QUERY` actions.
///
/// The codec parses shell words but never invokes a shell.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypedShellCodec;

impl TypedShellCodec {
    /// Returns whether text begins with a supported typed-shell command.
    #[must_use]
    pub fn recognizes(command: &str) -> bool {
        ["cat", "rg"].iter().any(|name| {
            command == *name
                || command
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.chars().next().is_some_and(char::is_whitespace))
        })
    }

    /// Encodes a supported semantic action using canonical shell words.
    #[must_use]
    pub fn encode(action: &TypedShellAction) -> String {
        match action {
            TypedShellAction::Read { path } => shell_words::join(["cat", path]),
            TypedShellAction::Search { query } => shell_words::join(["rg", query]),
        }
    }

    /// Decodes exactly one canonical typed-shell action.
    ///
    /// # Errors
    ///
    /// Returns a typed syntax, command, arity, or empty-argument error.
    pub fn decode(command: &str) -> Result<TypedShellAction, TypedShellError> {
        let words =
            shell_words::split(command).map_err(|_error| TypedShellError::MalformedSyntax)?;
        if shell_words::join(&words) != command {
            return Err(TypedShellError::NonCanonicalSyntax);
        }
        let Some((name, arguments)) = words.split_first() else {
            return Err(TypedShellError::MalformedSyntax);
        };
        match name.as_str() {
            "cat" => {
                let [path] = arguments else {
                    return Err(TypedShellError::WrongArity { command: "cat" });
                };
                if path.is_empty() {
                    return Err(TypedShellError::EmptyArgument { command: "cat" });
                }
                Ok(TypedShellAction::Read { path: path.clone() })
            }
            "rg" => {
                let [query] = arguments else {
                    return Err(TypedShellError::WrongArity { command: "rg" });
                };
                if query.is_empty() {
                    return Err(TypedShellError::EmptyArgument { command: "rg" });
                }
                Ok(TypedShellAction::Search {
                    query: query.clone(),
                })
            }
            command => Err(TypedShellError::UnsupportedCommand {
                command: command.to_owned(),
            }),
        }
    }
}
