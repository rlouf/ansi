//! Zero-YAML onboarding (`add`), maintenance (`configure`), and live health checks (`doctor`).

use std::collections::BTreeMap;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::time::Instant;

use ansi_plugin::{
    AuthKind, AuthSpec, ErrorCode, MANIFEST_VERSION, McpSpec, OAuthClientSpec, OAuthProvider,
    Permission, PluginName, StdioCwd, StdioMcpSpec,
};
use clap::{Args, ValueEnum};
use serde_json::json;

use super::super::{CliError, OutputFormat, block_on, session_backend_error, usage_error};
use super::cache::{first_line, save_tool_cache, suggest_permission};
use super::live::connect_live_plugin;
use super::manifest_io::{
    ManifestDraft, infer_plugin_name, parse_tool_permission, slugify_plugin_name, write_manifest,
};
use super::picker::{
    PickerItem, ToolPreset, apply_preset, is_interactive_tty, prompt_yes_no, read_secret_prompt,
    run_tool_picker,
};
use super::{
    BUNDLED, available_plugin_inventory, credentials, directory, inspect_auth_status, installed,
    invalid_plugin_fix_hint, key_of, lookup_plugin_or_invalid, plugin_scope, plugin_scope_for_dir,
    resolve_static_oauth_client, workspace_dir,
};
use crate::host::plugins::{
    CredentialStore, ProviderKey, StoredCredential, authorize, discover, open_in_browser,
};
use crate::host::{McpPluginClient, McpToolDescriptor};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(in crate::cli) enum AddAuthMode {
    #[default]
    Auto,
    None,
    Bearer,
    Header,
    Oauth2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub(in crate::cli) enum StdioCwdArg {
    #[default]
    Workspace,
    Plugin,
}

impl From<StdioCwdArg> for StdioCwd {
    fn from(value: StdioCwdArg) -> Self {
        match value {
            StdioCwdArg::Workspace => Self::Workspace,
            StdioCwdArg::Plugin => Self::Plugin,
        }
    }
}

#[derive(Debug, Args)]
pub(in crate::cli) struct AddArgs {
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
pub(in crate::cli) struct ConfigureArgs {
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
pub(in crate::cli) struct DoctorArgs {
    #[arg(
        value_name = "PLUGIN",
        help = "Check a single plugin (omit to check all)"
    )]
    pub(super) name: Option<String>,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

fn parse_header_pair(raw: &str) -> Result<(String, String), CliError> {
    let Some((name, value)) = raw.split_once('=') else {
        return Err(usage_error(format!(
            "invalid --header {raw:?}; expected NAME=VALUE"
        )));
    };
    let name = name.trim().to_ascii_lowercase();
    let value = value.trim().to_owned();
    if name.is_empty() {
        return Err(usage_error("header name must not be empty"));
    }
    Ok((name, value))
}

fn looks_like_url(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
}

fn build_picker_items(
    descriptors: &[McpToolDescriptor],
    existing: &BTreeMap<String, Permission>,
    default_enable_read: bool,
) -> Vec<PickerItem> {
    let mut items = Vec::new();
    let mut seen_remote = std::collections::BTreeSet::new();
    for tool in descriptors {
        let name = tool.name.clone();
        if name == "help" {
            continue;
        }
        seen_remote.insert(name.clone());
        let suggested = suggest_permission(&name, tool.read_only_hint, tool.destructive_hint);
        let (enabled, permission) = match existing.get(&name) {
            Some(&perm) => (true, perm),
            None => (
                default_enable_read && suggested == Permission::Read,
                suggested,
            ),
        };
        items.push(PickerItem {
            name,
            description: first_line(tool.description.as_deref().unwrap_or_default()).to_owned(),
            enabled,
            permission,
            suggested,
            stale: false,
        });
    }
    for (name, &perm) in existing {
        if !seen_remote.contains(name) {
            items.push(PickerItem {
                name: name.clone(),
                description: "(not present on remote MCP server)".to_owned(),
                enabled: true,
                permission: perm,
                suggested: perm,
                stale: true,
            });
        }
    }
    items.sort_by(|a, b| a.stale.cmp(&b.stale).then_with(|| a.name.cmp(&b.name)));
    items
}

struct DiscoveredServer {
    descriptors: Vec<McpToolDescriptor>,
    server_name: Option<String>,
    server_desc: Option<String>,
}

struct HttpConnectOutcome {
    auth_spec: AuthSpec,
    pending_token: Option<String>,
    pending_oauth: Option<(ProviderKey, StoredCredential)>,
    discovered: DiscoveredServer,
}

struct ResolvedAddTarget {
    mcp_spec: McpSpec,
    auth_spec: AuthSpec,
    provisional_name: Option<String>,
    pending_token: Option<String>,
    pending_oauth: Option<(ProviderKey, StoredCredential)>,
    discovered: DiscoveredServer,
}

pub(super) fn run_add(args: AddArgs) -> Result<u8, CliError> {
    let store = credentials()?;

    // Parse target/url/command into either HTTP or Stdio mode.
    enum TargetMode {
        Http {
            explicit_name: Option<String>,
            url: String,
        },
        Stdio {
            explicit_name: Option<String>,
            command: Vec<String>,
        },
    }

    let mode = if !args.command.is_empty() {
        if args.url.is_some() {
            return Err(usage_error(
                "cannot pass both an HTTP URL and a stdio command after `--`",
            ));
        }
        TargetMode::Stdio {
            explicit_name: args.target.clone(),
            command: args.command.clone(),
        }
    } else {
        match (&args.target, &args.url) {
            (Some(first), Some(second)) => TargetMode::Http {
                explicit_name: Some(first.clone()),
                url: second.clone(),
            },
            (Some(first), None) if looks_like_url(first) => TargetMode::Http {
                explicit_name: None,
                url: first.clone(),
            },
            (Some(first), None) => {
                if BUNDLED.iter().any(|(name, _)| *name == first) {
                    return Err(usage_error(format!(
                        "{first} is a bundled plugin; run: ansi plugins install {first}"
                    )));
                }
                return Err(usage_error(format!(
                    "expected an HTTPS/loopback URL or `-- <command>` after {first:?}\n  Example: ansi plugins add {first} https://mcp.example.com/mcp\n  Example: ansi plugins add {first} -- npx -y @modelcontextprotocol/server-example"
                )));
            }
            (None, _) => {
                return Err(usage_error(
                    "specify an MCP URL or `-- <command>`\n  Example: ansi plugins add https://mcp.linear.app/mcp\n  Example: ansi plugins add postgres --env DATABASE_URL -- npx -y @modelcontextprotocol/server-postgres",
                ));
            }
        }
    };

    let mut static_headers = BTreeMap::new();
    for raw in &args.headers {
        let (k, v) = parse_header_pair(raw)?;
        static_headers.insert(k, v);
    }
    let header_pairs: Vec<(String, String)> = static_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let provided_token = if args.token_stdin {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim().to_owned();
        if trimmed.is_empty() {
            return Err(usage_error("token from stdin must not be empty"));
        }
        Some(trimmed)
    } else if let Some(tok) = &args.token {
        let trimmed = tok.trim().to_owned();
        if trimmed.is_empty() {
            return Err(usage_error("--token must not be empty"));
        }
        Some(trimmed)
    } else {
        None
    };

    let explicit_oauth_client = if args.client_id.is_some()
        || args.client_id_env.is_some()
        || args.client_secret_env.is_some()
    {
        Some(OAuthClientSpec {
            client_id: args.client_id.clone(),
            client_id_env: args.client_id_env.clone(),
            client_secret_env: args.client_secret_env.clone(),
        })
    } else {
        None
    };

    // Resolve connection, auth, and live tool descriptors.
    let resolved = match mode {
        TargetMode::Stdio {
            explicit_name,
            command,
        } => {
            if args.auth != AddAuthMode::Auto && args.auth != AddAuthMode::None {
                return Err(usage_error(
                    "stdio MCP plugins do not use HTTP auth; pass secrets with --env VAR",
                ));
            }
            if !static_headers.is_empty() {
                return Err(usage_error(
                    "--header only applies to HTTP MCP servers, not stdio",
                ));
            }
            let cwd_mode: StdioCwd = args.cwd.into();
            let current_dir = std::env::current_dir().ok();
            let mut env_pairs = Vec::new();
            for var in &args.env {
                if let Ok(value) = std::env::var(var) {
                    env_pairs.push((var.clone(), value));
                }
            }
            let discovered = block_on(async {
                let client =
                    McpPluginClient::connect_stdio(&command, &env_pairs, current_dir.as_deref())
                        .await
                        .map_err(session_backend_error)?;
                let (server_name, server_desc) = extract_server_meta(&client);
                let tools = client
                    .list_tool_descriptors()
                    .await
                    .map_err(session_backend_error);
                client.close().await;
                Ok::<_, CliError>(DiscoveredServer {
                    descriptors: tools?,
                    server_name,
                    server_desc,
                })
            })?;
            let fallback_name = explicit_name.or_else(|| {
                discovered
                    .server_name
                    .as_deref()
                    .and_then(slugify_plugin_name)
                    .or_else(|| {
                        command
                            .iter()
                            .rev()
                            .find(|arg| !arg.starts_with('-'))
                            .and_then(|arg| {
                                let tail = arg.rsplit('/').next().unwrap_or(arg);
                                let trimmed = tail
                                    .strip_prefix("server-")
                                    .or_else(|| tail.strip_prefix("mcp-server-"))
                                    .unwrap_or(tail);
                                slugify_plugin_name(trimmed)
                            })
                    })
            });
            ResolvedAddTarget {
                mcp_spec: McpSpec::Stdio(StdioMcpSpec {
                    command,
                    env: args.env.clone(),
                    cwd: cwd_mode,
                }),
                auth_spec: AuthSpec {
                    kind: AuthKind::None,
                    provider: OAuthProvider::Mcp,
                    scopes: Vec::new(),
                    identity: None,
                    client: None,
                    env: None,
                    header: None,
                    prefix: None,
                },
                provisional_name: fallback_name,
                pending_token: None,
                pending_oauth: None,
                discovered,
            }
        }
        TargetMode::Http { explicit_name, url } => {
            let effective_auth = if args.auth_header.is_some() && args.auth == AddAuthMode::Auto {
                AddAuthMode::Header
            } else if (provided_token.is_some() || args.auth_env.is_some())
                && args.auth == AddAuthMode::Auto
            {
                AddAuthMode::Bearer
            } else if (explicit_oauth_client.is_some() || !args.scopes.is_empty())
                && args.auth == AddAuthMode::Auto
            {
                AddAuthMode::Oauth2
            } else {
                args.auth
            };

            let connect_http = |url: String,
                                effective_auth: AddAuthMode,
                                header_pairs: Vec<(String, String)>,
                                provided_token: Option<String>|
             -> Result<HttpConnectOutcome, CliError> {
                match effective_auth {
                    AddAuthMode::None => {
                        let discovered = block_on(async {
                            let client =
                                McpPluginClient::connect_unauthenticated(&url, &header_pairs)
                                    .await
                                    .map_err(session_backend_error)?;
                            let (server_name, server_desc) = extract_server_meta(&client);
                            let tools = client
                                .list_tool_descriptors()
                                .await
                                .map_err(session_backend_error);
                            client.close().await;
                            Ok::<_, CliError>(DiscoveredServer {
                                descriptors: tools?,
                                server_name,
                                server_desc,
                            })
                        })?;
                        Ok(HttpConnectOutcome {
                            auth_spec: AuthSpec {
                                kind: AuthKind::None,
                                provider: OAuthProvider::Mcp,
                                scopes: Vec::new(),
                                identity: None,
                                client: None,
                                env: None,
                                header: None,
                                prefix: None,
                            },
                            pending_token: None,
                            pending_oauth: None,
                            discovered,
                        })
                    }
                    AddAuthMode::Bearer => {
                        let (secret, save_secret) = resolve_or_prompt_secret(
                            args.auth_env.as_deref(),
                            provided_token,
                            "Bearer token: ",
                        )?;
                        let discovered = block_on(async {
                            let client = McpPluginClient::connect(&url, &secret, &header_pairs)
                                .await
                                .map_err(session_backend_error)?;
                            let (server_name, server_desc) = extract_server_meta(&client);
                            let tools = client
                                .list_tool_descriptors()
                                .await
                                .map_err(session_backend_error);
                            client.close().await;
                            Ok::<_, CliError>(DiscoveredServer {
                                descriptors: tools?,
                                server_name,
                                server_desc,
                            })
                        })?;
                        Ok(HttpConnectOutcome {
                            auth_spec: AuthSpec {
                                kind: AuthKind::Bearer,
                                provider: OAuthProvider::Mcp,
                                scopes: Vec::new(),
                                identity: None,
                                client: None,
                                env: args.auth_env.clone(),
                                header: None,
                                prefix: None,
                            },
                            pending_token: save_secret,
                            pending_oauth: None,
                            discovered,
                        })
                    }
                    AddAuthMode::Header => {
                        let Some(raw_header) = args.auth_header.as_deref() else {
                            return Err(usage_error(
                                "--auth header requires --auth-header <HEADER_NAME>",
                            ));
                        };
                        let header_name = raw_header.trim().to_ascii_lowercase();
                        let (secret, save_secret) = resolve_or_prompt_secret(
                            args.auth_env.as_deref(),
                            provided_token,
                            &format!("API key ({header_name}): "),
                        )?;
                        let prefix = args.auth_prefix.clone();
                        let mut all_headers = header_pairs;
                        all_headers.push((
                            header_name.clone(),
                            format!("{}{secret}", prefix.as_deref().unwrap_or("")),
                        ));
                        let discovered = block_on(async {
                            let client =
                                McpPluginClient::connect_unauthenticated(&url, &all_headers)
                                    .await
                                    .map_err(session_backend_error)?;
                            let (server_name, server_desc) = extract_server_meta(&client);
                            let tools = client
                                .list_tool_descriptors()
                                .await
                                .map_err(session_backend_error);
                            client.close().await;
                            Ok::<_, CliError>(DiscoveredServer {
                                descriptors: tools?,
                                server_name,
                                server_desc,
                            })
                        })?;
                        Ok(HttpConnectOutcome {
                            auth_spec: AuthSpec {
                                kind: AuthKind::Header,
                                provider: OAuthProvider::Mcp,
                                scopes: Vec::new(),
                                identity: None,
                                client: None,
                                env: args.auth_env.clone(),
                                header: Some(header_name),
                                prefix,
                            },
                            pending_token: save_secret,
                            pending_oauth: None,
                            discovered,
                        })
                    }
                    AddAuthMode::Oauth2 => run_add_oauth(
                        &url,
                        &args.scopes,
                        explicit_oauth_client.as_ref(),
                        &header_pairs,
                        &store,
                    ),
                    AddAuthMode::Auto => {
                        // 1. Try unauthenticated connection first (zero friction for local dev servers).
                        let unauth = block_on(async {
                            let res: Result<DiscoveredServer, crate::host::McpError> = async {
                                let client =
                                    McpPluginClient::connect_unauthenticated(&url, &header_pairs)
                                        .await?;
                                let (server_name, server_desc) = extract_server_meta(&client);
                                let tools = client.list_tool_descriptors().await;
                                client.close().await;
                                Ok(DiscoveredServer {
                                    descriptors: tools?,
                                    server_name,
                                    server_desc,
                                })
                            }
                            .await;
                            Ok::<_, CliError>(res)
                        })?;
                        match unauth {
                            Ok(discovered) => Ok(HttpConnectOutcome {
                                auth_spec: AuthSpec {
                                    kind: AuthKind::None,
                                    provider: OAuthProvider::Mcp,
                                    scopes: Vec::new(),
                                    identity: None,
                                    client: None,
                                    env: None,
                                    header: None,
                                    prefix: None,
                                },
                                pending_token: None,
                                pending_oauth: None,
                                discovered,
                            }),
                            Err(err) if err.code == ErrorCode::AuthenticationRequired => {
                                // 2. Check if the server advertises MCP OAuth discovery metadata.
                                let has_oauth = block_on(async {
                                    Ok::<_, CliError>(discover(&url).await.is_ok())
                                })?;
                                if has_oauth {
                                    run_add_oauth(
                                        &url,
                                        &args.scopes,
                                        explicit_oauth_client.as_ref(),
                                        &header_pairs,
                                        &store,
                                    )
                                } else {
                                    // 3. Fall back to Bearer token (prompted with masked input on TTY).
                                    let (secret, save_secret) = resolve_or_prompt_secret(
                                        args.auth_env.as_deref(),
                                        provided_token,
                                        &format!(
                                            "Server requires authentication. Bearer token for {url}: "
                                        ),
                                    )?;
                                    let discovered = block_on(async {
                                        let client =
                                            McpPluginClient::connect(&url, &secret, &header_pairs)
                                                .await
                                                .map_err(session_backend_error)?;
                                        let (server_name, server_desc) =
                                            extract_server_meta(&client);
                                        let tools = client
                                            .list_tool_descriptors()
                                            .await
                                            .map_err(session_backend_error);
                                        client.close().await;
                                        Ok::<_, CliError>(DiscoveredServer {
                                            descriptors: tools?,
                                            server_name,
                                            server_desc,
                                        })
                                    })?;
                                    Ok(HttpConnectOutcome {
                                        auth_spec: AuthSpec {
                                            kind: AuthKind::Bearer,
                                            provider: OAuthProvider::Mcp,
                                            scopes: Vec::new(),
                                            identity: None,
                                            client: None,
                                            env: args.auth_env.clone(),
                                            header: None,
                                            prefix: None,
                                        },
                                        pending_token: save_secret,
                                        pending_oauth: None,
                                        discovered,
                                    })
                                }
                            }
                            Err(other) => Err(session_backend_error(other)),
                        }
                    }
                }
            };

            let outcome = connect_http(url.clone(), effective_auth, header_pairs, provided_token)?;
            let name = explicit_name
                .or_else(|| infer_plugin_name(&url, outcome.discovered.server_name.as_deref()));
            ResolvedAddTarget {
                mcp_spec: McpSpec::Http(url),
                auth_spec: outcome.auth_spec,
                provisional_name: name,
                pending_token: outcome.pending_token,
                pending_oauth: outcome.pending_oauth,
                discovered: outcome.discovered,
            }
        }
    };

    let ResolvedAddTarget {
        mcp_spec,
        auth_spec,
        provisional_name,
        pending_token,
        pending_oauth,
        discovered:
            DiscoveredServer {
                descriptors,
                server_name,
                server_desc,
            },
    } = resolved;

    let raw_name = provisional_name.ok_or_else(|| {
        usage_error(
            "could not infer a plugin name; pass one explicitly: ansi plugins add <NAME> ...",
        )
    })?;
    let plugin_name = PluginName::new(raw_name).map_err(|error| usage_error(error.to_string()))?;

    let target_root = if args.project {
        workspace_dir().ok_or_else(|| {
            usage_error("cannot determine current working directory for --project")
        })?
    } else {
        directory()?
    };
    let target_dir = target_root.join(plugin_name.as_str());
    if target_dir.join("plugin.yaml").is_file() && !args.force {
        return Err(usage_error(format!(
            "plugin {} already exists at {}; use `ansi plugins configure {}` to modify it or pass --force to replace",
            plugin_name,
            target_dir.display(),
            plugin_name
        )));
    }

    if descriptors.is_empty() {
        return Err(session_backend_error(format!(
            "{} advertised zero tools; cannot create plugin manifest",
            plugin_name
        )));
    }

    // Select tools via explicit flags or interactive preset + picker.
    let mut items = build_picker_items(&descriptors, &BTreeMap::new(), true);
    if !args.allow.is_empty() {
        for item in &mut items {
            item.enabled = false;
        }
        for spec in &args.allow {
            let suggested = items
                .iter()
                .find(|i| i.name == spec.split(':').next().unwrap_or(spec))
                .map(|i| i.suggested)
                .unwrap_or(Permission::Read);
            let (tool_name, perm) = parse_tool_permission(spec, suggested)?;
            let Some(item) = items.iter_mut().find(|i| i.name == tool_name) else {
                return Err(usage_error(format!(
                    "tool {tool_name:?} was not found on the remote MCP server"
                )));
            };
            item.enabled = true;
            item.permission = perm;
        }
    } else if args.read_only {
        apply_preset(&mut items, ToolPreset::ReadOnly);
    } else if args.read_write {
        apply_preset(&mut items, ToolPreset::ReadWrite);
    } else if args.all {
        apply_preset(&mut items, ToolPreset::All);
    } else if args.yes || !is_interactive_tty() {
        // Default non-interactive selection: read-only tools if any, otherwise all.
        let has_read = items.iter().any(|i| i.suggested == Permission::Read);
        apply_preset(
            &mut items,
            if has_read {
                ToolPreset::ReadOnly
            } else {
                ToolPreset::All
            },
        );
    } else {
        let title = format!("Configure tools for {}", plugin_name);
        if !run_tool_picker(&title, &mut items, true)? {
            println!("cancelled");
            return Ok(0);
        }
    }

    let mut tools = BTreeMap::new();
    for item in &items {
        if item.enabled && !item.stale {
            tools.insert(item.name.clone(), item.permission);
        }
    }
    if tools.is_empty() {
        return Err(usage_error(
            "no tools selected; pass --all or --allow TOOL[:PERM] to select tools",
        ));
    }

    let description = args
        .description
        .filter(|d| !d.trim().is_empty())
        .or_else(|| {
            server_desc
                .as_deref()
                .map(first_line)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            let label = server_name.as_deref().unwrap_or(plugin_name.as_str());
            format!("MCP tools from {label}.")
        });

    let is_stdio = mcp_spec.stdio().is_some();
    let draft = ManifestDraft {
        name: plugin_name.clone(),
        version: MANIFEST_VERSION,
        description,
        mcp: Some(mcp_spec),
        auth: Some(auth_spec),
        headers: static_headers,
        tools,
        webhook: None,
        listener: None,
    };

    let manifest_path = write_manifest(&target_dir, &draft)?;
    if let Some(secret) = pending_token {
        store
            .write_token(plugin_name.as_str(), &secret)
            .map_err(session_backend_error)?;
    }
    if let Some((key, record)) = pending_oauth {
        store.write(&key, &record).map_err(session_backend_error)?;
    }
    save_tool_cache(plugin_name.as_str(), &descriptors);

    println!(
        "✓ Added {} ({} of {} tools enabled) in {}",
        plugin_name,
        draft.tools.len(),
        descriptors.len(),
        manifest_path.display()
    );
    if args.project && is_stdio {
        println!(
            "  Note: workspace stdio plugins require trust before running; run: ansi plugins install {}",
            target_dir.display()
        );
    }
    if let Some((first_tool, _)) = draft.tools.iter().next() {
        println!("  Try in ansi: /tools/{plugin_name}/{first_tool} --help");
    }
    println!(
        "  Inspect or change tools anytime: ansi plugins show {plugin_name} / ansi plugins configure {plugin_name}"
    );
    Ok(0)
}

fn extract_server_meta(client: &McpPluginClient) -> (Option<String>, Option<String>) {
    let meta = client.server_metadata();
    (meta.name, meta.description)
}

fn resolve_or_prompt_secret(
    auth_env: Option<&str>,
    provided: Option<String>,
    prompt: &str,
) -> Result<(String, Option<String>), CliError> {
    if let Some(secret) = provided {
        return Ok((secret.clone(), Some(secret)));
    }
    if let Some(env_name) = auth_env
        && let Ok(val) = std::env::var(env_name)
    {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Ok((trimmed.to_owned(), None));
        }
    }
    let entered = read_secret_prompt(prompt)?;
    Ok((entered.clone(), Some(entered)))
}

fn run_add_oauth(
    url: &str,
    scopes: &[String],
    client_spec: Option<&OAuthClientSpec>,
    header_pairs: &[(String, String)],
    store: &CredentialStore,
) -> Result<HttpConnectOutcome, CliError> {
    let key = ProviderKey::of(OAuthProvider::Mcp, url);
    let existing_accounts = store.accounts(&key).map_err(session_backend_error)?;
    let existing_account = store
        .default_account(&key)
        .map_err(session_backend_error)?
        .filter(|a| existing_accounts.contains(a))
        .or_else(|| existing_accounts.first().cloned());

    // Reuse an already-connected account for this host if it covers requested scopes.
    let mut pending_oauth = None;
    let bearer_for_discovery: String;
    if let Some(account) = &existing_account
        && let Some(record) = store.read(&key, account).map_err(session_backend_error)?
        && scopes.iter().all(|s| record.granted_scopes().contains(s))
    {
        bearer_for_discovery = block_on(async {
            let manager = store
                .manager(OAuthProvider::Mcp, &key, account, url)
                .await
                .map_err(session_backend_error)?;
            manager
                .get_access_token()
                .await
                .map_err(session_backend_error)
        })?;
    } else {
        let registration = match client_spec {
            Some(spec) => Some(resolve_static_oauth_client(spec)?),
            None => None,
        };
        let mut stderr = io::stderr().lock();
        let authorized = block_on(async {
            authorize(
                OAuthProvider::Mcp,
                url,
                registration.as_ref(),
                scopes,
                &open_in_browser,
                &mut stderr,
            )
            .await
            .map_err(session_backend_error)
        })?;
        let Some(token) = authorized.access_token() else {
            return Err(session_backend_error("the OAuth flow produced no token"));
        };
        bearer_for_discovery = token.to_owned();
        let record = StoredCredential {
            account: "default".to_owned(),
            provider: OAuthProvider::Mcp,
            server: url.to_owned(),
            registration: authorized.registration,
            credentials: serde_json::to_value(&authorized.credentials)
                .map_err(session_backend_error)?,
        };
        pending_oauth = Some((key, record));
    }

    let discovered = block_on(async {
        let client = McpPluginClient::connect(url, &bearer_for_discovery, header_pairs)
            .await
            .map_err(session_backend_error)?;
        let (server_name, server_desc) = extract_server_meta(&client);
        let tools = client
            .list_tool_descriptors()
            .await
            .map_err(session_backend_error);
        client.close().await;
        Ok::<_, CliError>(DiscoveredServer {
            descriptors: tools?,
            server_name,
            server_desc,
        })
    })?;

    Ok(HttpConnectOutcome {
        auth_spec: AuthSpec {
            kind: AuthKind::Oauth2,
            provider: OAuthProvider::Mcp,
            scopes: scopes.to_vec(),
            identity: None,
            client: client_spec.cloned(),
            env: None,
            header: None,
            prefix: None,
        },
        pending_token: None,
        pending_oauth,
        discovered,
    })
}

pub(super) fn run_configure(args: ConfigureArgs) -> Result<u8, CliError> {
    let plugin = installed(&args.name)?;
    let mut manifest = plugin.manifest.clone();
    let store = credentials()?;
    let workspace = std::env::current_dir().ok();
    let trusted = plugin_scope(&plugin) == "global";

    let mut changed = false;

    if let Some(desc) = &args.description {
        if desc.trim().is_empty() {
            return Err(usage_error("--description must not be empty"));
        }
        manifest.description = desc.trim().to_owned();
        changed = true;
    }
    for raw in &args.headers {
        let (k, v) = parse_header_pair(raw)?;
        manifest.headers.insert(k, v);
        changed = true;
    }
    for name in &args.remove_headers {
        let lower = name.trim().to_ascii_lowercase();
        manifest.headers.remove(&lower);
        changed = true;
    }
    if !args.add_env.is_empty() || !args.remove_env.is_empty() {
        let Some(McpSpec::Stdio(stdio)) = manifest.mcp.as_mut() else {
            return Err(usage_error(
                "--env and --remove-env only apply to stdio MCP plugins",
            ));
        };
        for var in &args.add_env {
            if !stdio.env.iter().any(|existing| existing == var) {
                stdio.env.push(var.clone());
                changed = true;
            }
        }
        for var in &args.remove_env {
            let before = stdio.env.len();
            stdio.env.retain(|existing| existing != var);
            if stdio.env.len() != before {
                changed = true;
            }
        }
    }
    if !args.add_scopes.is_empty() {
        let Some(auth) = manifest.auth.as_mut() else {
            return Err(usage_error(format!(
                "{} does not use OAuth authentication",
                manifest.name
            )));
        };
        if auth.kind != AuthKind::Oauth2 {
            return Err(usage_error(format!(
                "{} does not use OAuth authentication",
                manifest.name
            )));
        }
        for scope in &args.add_scopes {
            if !auth.scopes.iter().any(|existing| existing == scope) {
                auth.scopes.push(scope.clone());
                changed = true;
            }
        }
    }

    let wants_preset = args.read_only || args.read_write || args.all;
    let has_tool_flags =
        !args.allow.is_empty() || !args.deny.is_empty() || args.prune || wants_preset;
    let interactive = !changed && !has_tool_flags;

    let needs_live = manifest.mcp.is_some()
        && (interactive || args.prune || wants_preset || !args.allow.is_empty());

    let descriptors: Option<Vec<McpToolDescriptor>> = if needs_live {
        let live_result = block_on(async {
            let res: Result<Vec<McpToolDescriptor>, ansi_plugin::PluginError> = async {
                let live =
                    connect_live_plugin(&plugin, workspace.as_deref(), &store, trusted).await?;
                let tools = live.client.list_tool_descriptors().await;
                live.client.close().await;
                tools.map_err(ansi_plugin::PluginError::from)
            }
            .await;
            Ok::<_, CliError>(res)
        })?;
        match live_result {
            Ok(tools) => {
                save_tool_cache(manifest.name.as_str(), &tools);
                Some(tools)
            }
            Err(error) => {
                if interactive || args.prune || wants_preset {
                    return Err(session_backend_error(format!(
                        "cannot inspect live tools for {}: {error}",
                        manifest.name
                    )));
                }
                None
            }
        }
    } else {
        None
    };

    if interactive {
        let Some(descriptors) = descriptors.as_deref() else {
            return Err(usage_error(format!(
                "{} has no MCP tools to configure",
                manifest.name
            )));
        };
        let mut items = build_picker_items(descriptors, &manifest.tools, false);
        let title = format!("Configure {}", manifest.name);
        if !run_tool_picker(&title, &mut items, false)? {
            println!("no changes saved");
            return Ok(0);
        }
        let mut next_tools = BTreeMap::new();
        for item in &items {
            if item.enabled {
                next_tools.insert(item.name.clone(), item.permission);
            }
        }
        if next_tools.is_empty() {
            return Err(usage_error("cannot save plugin with zero enabled tools"));
        }
        manifest.tools = next_tools;
        changed = true;
    } else if has_tool_flags {
        if wants_preset {
            let Some(descriptors) = descriptors.as_deref() else {
                return Err(usage_error("preset selection requires an MCP server"));
            };
            let mut items = build_picker_items(descriptors, &manifest.tools, false);
            let preset = if args.read_only {
                ToolPreset::ReadOnly
            } else if args.read_write {
                ToolPreset::ReadWrite
            } else {
                ToolPreset::All
            };
            apply_preset(&mut items, preset);
            manifest.tools.clear();
            for item in &items {
                if item.enabled && !item.stale {
                    manifest.tools.insert(item.name.clone(), item.permission);
                }
            }
            changed = true;
        }
        if args.prune {
            let Some(descriptors) = descriptors.as_deref() else {
                return Err(usage_error("--prune requires an MCP server"));
            };
            let live_names: std::collections::BTreeSet<&str> =
                descriptors.iter().map(|t| t.name.as_str()).collect();
            let removed: Vec<String> = manifest
                .tools
                .keys()
                .filter(|name| !live_names.contains(name.as_str()))
                .cloned()
                .collect();
            for name in &removed {
                manifest.tools.remove(name);
            }
            if !removed.is_empty() {
                println!("pruned stale tool(s): {}", removed.join(", "));
                changed = true;
            } else {
                println!("no stale tools to prune");
            }
        }
        for spec in &args.allow {
            let default_perm = descriptors
                .as_deref()
                .and_then(|list| {
                    list.iter()
                        .find(|t| t.name == spec.split(':').next().unwrap_or(spec))
                })
                .map(|t| suggest_permission(&t.name, t.read_only_hint, t.destructive_hint))
                .unwrap_or(Permission::Read);
            let (tool_name, perm) = parse_tool_permission(spec, default_perm)?;
            if let Some(list) = descriptors.as_deref()
                && !list.iter().any(|t| t.name == tool_name)
            {
                return Err(usage_error(format!(
                    "tool {tool_name:?} does not exist on {}'s MCP server",
                    manifest.name
                )));
            }
            manifest.tools.insert(tool_name, perm);
            changed = true;
        }
        for name in &args.deny {
            if manifest.tools.remove(name.trim()).is_some() {
                changed = true;
            }
        }
        if manifest.mcp.is_some() && manifest.tools.is_empty() {
            return Err(usage_error("cannot leave an MCP plugin with zero tools"));
        }
    }

    if !changed {
        println!("no changes");
        return Ok(0);
    }

    // If write tools were enabled on a read-only MCP OAuth plugin, check whether a `write` scope exists.
    let mut needs_reauth = !args.add_scopes.is_empty();
    let has_write_tools = manifest
        .tools
        .values()
        .any(|perm| *perm != Permission::Read);
    if has_write_tools
        && let Some(mcp_url) = manifest.mcp_url().map(str::to_owned)
        && let Some(auth) = manifest.auth.as_mut()
        && auth.kind == AuthKind::Oauth2
        && auth.provider == OAuthProvider::Mcp
        && auth.scopes == vec!["read".to_owned()]
        && let Ok(Ok(meta)) = block_on(async { Ok::<_, CliError>(discover(&mcp_url).await) })
        && meta.scopes_supported.iter().any(|s| s == "write")
    {
        let should_add = if is_interactive_tty() {
            prompt_yes_no(
                "You enabled non-read tools while auth.scopes is [read]. Add 'write' scope and re-authorize?",
                true,
            )?
        } else {
            false
        };
        if should_add {
            auth.scopes.push("write".to_owned());
            needs_reauth = true;
        }
    }

    let draft = ManifestDraft::from(&manifest);
    let path = write_manifest(&plugin.directory, &draft)?;
    println!(
        "✓ Updated {} ({} tools enabled) in {}",
        manifest.name,
        manifest.tools.len(),
        path.display()
    );

    if needs_reauth && key_of(&manifest).is_some() {
        if is_interactive_tty() {
            let reauth = prompt_yes_no(
                &format!("Re-authorize {} now for the updated scopes?", manifest.name),
                true,
            )?;
            if reauth {
                return super::connect(manifest.name.as_str(), None, None, false, None, false);
            }
        }
        println!(
            "  Run `ansi plugins connect {}` to authorize the updated scopes.",
            manifest.name
        );
    }

    Ok(0)
}

pub(super) fn run_doctor(args: DoctorArgs) -> Result<u8, CliError> {
    let (plugins, invalid) = match &args.name {
        Some(name) => match lookup_plugin_or_invalid(name)? {
            Ok(plugin) => (vec![plugin], Vec::new()),
            Err(bad) => (Vec::new(), vec![bad]),
        },
        None => {
            let inventory = available_plugin_inventory()?;
            (inventory.plugins, inventory.invalid)
        }
    };
    let store = credentials()?;
    let workspace = std::env::current_dir().ok();
    let format = OutputFormat::from_json_flag(args.json);

    if plugins.is_empty() && invalid.is_empty() {
        if format == OutputFormat::Json {
            println!("{}", json!({"ok": true, "plugins": []}));
        } else {
            println!(
                "no plugins installed; try: ansi plugins add <URL> or ansi plugins install linear"
            );
        }
        return Ok(0);
    }

    let mut results = block_on(async {
        let mut handles = Vec::with_capacity(plugins.len());
        for plugin in plugins {
            let store = store.clone();
            let workspace = workspace.clone();
            let scope = plugin_scope(&plugin);
            let trusted = scope == "global";
            let handle = tokio::spawn(async move {
                doctor_one_plugin(plugin, scope, trusted, workspace.as_deref(), &store).await
            });
            handles.push(handle);
        }
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            if let Ok(report) = handle.await {
                out.push(report);
            }
        }
        Ok::<_, CliError>(out)
    })?;

    for bad in invalid {
        let scope = plugin_scope_for_dir(&bad.directory);
        let fix = invalid_plugin_fix_hint(&bad, scope);
        results.push(json!({
            "name": bad.name,
            "scope": scope,
            "status": "error",
            "auth_status": "invalid_manifest",
            "detail": format!("invalid manifest: {}", first_line(&bad.error)),
            "fix": fix,
        }));
    }
    results.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });

    let all_ok = results.iter().all(|r| r["status"] == "ok");
    if format == OutputFormat::Json {
        println!("{}", json!({"ok": all_ok, "plugins": results}));
        return Ok(if all_ok { 0 } else { 1 });
    }

    let mut stdout = io::stdout().lock();
    for report in &results {
        let status = report["status"].as_str().unwrap_or("error");
        let badge = match status {
            "ok" => "✓",
            "warn" => "!",
            _ => "✗",
        };
        let name = report["name"].as_str().unwrap_or("");
        let scope = report["scope"].as_str().unwrap_or("");
        let detail = report["detail"].as_str().unwrap_or("");
        writeln!(stdout, "{badge} {name} [{scope}]  {detail}")?;
        if let Some(fix) = report["fix"].as_str() {
            writeln!(stdout, "    fix: {fix}")?;
        }
    }
    Ok(if all_ok { 0 } else { 1 })
}

