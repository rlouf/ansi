//! CLI wiring for `ansi acp`, delegating the ACP v1 stdio server to `ansi-acp`.

pub(super) use ansi_acp::AcpArgs;
use std::path::PathBuf;

use ansi_acp::{AcpError, serve_local};

use super::args::SharedArgs;
use super::{CliError, io_error, session_backend_error, usage_error};

/// Runs the ACP JSON-RPC 2.0 server until stdin closes.
pub(super) fn run_acp(args: AcpArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if let Some(address) = args.connect {
        if shared.session_store.is_some() {
            return Err(usage_error("--session-store is local only"));
        }
        ansi_acp::serve_remote(
            &address,
            args.agent,
            shared.workspace.unwrap_or_else(|| PathBuf::from(".")),
        )
        .map_err(session_backend_error)?;
        return Ok(0);
    }
    serve_local(args, shared.workspace()?, shared.session_store).map_err(|error| match error {
        AcpError::BrokenPipe => CliError::BrokenPipe,
        AcpError::Io(error) => io_error(error),
        AcpError::Session(message) => session_backend_error(message),
    })?;
    Ok(0)
}
