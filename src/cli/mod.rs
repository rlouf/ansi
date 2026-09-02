//! Composes the `ansi` binary from the interpreter, the line interface, and the store.
//!
//! Each subcommand owns its argument struct and runner. This module keeps only
//! the shared error type and the path and output helpers every runner needs.

mod args;
mod entry;
mod model;
mod output;
mod repl;
mod sessions;
mod skills;
mod store;

pub use self::entry::{run_coding_cli, run_coding_cli_with};

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use crate::provider::codex::CodexAuthError;
use crate::provider::model::ModelConfigError;
use crate::runtime::agent::CodingAgentError;
use crate::runtime::harness::HarnessError;

#[derive(Clone, Copy)]
enum DirectoryCreation {
    Create,
    Preserve,
}

fn session_store_path(
    path: Option<PathBuf>,
    creation: DirectoryCreation,
) -> Result<PathBuf, CliError> {
    if let Some(path) = path {
        return Ok(path);
    }
    let Some(home) = env::var_os("HOME") else {
        return Err(usage_error(
            "HOME is not set; pass --session-store PATH or --ephemeral",
        ));
    };
    let directory = PathBuf::from(home).join(".ansi");
    match creation {
        DirectoryCreation::Create => {
            fs::create_dir_all(&directory).map_err(|error| CliError::Io {
                message: format!(
                    "could not create default session directory {}: {error}",
                    directory.display()
                ),
            })?;
            #[cfg(unix)]
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(
                |error| CliError::Io {
                    message: format!(
                        "could not protect default session directory {}: {error}",
                        directory.display()
                    ),
                },
            )?;
        }
        DirectoryCreation::Preserve => {}
    }
    Ok(directory.join("sessions.sqlite"))
}

#[derive(Debug)]
enum CliError {
    CodexAuth(CodexAuthError),
    Configuration(ModelConfigError),
    CodingAgent(CodingAgentError),
    Harness(HarnessError),
    MissingBearerToken { name: String, message: String },
    Io { message: String },
    Session { message: String },
    Usage { message: String },
}

impl CliError {
    const fn exit_code(&self) -> u8 {
        match self {
            Self::Usage { message: _message } => 2,
            Self::CodexAuth(_error) => 1,
            Self::Configuration(_error) => 1,
            Self::CodingAgent(_error) => 1,
            Self::Harness(_error) => 1,
            Self::MissingBearerToken {
                name: _name,
                message: _message,
            } => 1,
            Self::Io { message: _message } => 1,
            Self::Session { message: _message } => 1,
        }
    }
}

impl From<CodexAuthError> for CliError {
    fn from(error: CodexAuthError) -> Self {
        Self::CodexAuth(error)
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CodexAuth(error) => write!(formatter, "Codex authentication failed: {error}"),
            Self::Configuration(error) => write!(formatter, "model configuration failed: {error}"),
            Self::CodingAgent(error) => error.fmt(formatter),
            Self::Harness(error) => error.fmt(formatter),
            Self::MissingBearerToken { name, message } => {
                write!(
                    formatter,
                    "could not read bearer token from {name}: {message}"
                )
            }
            Self::Io { message } => write!(formatter, "terminal I/O failed: {message}"),
            Self::Session { message } => formatter.write_str(message),
            Self::Usage { message } => formatter.write_str(message),
        }
    }
}

impl Error for CliError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CodexAuth(error) => Some(error),
            Self::Configuration(error) => Some(error),
            Self::CodingAgent(error) => Some(error),
            Self::Harness(error) => Some(error),
            Self::MissingBearerToken {
                name: _,
                message: _,
            }
            | Self::Io { message: _ }
            | Self::Session { message: _ }
            | Self::Usage { message: _ } => None,
        }
    }
}

impl From<ModelConfigError> for CliError {
    fn from(error: ModelConfigError) -> Self {
        Self::Configuration(error)
    }
}

impl From<CodingAgentError> for CliError {
    fn from(error: CodingAgentError) -> Self {
        Self::CodingAgent(error)
    }
}

impl From<HarnessError> for CliError {
    fn from(error: HarnessError) -> Self {
        Self::Harness(error)
    }
}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        Self::Io {
            message: error.to_string(),
        }
    }
}

fn usage_error(message: impl Into<String>) -> CliError {
    CliError::Usage {
        message: message.into(),
    }
}

fn session_backend_error(error: impl fmt::Display) -> CliError {
    CliError::Session {
        message: error.to_string(),
    }
}

fn encode_cli_json(value: &impl serde::Serialize) -> Result<String, CliError> {
    serde_json::to_string(value).map_err(|error| CliError::Io {
        message: format!("could not encode JSON output: {error}"),
    })
}

fn scoped_path(
    root: Option<PathBuf>,
    command: Option<PathBuf>,
    option: &str,
) -> Result<Option<PathBuf>, CliError> {
    match (root, command) {
        (Some(root), Some(command)) if root == command => Ok(Some(root)),
        (Some(root), Some(command)) => Err(usage_error(format!(
            "{option} may be specified only once (received {} and {})",
            root.display(),
            command.display()
        ))),
        (Some(root), None) => Ok(Some(root)),
        (None, Some(command)) => Ok(Some(command)),
        (None, None) => Ok(None),
    }
}

fn canonical_workspace(path: Option<&Path>) -> Result<PathBuf, CliError> {
    let path = path.unwrap_or_else(|| Path::new("."));
    fs::canonicalize(path).map_err(|error| CliError::Io {
        message: format!("could not resolve workspace {}: {error}", path.display()),
    })
}

fn is_human_stdout() -> bool {
    io::stdout().is_terminal()
}

fn is_human_stderr() -> bool {
    io::stderr().is_terminal()
}
