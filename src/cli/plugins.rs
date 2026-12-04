//! The `ansi plugins` commands: add, configure, doctor, install, connect, inspect, and remove.

mod add;
mod auth;
mod cache;
mod configure;
mod doctor;
mod inspect;
mod inventory;
mod lifecycle;
mod live;
mod manifest_io;
mod picker;

use clap::{Args, Subcommand, ValueEnum};

use super::{CliError, OutputFormat};
pub(super) use inventory::{offline_plugin_checks, ready_mcp_plugins};

/// The plugins that ship with ansi.
pub(super) const BUNDLED: &[(&str, &str)] = &[
    ("drive", include_str!("../../plugins/drive/plugin.yaml")),
    ("gmail", include_str!("../../plugins/gmail/plugin.yaml")),
    ("granola", include_str!("../../plugins/granola/plugin.yaml")),
    ("linear", include_str!("../../plugins/linear/plugin.yaml")),
];

/// `ansi plugins` arguments.
#[derive(Debug, Args)]
pub(super) struct PluginsArgs {
    #[command(subcommand)]
    pub(super) command: PluginsCommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum PluginsCommand {
    #[command(about = "List installed plugins and their auth status")]
    List(super::args::JsonArgs),
    #[command(
        about = "Show a plugin's tools, permissions, descriptions, and accounts",
        after_long_help = "Examples:\n  ansi plugins show linear\n  ansi plugins show linear --all\n  ansi plugins show linear --refresh\n  ansi plugins show linear --json"
    )]
    Show(ShowArgs),
    #[command(
        about = "Add an HTTP or stdio MCP server interactively without writing YAML",
        after_long_help = "Examples:\n  ansi plugins add https://mcp.example.com/mcp\n  ansi plugins add linear https://mcp.linear.app/mcp --read-only\n  ansi plugins add my-api https://api.example.com/mcp --auth bearer\n  ansi plugins add postgres --env DATABASE_URL -- npx -y @modelcontextprotocol/server-postgres"
    )]
    Add(AddArgs),
    #[command(
        about = "Enable/disable tools, change permissions, or update plugin settings without editing YAML",
        after_long_help = "Examples:\n  ansi plugins configure linear\n  ansi plugins configure linear --allow create_issue:write\n  ansi plugins configure linear --deny delete_issue\n  ansi plugins configure linear --prune\n  ansi plugins configure linear --read-only"
    )]
    Configure(ConfigureArgs),
    #[command(
        about = "Run live health checks against installed plugins (auth, connectivity, tool drift)",
        after_long_help = "Examples:\n  ansi plugins doctor\n  ansi plugins doctor linear\n  ansi plugins doctor --json"
    )]
    Doctor(DoctorArgs),
    #[command(
        about = "Install a bundled plugin or one from a directory, then connect it",
        after_long_help = "Examples:\n  ansi plugins install gmail\n  ansi plugins install ./plugins/gmail --no-connect"
    )]
    Install(InstallArgs),
    #[command(about = "Remove an installed plugin")]
    Remove(PluginNameArgs),
    #[command(
        about = "Connect an account, store a static API token, or configure a webhook secret",
        after_long_help = "Examples:\n  ansi plugins connect gmail\n  ansi plugins connect gmail --account another@example.com --default\n  ansi plugins connect my-api\n  ansi plugins connect my-api --token \"$API_TOKEN\"\n  printf '%s' \"$API_TOKEN\" | ansi plugins connect my-api --token-stdin\n  ansi plugins connect github --webhook-secret \"$GITHUB_SECRET\""
    )]
    Connect(ConnectArgs),
    #[command(
        about = "Forget a connected account (accepts a plugin name or provider key)",
        after_long_help = "Examples:\n  ansi plugins disconnect linear\n  ansi plugins disconnect google --account another@example.com"
    )]
    Disconnect(AccountArgs),
    #[command(about = "List a plugin's connected accounts")]
    Accounts(PluginNameArgs),
    #[command(
        about = "Show, set, or clear the default account when a provider has several",
        after_long_help = "Examples:\n  ansi plugins default gmail\n  ansi plugins default gmail you@example.com\n  ansi plugins default gmail --clear"
    )]
    Default(DefaultAccountArgs),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(super) enum AddAuthMode {
    #[default]
    Auto,
    None,
    Bearer,
    Header,
    Oauth2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(super) enum StdioCwdArg {
    #[default]
    Workspace,
    Plugin,
}

impl From<StdioCwdArg> for ansi_plugin::StdioCwd {
    fn from(value: StdioCwdArg) -> Self {
        match value {
            StdioCwdArg::Workspace => Self::Workspace,
            StdioCwdArg::Plugin => Self::Plugin,
        }
    }
}

#[derive(Debug, Args)]
pub(super) struct AddArgs {
    #[arg(
        value_name = "NAME_OR_URL",
        help = "Plugin name, or an HTTP MCP URL when omitting the name"
    )]
    pub(super) target: Option<String>,
    #[arg(
        value_name = "URL",
        help = "Streamable HTTP MCP URL (when an explicit name is given first)"
    )]
    pub(super) url: Option<String>,
    #[arg(
        last = true,
        value_name = "COMMAND",
        help = "Host-side stdio MCP command after `--` (e.g. `-- npx -y @modelcontextprotocol/server-postgres`)"
    )]
    pub(super) command: Vec<String>,
    #[arg(long, value_enum, default_value_t = AddAuthMode::Auto, help = "Authentication mode for HTTP MCPs")]
    pub(super) auth: AddAuthMode,
    #[arg(
        long,
        value_name = "HEADER",
        help = "HTTP header name for API-key auth (implies --auth header)"
    )]
    pub(super) auth_header: Option<String>,
    #[arg(
        long,
        value_name = "PREFIX",
        help = "Prefix prepended to the API key for --auth-header (e.g. 'Key ')"
    )]
    pub(super) auth_prefix: Option<String>,
    #[arg(
        long,
        value_name = "VAR",
        help = "Host environment variable holding the bearer token or API key"
    )]
    pub(super) auth_env: Option<String>,
    #[arg(
        long,
        value_name = "TOKEN",
        conflicts_with = "token_stdin",
        help = "Static bearer token or API key to store"
    )]
    pub(super) token: Option<String>,
    #[arg(
        long,
        conflicts_with = "token",
        help = "Read static bearer token or API key from stdin"
    )]
    pub(super) token_stdin: bool,
    #[arg(
        long = "header",
        value_name = "NAME=VALUE",
        help = "Static non-secret HTTP header sent on every MCP request (repeatable)"
    )]
    pub(super) headers: Vec<String>,
    #[arg(
        long = "scope",
        value_name = "SCOPE",
        help = "OAuth scope to request (repeatable)"
    )]
    pub(super) scopes: Vec<String>,
    #[arg(
        long,
        value_name = "ID",
        conflicts_with = "client_id_env",
        help = "Pre-registered OAuth client ID"
    )]
    pub(super) client_id: Option<String>,
    #[arg(
        long,
        value_name = "VAR",
        conflicts_with = "client_id",
        help = "Env var holding a pre-registered OAuth client ID"
    )]
    pub(super) client_id_env: Option<String>,
    #[arg(
        long,
        value_name = "VAR",
        help = "Env var holding a pre-registered OAuth client secret"
    )]
    pub(super) client_secret_env: Option<String>,
    #[arg(
        long = "env",
        value_name = "VAR",
        help = "Host environment variable name forwarded to a stdio MCP process (repeatable)"
    )]
    pub(super) env: Vec<String>,
    #[arg(long, value_enum, default_value_t = StdioCwdArg::Workspace, help = "Working directory for a stdio MCP process")]
    pub(super) cwd: StdioCwdArg,
    #[arg(
        long,
        value_name = "TEXT",
        help = "One-line plugin description (defaults to server metadata)"
    )]
    pub(super) description: Option<String>,
    #[arg(
        long,
        help = "Write the plugin under <workspace>/plugins/<name> instead of ~/.ansi/plugins/<name>"
    )]
    pub(super) project: bool,
    #[arg(long, conflicts_with_all = ["read_write", "all"], help = "Select only read-only tools without opening the picker")]
    pub(super) read_only: bool,
    #[arg(long, conflicts_with_all = ["read_only", "all"], help = "Select read and write tools without opening the picker")]
    pub(super) read_write: bool,
    #[arg(long, conflicts_with_all = ["read_only", "read_write"], help = "Select all discovered tools without opening the picker")]
    pub(super) all: bool,
    #[arg(
        long = "allow",
        value_name = "TOOL[:PERM]",
        help = "Explicitly allow a tool (e.g. list_issues:read); repeatable"
    )]
    pub(super) allow: Vec<String>,
    #[arg(
        short = 'y',
        long,
        help = "Accept default read-only (or all) selection without prompting"
    )]
    pub(super) yes: bool,
    #[arg(
        long,
        help = "Overwrite an existing plugin manifest with the same name"
    )]
    pub(super) force: bool,
}

