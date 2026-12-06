//! Composes the `ansi` binary from the interpreter, the line interface, and the runtime client.
//!
//! Each command owns its argument struct and runner. This module keeps only
//! the shared error type and the helpers every runner needs.

mod delegation;
mod entry;
mod init;
mod inspect;
mod new;

mod observer;
mod ops;

mod plugins;
mod repl;
mod run;
mod serve;
mod session;
mod shell;

mod terminal;
use ansi_frontend::setup as vm;

pub use self::entry::run_coding_cli;

use ansi_cli::cli::{
    CliError, acp, args, io_error, ninep, output, session_backend_error, usage_error,
};
use std::future::Future;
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
    match ansi_frontend::served_socket(&database).map_err(session_backend_error)? {
        Some(socket) => Ok(socket),
        None => ansi_frontend::ensure_runtime(&workspace, &database).map_err(session_backend_error),
    }
}
