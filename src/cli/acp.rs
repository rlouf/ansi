//! CLI wiring for `ansi acp`, delegating the ACP v1 stdio server to `ansi-acp`.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use ansi_acp::{AcpConfig, AcpError, serve_stdio};
use clap::Args;

use crate::interpreter::StepBudget;
use ansi_frontend::InteractiveAgent;

use super::args::SharedArgs;
use super::{CliError, io_error, session_backend_error, usage_error};

/// `ansi acp`: run an Agent Client Protocol (ACP v1) server on stdio.
#[derive(Debug, Args)]
pub(super) struct AcpArgs {
    #[arg(
        long,
        value_name = "AGENT",
        help = "Default declared agent for new ACP sessions"
    )]
    pub(super) agent: Option<String>,
    #[arg(
        long,
        value_name = "PROFILE",
        help = "Override the agent or default model profile for new ACP sessions"
    )]
    pub(super) model: Option<String>,
    #[arg(
        long,
        value_name = "N",
        help = "Limit each turn to at most N model calls"
    )]
    pub(super) max_steps: Option<NonZeroUsize>,
    #[arg(
        long,
        help = "Run in a temporary database isolated from ~/.ansi/ansi.sqlite"
    )]
    pub(super) ephemeral: bool,
}

/// Runs the ACP JSON-RPC 2.0 server until stdin closes.
pub(super) fn run_acp(args: AcpArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let default_workspace = shared.workspace()?;
    let database = if args.ephemeral {
        PathBuf::new()
    } else {
        shared.database()?
    };
    let agent = match args.agent {
        Some(slug) => InteractiveAgent::Declared(slug),
        None => InteractiveAgent::BuiltIn { instructions: None },
    };
    let model = match args.model {
        Some(profile) => {
            let trimmed = profile.trim();
            if trimmed.is_empty() {
                return Err(usage_error("invalid --model profile: name cannot be empty"));
            }
            Some(ansi_manifest::ModelSpec::new(trimmed.to_owned()))
        }
        None => None,
    };
    let step_budget = match args.max_steps {
        Some(limit) => StepBudget::Limited(limit),
        None => StepBudget::Unlimited,
    };

    serve_stdio(AcpConfig {
        default_workspace,
        database,
        ephemeral: args.ephemeral,
        agent,
        model,
        step_budget,
        daemon_executable: None,
    })
    .map_err(|error| match error {
        AcpError::BrokenPipe => CliError::BrokenPipe,
        AcpError::Io(error) => io_error(error),
        AcpError::Session(message) => session_backend_error(message),
    })?;
    Ok(0)
}
