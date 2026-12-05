//! CLI wiring for `ansi acp`, delegating the ACP v1 stdio server to `ansi-acp`.

pub(super) use ansi_acp::AcpArgs;
use std::path::PathBuf;

use ansi_acp::{AcpError, serve_stdio};

use super::args::SharedArgs;
use super::{CliError, io_error, session_backend_error, usage_error};

/// Runs the ACP JSON-RPC 2.0 server until stdin closes.
pub(super) fn run_acp(args: AcpArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let default_workspace = shared.workspace()?;
    let database = if args.ephemeral {
        PathBuf::new()
    } else {
        shared.database()?
    };
    serve_stdio(
        args.config(default_workspace, database)
            .map_err(usage_error)?,
    )
    .map_err(|error| match error {
        AcpError::BrokenPipe => CliError::BrokenPipe,
        AcpError::Io(error) => io_error(error),
        AcpError::Session(message) => session_backend_error(message),
    })?;
    Ok(0)
}
