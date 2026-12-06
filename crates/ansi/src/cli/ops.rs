//! Operational CLI subcommands for inspecting and steering an event-driven
//! `ansi` workspace: `events`, `agents`, `models`, and `doctor`.
//!
//! Read-only commands open Dispatch read-only so they work even when no
//! runtime is serving; mutating commands (`emit`, `requeue`) and live
//! streaming (`tail --follow`) speak 9P to the runtime root.

mod events;
mod models;
mod workspace;

use super::args::SharedArgs;
use super::{CliError, session_backend_error};

pub(super) use events::run_events;
pub(super) use models::run_models;
pub(super) use workspace::{run_agents, run_doctor};

pub(super) use ansi_cli::cli::ops::*;
fn connect_root_client(shared: &SharedArgs) -> Result<ansi_transport::Client, CliError> {
    let socket = super::ensure_runtime_socket(shared)?;
    ansi_transport::Client::attach(&socket, "").map_err(session_backend_error)
}