#[derive(Debug, Args)]
pub(super) struct ConfigureArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(
        long = "allow",
        value_name = "TOOL[:PERM]",
        help = "Enable or update a tool's permission (e.g. save_issue:write); repeatable"
    )]
    pub(super) allow: Vec<String>,
    #[arg(
        long = "deny",
        value_name = "TOOL",
        help = "Disable a tool (repeatable)"
    )]
    pub(super) deny: Vec<String>,
    #[arg(
        long,
        help = "Remove tools from plugin.yaml that no longer exist on the remote MCP server"
    )]
    pub(super) prune: bool,
    #[arg(long, conflicts_with_all = ["read_write", "all"], help = "Replace tool selection with all read-only remote tools")]
    pub(super) read_only: bool,
    #[arg(long, conflicts_with_all = ["read_only", "all"], help = "Replace tool selection with read and write remote tools")]
    pub(super) read_write: bool,
    #[arg(long, conflicts_with_all = ["read_only", "read_write"], help = "Replace tool selection with all remote tools")]
    pub(super) all: bool,
    #[arg(
        long = "scope",
        value_name = "SCOPE",
        help = "Add an OAuth scope (repeatable)"
    )]
    pub(super) add_scopes: Vec<String>,
    #[arg(
        long = "header",
        value_name = "NAME=VALUE",
        help = "Set or update a static HTTP header (repeatable)"
    )]
    pub(super) headers: Vec<String>,
    #[arg(
        long = "remove-header",
        value_name = "NAME",
        help = "Remove a static HTTP header (repeatable)"
    )]
    pub(super) remove_headers: Vec<String>,
    #[arg(
        long = "env",
        value_name = "VAR",
        help = "Forward an additional host env var to a stdio MCP (repeatable)"
    )]
    pub(super) add_env: Vec<String>,
    #[arg(
        long = "remove-env",
        value_name = "VAR",
        help = "Stop forwarding a host env var to a stdio MCP (repeatable)"
    )]
    pub(super) remove_env: Vec<String>,
    #[arg(
        long,
        value_name = "TEXT",
        help = "Update the plugin's one-line description"
    )]
    pub(super) description: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct DoctorArgs {
    #[arg(
        value_name = "PLUGIN",
        help = "Check a single plugin (omit to check all)"
    )]
    pub(super) name: Option<String>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct ShowArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(
        long,
        help = "Query the live MCP server and also show available (disabled) remote tools"
    )]
    pub(super) all: bool,
    #[arg(
        long,
        help = "Refresh cached tool descriptions from the live MCP server"
    )]
    pub(super) refresh: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct PluginNameArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

