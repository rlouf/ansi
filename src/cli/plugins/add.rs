//! Zero-YAML MCP server onboarding (`ansi plugins add`).

use std::collections::BTreeMap;
use std::io::{self, Read as _};

use ansi_plugin::{
    AuthKind, AuthSpec, ErrorCode, MANIFEST_VERSION, McpSpec, OAuthClientSpec, OAuthProvider,
    Permission, PluginName, StdioCwd, StdioMcpSpec,
};

use super::super::{CliError, block_on, session_backend_error, usage_error};
use super::auth::resolve_static_oauth_client;
use super::cache::{first_line, save_tool_cache};
use super::inventory::{credentials, directory, parse_header_pair, workspace_dir};
use super::manifest_io::{
    ManifestDraft, infer_plugin_name, parse_tool_permission, slugify_plugin_name, write_manifest,
};
use super::picker::{
    ToolPreset, apply_preset, build_picker_items, is_interactive_tty, read_secret_prompt,
    run_tool_picker,
};
use super::{AddArgs, AddAuthMode, BUNDLED};
use crate::host::plugins::{
    CredentialStore, ProviderKey, StoredCredential, authorize, discover, open_in_browser,
};
use crate::host::{McpError, McpPluginClient, McpToolDescriptor};

fn looks_like_url(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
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

fn auth_spec_none() -> AuthSpec {
    AuthSpec {
        kind: AuthKind::None,
        provider: OAuthProvider::Mcp,
        scopes: Vec::new(),
        identity: None,
        client: None,
        env: None,
        header: None,
        prefix: None,
    }
}

fn auth_spec_bearer(env: Option<String>) -> AuthSpec {
    AuthSpec {
        kind: AuthKind::Bearer,
        env,
        ..auth_spec_none()
    }
}

fn auth_spec_header(header: String, prefix: Option<String>, env: Option<String>) -> AuthSpec {
    AuthSpec {
        kind: AuthKind::Header,
        header: Some(header),
        prefix,
        env,
        ..auth_spec_none()
    }
}

fn auth_spec_oauth(scopes: Vec<String>, client: Option<OAuthClientSpec>) -> AuthSpec {
    AuthSpec {
        kind: AuthKind::Oauth2,
        scopes,
        client,
        ..auth_spec_none()
    }
}

async fn inspect_client(client: McpPluginClient) -> Result<DiscoveredServer, McpError> {
    let meta = client.server_metadata();
    let tools = client.list_tool_descriptors().await;
    client.close().await;
    Ok(DiscoveredServer {
        descriptors: tools?,
        server_name: meta.name,
        server_desc: meta.description,
    })
}

fn parse_add_target(args: &AddArgs) -> Result<TargetMode, CliError> {
    if !args.command.is_empty() {
        if args.url.is_some() {
            return Err(usage_error(
                "cannot pass both an HTTP URL and a stdio command after `--`",
            ));
        }
        return Ok(TargetMode::Stdio {
            explicit_name: args.target.clone(),
            command: args.command.clone(),
        });
    }
    match (&args.target, &args.url) {
        (Some(first), Some(second)) => Ok(TargetMode::Http {
            explicit_name: Some(first.clone()),
            url: second.clone(),
        }),
        (Some(first), None) if looks_like_url(first) => Ok(TargetMode::Http {
            explicit_name: None,
            url: first.clone(),
        }),
        (Some(first), None) => {
            if BUNDLED.iter().any(|(name, _)| *name == first) {
                return Err(usage_error(format!(
                    "{first} is a bundled plugin; run: ansi plugins install {first}"
                )));
            }
            Err(usage_error(format!(
                "expected an HTTPS/loopback URL or `-- <command>` after {first:?}\n  Example: ansi plugins add {first} https://mcp.example.com/mcp\n  Example: ansi plugins add {first} -- npx -y @modelcontextprotocol/server-example"
            )))
        }
        (None, _) => Err(usage_error(
            "specify an MCP URL or `-- <command>`\n  Example: ansi plugins add https://mcp.linear.app/mcp\n  Example: ansi plugins add postgres --env DATABASE_URL -- npx -y @modelcontextprotocol/server-postgres",
        )),
    }
}

fn connect_stdio_target(
    args: &AddArgs,
    explicit_name: Option<String>,
    command: Vec<String>,
    static_headers: &BTreeMap<String, String>,
) -> Result<ResolvedAddTarget, CliError> {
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
    let env_pairs: Vec<(String, String)> = args
        .env
        .iter()
        .filter_map(|var| std::env::var(var).ok().map(|v| (var.clone(), v)))
        .collect();
    let discovered = block_on(async {
        let client = McpPluginClient::connect_stdio(&command, &env_pairs, current_dir.as_deref())
            .await
            .map_err(session_backend_error)?;
        inspect_client(client).await.map_err(session_backend_error)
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
    Ok(ResolvedAddTarget {
        mcp_spec: McpSpec::Stdio(StdioMcpSpec {
            command,
            env: args.env.clone(),
            cwd: cwd_mode,
        }),
        auth_spec: auth_spec_none(),
        provisional_name: fallback_name,
        pending_token: None,
        pending_oauth: None,
        discovered,
    })
}

fn connect_http_bearer(
    url: &str,
    auth_env: Option<&str>,
    provided_token: Option<String>,
    header_pairs: &[(String, String)],
    prompt: &str,
) -> Result<HttpConnectOutcome, CliError> {
    let (secret, save_secret) = resolve_or_prompt_secret(auth_env, provided_token, prompt)?;
    let discovered = block_on(async {
        let client = McpPluginClient::connect(url, &secret, header_pairs)
            .await
            .map_err(session_backend_error)?;
        inspect_client(client).await.map_err(session_backend_error)
    })?;
    Ok(HttpConnectOutcome {
        auth_spec: auth_spec_bearer(auth_env.map(str::to_owned)),
        pending_token: save_secret,
        pending_oauth: None,
        discovered,
    })
}

fn connect_http_target(
    args: &AddArgs,
    url: &str,
    header_pairs: &[(String, String)],
    provided_token: Option<String>,
    explicit_oauth_client: Option<&OAuthClientSpec>,
    store: &CredentialStore,
) -> Result<HttpConnectOutcome, CliError> {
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

    match effective_auth {
        AddAuthMode::None => {
            let discovered = block_on(async {
                let client = McpPluginClient::connect_unauthenticated(url, header_pairs)
                    .await
                    .map_err(session_backend_error)?;
                inspect_client(client).await.map_err(session_backend_error)
            })?;
            Ok(HttpConnectOutcome {
                auth_spec: auth_spec_none(),
                pending_token: None,
                pending_oauth: None,
                discovered,
            })
        }
        AddAuthMode::Bearer => connect_http_bearer(
            url,
            args.auth_env.as_deref(),
            provided_token,
            header_pairs,
            "Bearer token: ",
        ),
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
            let mut all_headers = header_pairs.to_vec();
            all_headers.push((
                header_name.clone(),
                format!("{}{secret}", prefix.as_deref().unwrap_or("")),
            ));
            let discovered = block_on(async {
                let client = McpPluginClient::connect_unauthenticated(url, &all_headers)
                    .await
                    .map_err(session_backend_error)?;
                inspect_client(client).await.map_err(session_backend_error)
            })?;
            Ok(HttpConnectOutcome {
                auth_spec: auth_spec_header(header_name, prefix, args.auth_env.clone()),
                pending_token: save_secret,
                pending_oauth: None,
                discovered,
            })
        }
        AddAuthMode::Oauth2 => run_add_oauth(
            url,
            &args.scopes,
            explicit_oauth_client,
            header_pairs,
            store,
        ),
        AddAuthMode::Auto => {
            // 1. Try unauthenticated connection first (zero friction for local dev servers).
            let unauth = block_on(async {
                let res: Result<DiscoveredServer, McpError> = async {
                    let client =
                        McpPluginClient::connect_unauthenticated(url, header_pairs).await?;
                    inspect_client(client).await
                }
                .await;
                Ok::<_, CliError>(res)
            })?;
            match unauth {
                Ok(discovered) => Ok(HttpConnectOutcome {
                    auth_spec: auth_spec_none(),
                    pending_token: None,
                    pending_oauth: None,
                    discovered,
                }),
                Err(err) if err.code == ErrorCode::AuthenticationRequired => {
                    // 2. Check if the server advertises MCP OAuth discovery metadata.
                    let has_oauth =
                        block_on(async { Ok::<_, CliError>(discover(url).await.is_ok()) })?;
                    if has_oauth {
                        run_add_oauth(
                            url,
                            &args.scopes,
                            explicit_oauth_client,
                            header_pairs,
                            store,
                        )
                    } else {
                        // 3. Fall back to Bearer token (prompted with masked input on TTY).
                        connect_http_bearer(
                            url,
                            args.auth_env.as_deref(),
                            provided_token,
                            header_pairs,
                            &format!("Server requires authentication. Bearer token for {url}: "),
                        )
                    }
                }
                Err(other) => Err(session_backend_error(other)),
            }
        }
    }
}

fn select_add_tools(
    args: &AddArgs,
    plugin_name: &PluginName,
    descriptors: &[McpToolDescriptor],
) -> Result<Option<BTreeMap<String, Permission>>, CliError> {
    let mut items = build_picker_items(descriptors, &BTreeMap::new(), true);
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
        let title = format!("Configure tools for {plugin_name}");
        if !run_tool_picker(&title, &mut items, true)? {
            return Ok(None);
        }
    }

    let mut tools = BTreeMap::new();
    for item in items {
        if item.enabled && !item.stale {
            tools.insert(item.name, item.permission);
        }
    }
    if tools.is_empty() {
        return Err(usage_error(
            "no tools selected; pass --all or --allow TOOL[:PERM] to select tools",
        ));
    }
    Ok(Some(tools))
}

pub(super) fn run_add(args: AddArgs) -> Result<u8, CliError> {
    let store = credentials()?;
    let mode = parse_add_target(&args)?;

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

    let resolved = match mode {
        TargetMode::Stdio {
            explicit_name,
            command,
        } => connect_stdio_target(&args, explicit_name, command, &static_headers)?,
        TargetMode::Http { explicit_name, url } => {
            let outcome = connect_http_target(
                &args,
                &url,
                &header_pairs,
                provided_token,
                explicit_oauth_client.as_ref(),
                &store,
            )?;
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

    let Some(tools) = select_add_tools(&args, &plugin_name, &descriptors)? else {
        println!("cancelled");
        return Ok(0);
    };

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
    let _ = save_tool_cache(plugin_name.as_str(), &descriptors);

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
        inspect_client(client).await.map_err(session_backend_error)
    })?;

    Ok(HttpConnectOutcome {
        auth_spec: auth_spec_oauth(scopes.to_vec(), client_spec.cloned()),
        pending_token: None,
        pending_oauth,
        discovered,
    })
}
