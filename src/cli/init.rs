use clap::Args;
/// Arguments for `ansi init`.
#[derive(Debug, Args)]
pub struct InitArgs {
    #[arg(
        long,
        help = "Initialize ./ansi.toml in the current workspace instead of ~/.ansi/models.toml"
    )]
    pub project: bool,
    #[arg(
        long,
        value_name = "PROVIDER",
        help = "Configure a named model provider non-interactively"
    )]
    pub provider: Option<String>,
    #[arg(
        long,
        value_name = "URL",
        help = "Endpoint URL for endpoint-driven providers (e.g. OpenRouter or Ollama)"
    )]
    pub url: Option<String>,
    #[arg(
        long,
        value_name = "MODEL",
        help = "Model identifier (discovers newest available model when omitted)"
    )]
    pub model: Option<String>,
    #[arg(
        long,
        value_name = "ENV_VAR",
        conflicts_with = "api_key_stdin",
        help = "Environment variable holding the provider API key"
    )]
    pub api_key_env: Option<String>,
    #[arg(
        long,
        conflicts_with = "api_key_env",
        help = "Read the provider API key from stdin (saved to ~/.ansi/models.toml with mode 0600)"
    )]
    pub api_key_stdin: bool,
    #[arg(
        long,
        value_name = "NAME",
        help = "Profile name to save in ~/.ansi/models.toml"
    )]
    pub name: Option<String>,
    #[arg(long, help = "Do not mark the saved profile as default")]
    pub no_default: bool,
    #[arg(long, help = "Skip live endpoint verification before saving")]
    pub no_verify: bool,
    #[arg(
        long,
        help = "Overwrite an existing ./ansi.toml when used with --project"
    )]
    pub force: bool,
    #[arg(
        short = 'y',
        long,
        help = "Accept detected defaults without interactive prompts (used with --project)"
    )]
    pub yes: bool,
}
