//! Options shared by both ACP entry points.

use clap::Args;
use std::num::NonZeroUsize;

/// `ansi acp`: run an Agent Client Protocol (ACP v1) server on stdio.
#[derive(Debug, Args)]
pub struct AcpArgs {
    /// Connects to a trusted, already provisioned runtime over 9P.
    #[arg(long, value_name="ENDPOINT",conflicts_with_all=["ephemeral","model","max_steps"])]
    pub connect: Option<String>,
    /// Selects the declared agent for new sessions.
    #[arg(
        long,
        value_name = "AGENT",
        help = "Default declared agent for new ACP sessions"
    )]
    pub agent: Option<String>,
    /// Overrides the model profile.
    #[arg(
        long,
        value_name = "PROFILE",
        help = "Override the agent or default model profile for new ACP sessions"
    )]
    pub model: Option<String>,
    /// Caps model calls per turn.
    #[arg(
        long,
        value_name = "N",
        help = "Limit each turn to at most N model calls"
    )]
    pub max_steps: Option<NonZeroUsize>,
    /// Isolates the runtime in temporary storage.
    #[arg(
        long,
        help = "Run in a temporary database isolated from ~/.ansi/ansi.sqlite"
    )]
    pub ephemeral: bool,
}