#[derive(Debug, Args)]
pub(super) struct InstallArgs {
    #[arg(
        value_name = "PLUGIN",
        help = "A bundled plugin name, a directory holding plugin.yaml, or a manifest YAML file"
    )]
    pub(super) source: String,
    #[arg(long, help = "Install without opening the browser to connect")]
    pub(super) no_connect: bool,
}

#[derive(Debug, Args)]
pub(super) struct ConnectArgs {
    #[arg(value_name = "PLUGIN", help = "The plugin name")]
    pub(super) name: String,
    #[arg(
        long,
        value_name = "EMAIL",
        help = "The account, when the plugin holds several"
    )]
    pub(super) account: Option<String>,
    #[arg(
        long,
        help = "Set the connected account as the default for this provider"
    )]
    pub(super) default: bool,
    #[arg(
        long,
        value_name = "TOKEN",
        conflicts_with = "token_stdin",
        help = "Static bearer token or API key for bearer/header auth plugins"
    )]
    pub(super) token: Option<String>,
    #[arg(
        long,
        conflicts_with = "token",
        help = "Read the static bearer token or API key from stdin"
    )]
    pub(super) token_stdin: bool,
    #[arg(
        long,
        value_name = "SECRET",
        help = "Signing or bearer secret for a plugin's declarative webhook"
    )]
    pub(super) webhook_secret: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct AccountArgs {
    #[arg(
        value_name = "PLUGIN",
        help = "The plugin name or credential provider key (e.g. google, mcp.linear.app)"
    )]
    pub(super) name: String,
    #[arg(
        long,
        value_name = "EMAIL",
        help = "The account, when the provider holds several"
    )]
    pub(super) account: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct DefaultAccountArgs {
    #[arg(
        value_name = "PLUGIN",
        help = "The plugin name or credential provider key"
    )]
    pub(super) name: String,
    #[arg(
        value_name = "ACCOUNT",
        help = "Connected account to use by default (omit to show current default)"
    )]
    pub(super) account: Option<String>,
    #[arg(long, conflicts_with = "account", help = "Clear the default account")]
    pub(super) clear: bool,
}

pub(super) fn run_plugins(args: PluginsArgs) -> Result<u8, CliError> {
    match args.command {
        PluginsCommand::List(args) => inspect::list(OutputFormat::from_json_flag(args.json)),
        PluginsCommand::Show(args) => inspect::show(&args),
        PluginsCommand::Add(args) => add::run_add(args),
        PluginsCommand::Configure(args) => configure::run_configure(args),
        PluginsCommand::Doctor(args) => doctor::run_doctor(args),
        PluginsCommand::Install(args) => {
            let then = if args.no_connect {
                lifecycle::AfterInstall::Stop
            } else {
                lifecycle::AfterInstall::Connect
            };
            lifecycle::install(&args.source, then)
        }
        PluginsCommand::Remove(args) => lifecycle::remove(&args.name),
        PluginsCommand::Connect(args) => auth::connect(
            &args.name,
            args.account.as_deref(),
            args.token.as_deref(),
            args.token_stdin,
            args.webhook_secret.as_deref(),
            args.default,
        ),
        PluginsCommand::Disconnect(args) => auth::disconnect(&args.name, args.account.as_deref()),
        PluginsCommand::Accounts(args) => {
            auth::accounts(&args.name, OutputFormat::from_json_flag(args.json))
        }
        PluginsCommand::Default(args) => {
            auth::default_account(&args.name, args.account.as_deref(), args.clear)
        }
    }
}
