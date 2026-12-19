use clap::Args;
/// Options for serving a workspace.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Override `[ninep].bind` for this runtime (no authentication or TLS).
    #[arg(long, value_name = "ADDRESS:PORT")]
    pub listen: Option<std::net::SocketAddr>,
}

/// Options for restarting the runtime.
#[derive(Debug, Args)]
pub struct RestartArgs {
    /// Show what the restart would do to the store and to running work, and change nothing.
    #[arg(long)]
    pub check: bool,
    /// Print the check as JSON instead of text.
    #[arg(long, requires = "check", help_heading = "Output")]
    pub json: bool,
}