async fn doctor_one_plugin(
    plugin: crate::host::plugins::InstalledPlugin,
    scope: &'static str,
    trusted: bool,
    workspace: Option<&Path>,
    store: &CredentialStore,
) -> serde_json::Value {
    let manifest = &plugin.manifest;
    let name = manifest.name.as_str();
    let auth = inspect_auth_status(&plugin, scope, store);

    if manifest.mcp.is_none() {
        return json!({
            "name": name,
            "scope": scope,
            "status": if auth.ok { "ok" } else { "warn" },
            "auth_status": auth.code,
            "detail": auth.label,
            "fix": auth.fix_hint,
        });
    }

    if !auth.ok {
        return json!({
            "name": name,
            "scope": scope,
            "status": "error",
            "auth_status": auth.code,
            "detail": auth.label,
            "fix": auth.fix_hint,
        });
    }

    let started = Instant::now();
    let live = match connect_live_plugin(&plugin, workspace, store, trusted).await {
        Ok(live) => live,
        Err(error) => {
            return json!({
                "name": name,
                "scope": scope,
                "status": "error",
                "auth_status": auth.code,
                "detail": error.message,
                "fix": auth.fix_hint,
            });
        }
    };
    let tools_result = live.client.list_tool_descriptors().await;
    live.client.close().await;
    let total_ms = started.elapsed().as_millis();

    let descriptors = match tools_result {
        Ok(tools) => {
            save_tool_cache(name, &tools);
            tools
        }
        Err(error) => {
            return json!({
                "name": name,
                "scope": scope,
                "status": "error",
                "auth_status": auth.code,
                "latency_ms": total_ms,
                "detail": format!("tools/list failed: {}", error.message),
                "fix": format!("ansi plugins connect {name}"),
            });
        }
    };

    let live_names: std::collections::BTreeSet<&str> =
        descriptors.iter().map(|t| t.name.as_str()).collect();
    let missing: Vec<&str> = manifest
        .tools
        .keys()
        .filter(|tool| !live_names.contains(tool.as_str()))
        .map(String::as_str)
        .collect();
    let extra_available = live_names
        .iter()
        .filter(|tool| **tool != "help" && !manifest.tools.contains_key(**tool))
        .count();

    if !missing.is_empty() {
        return json!({
            "name": name,
            "scope": scope,
            "status": "error",
            "auth_status": auth.code,
            "latency_ms": total_ms,
            "connect_ms": live.connect_ms,
            "enabled_tools": manifest.tools.len(),
            "remote_tools": descriptors.len(),
            "missing_tools": missing,
            "detail": format!(
                "connected ({total_ms}ms), but {} manifest tool(s) missing on server: {}",
                missing.len(),
                missing.join(", ")
            ),
            "fix": format!("ansi plugins configure {name} --prune"),
        });
    }

    let extra_note = if extra_available > 0 {
        format!(" (+{extra_available} more available via `ansi plugins show {name} --all`)")
    } else {
        String::new()
    };
    json!({
        "name": name,
        "scope": scope,
        "status": "ok",
        "auth_status": auth.code,
        "latency_ms": total_ms,
        "connect_ms": live.connect_ms,
        "enabled_tools": manifest.tools.len(),
        "remote_tools": descriptors.len(),
        "available_unenabled": extra_available,
        "detail": format!(
            "{} · {}/{} tools verified ({total_ms}ms){extra_note}",
            auth.label,
            manifest.tools.len(),
            descriptors.len()
        ),
        "fix": serde_json::Value::Null,
    })
}
