//! Composes the `ansi` binary from the interpreter, the line interface, and the host.
//!
//! Each command owns its argument struct and runner. This module keeps only
//! the shared error type and the helpers every runner needs.

mod acp;
mod args;
mod delegation;
mod entry;
mod init;
mod inspect;
mod new;
mod ninep;
mod observer;
mod ops;
mod output;
mod plugins;
mod repl;
mod run;
mod serve;
mod session;
mod session_control;
mod shell;
mod shim;
mod terminal;
mod vm;

pub use self::entry::run_coding_cli;

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;

/// Reports a failed command-line invocation.
#[derive(Debug)]
pub enum CliError {
    /// Reports a downstream reader that closed its stream.
    BrokenPipe,
    /// Reports a terminal, file, or process failure.
    Io {
        /// Stores the diagnostic.
        message: String,
    },
    /// Reports a session or runtime failure.
    Session {
        /// Stores the diagnostic.
        message: String,
    },
    /// Reports invalid arguments.
    Usage {
        /// Stores the diagnostic.
        message: String,
    },
}

/// The exit code of a run whose reader went away, as the shell reports SIGPIPE.
const EXIT_BROKEN_PIPE: u8 = 141;
/// The exit code of an invalid command line.
const EXIT_USAGE: u8 = 2;
/// The exit code of any other failure.
const EXIT_FAILURE: u8 = 1;

impl CliError {
    const fn exit_code(&self) -> u8 {
        match self {
            Self::BrokenPipe => EXIT_BROKEN_PIPE,
            Self::Usage { message: _message } => EXIT_USAGE,
            Self::Io { message: _message } | Self::Session { message: _message } => EXIT_FAILURE,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BrokenPipe => formatter.write_str("downstream pipe closed"),
            Self::Io { message } => write!(formatter, "terminal I/O failed: {message}"),
            Self::Session { message } | Self::Usage { message } => formatter.write_str(message),
        }
    }
}

impl Error for CliError {}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::BrokenPipe {
            return Self::BrokenPipe;
        }
        Self::Io {
            message: error.to_string(),
        }
    }
}

/// How a command prints what it found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputFormat {
    /// Lines for a person.
    Text,
    /// One JSON document.
    Json,
}

impl OutputFormat {
    const fn from_json_flag(json: bool) -> Self {
        if json { Self::Json } else { Self::Text }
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

fn io_error(error: impl fmt::Display) -> CliError {
    CliError::Io {
        message: error.to_string(),
    }
}

/// Runs `future` to completion on a fresh single-threaded async runtime.
fn block_on<T>(future: impl Future<Output = Result<T, CliError>>) -> Result<T, CliError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| io_error(format!("cannot start the async runtime: {error}")))?;
    runtime.block_on(future)
}

/// Returns the active runtime socket for `shared`, starting a durable runtime
/// if none is currently serving its database.
fn ensure_runtime_socket(shared: &args::SharedArgs) -> Result<std::path::PathBuf, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    match session::served_socket(&database)? {
        Some(socket) => Ok(socket),
        None => serve::ensure_runtime(&workspace, &database),
    }
}

/// Attaches a [`crate::host::RootClient`] to `database`'s runtime socket when a
/// runtime currently holds the lease.
fn attach_served_root(
    database: &std::path::Path,
) -> Result<Option<crate::host::RootClient>, CliError> {
    let paths = crate::host::runtime_services::RuntimePaths::for_database(database)?;
    if !serve::lease_is_held(&paths).map_err(session_backend_error)? {
        return Ok(None);
    }
    let client = crate::host::RootClient::attach(paths.socket()).map_err(session_backend_error)?;
    Ok(Some(client))
}
