use clap::Args;
/// Options for serving a workspace.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Override `[ninep].bind` for this runtime (no authentication or TLS).
    #[arg(long, value_name = "ADDRESS:PORT")]
    pub listen: Option<std::net::SocketAddr>,
}
