//! `ansi plugins list` and `ansi plugins show`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::time::Duration;

use ansi_plugin::{AuthKind, AuthSpec, McpSpec};

use super::super::{CliError, OutputFormat, block_on, session_backend_error};
use super::inventory::{
    AuthSummary, available_plugin_inventory, credentials, inspect_auth_status, installed,
    invalid_plugin_fix_hint, key_of, plugin_scope, plugin_scope_for_dir, static_token_env_set,
};
use super::{ShowArgs, cache, live};
use ansi_frontend::McpToolDescriptor;
use ansi_frontend::plugins::{CredentialStore, InstalledPlugin, ProviderKey};

struct ListEntry {
    sort_key: String,
    json: serde_json::Value,
    name_col: String,
    auth_col: String,
    tools_col: String,
    description_col: String,
}

pub(super) fn list(format: OutputFormat) -> Result<u8, CliError> {
    let inventory = available_plugin_inventory()?;
    let store = credentials()?;
    let total = inventory.plugins.len() + inventory.invalid.len();
    let mut entries: Vec<ListEntry> = Vec::with_capacity(total);

    for plugin in &inventory.plugins {
        let key = key_of(&plugin.manifest);
        let accounts = match &key {
            Some(key) => store.accounts(key).map_err(session_backend_error)?,
            None => Vec::new(),
        };
        let default = match &key {
            Some(key) => store
                .default_account(key)
                .map_err(session_backend_error)?
                .filter(|account| accounts.iter().any(|known| known == account)),
            None => None,
        };
        let auth_kind = plugin.manifest.auth.as_ref().map(AuthSpec::kind);
        let token_configured = matches!(auth_kind, Some(AuthKind::Bearer | AuthKind::Header))
            && (plugin
                .manifest
                .auth
                .as_ref()
                .and_then(static_token_env_set)
                .is_some()
                || store
                    .read_token(plugin.manifest.name.as_str())
                    .map_err(session_backend_error)?
                    .is_some());
        let token_env = plugin
            .manifest
            .auth
            .as_ref()
            .and_then(static_token_env_set)
            .map(str::to_owned);
        let transport = plugin.manifest.mcp.as_ref().map(|m| match m {
            McpSpec::Http(_) => "http",
            McpSpec::Stdio(_) => "stdio",
        });
        let scope = plugin_scope(plugin);
        let auth_summary = inspect_auth_status(plugin, scope, &store);
        let webhook_configured = plugin.manifest.webhook.is_some()
            && store
                .read_webhook_secret(plugin.manifest.name.as_str())
                .map_err(session_backend_error)?
                .is_some();
        let display_name = if scope == "project" {
            format!("{} [project]", plugin.manifest.name)
        } else {
            plugin.manifest.name.as_str().to_owned()
        };
        let tools_col = if plugin.manifest.mcp.is_some() {
            plugin.manifest.tools.len().to_string()
        } else {
            "-".to_owned()
        };
        let row_json = serde_json::json!({
            "name": plugin.manifest.name.as_str(),
            "version": plugin.manifest.version,
            "description": plugin.manifest.description,
            "scope": scope,
            "transport": transport,
            "auth": auth_kind,
            "auth_status": auth_summary.code,
            "auth_ok": auth_summary.ok,
            "auth_label": auth_summary.label,
            "tools_count": plugin.manifest.tools.len(),
            "provider": key.as_ref().map(ProviderKey::as_str),
            "accounts": accounts,
            "default_account": default,
            "token_configured": matches!(auth_kind, Some(AuthKind::Bearer | AuthKind::Header)).then_some(token_configured),
            "token_env": token_env,
            "hooks": plugin.manifest.hooks,
            "webhook": plugin.manifest.webhook.as_ref().map(|w| serde_json::json!({
                "path": format!("/hooks/{}", plugin.manifest.name),
                "event": w.event,
                "secret_configured": webhook_configured,
            })),
            "listener": plugin.manifest.listener.as_ref().map(|l| serde_json::json!({
                "command": l.command,
                "http": l.http,
            })),
        });
        entries.push(ListEntry {
            sort_key: plugin.manifest.name.as_str().to_owned(),
            json: row_json,
            name_col: display_name,
            auth_col: auth_summary.label,
            tools_col,
            description_col: plugin.manifest.description.clone(),
        });
    }

    let mut invalid_fixes: Vec<(String, String)> = Vec::with_capacity(inventory.invalid.len());
    for invalid in &inventory.invalid {
        let scope = plugin_scope_for_dir(&invalid.directory);
        let fix = invalid_plugin_fix_hint(invalid, scope);
        let display_name = if scope == "project" {
            format!("{} [project]", invalid.name)
        } else {
            invalid.name.clone()
        };
        let desc = cache::first_line(&invalid.error).to_owned();
        let row_json = serde_json::json!({
            "name": invalid.name,
            "scope": scope,
            "auth_status": "invalid_manifest",
            "auth_ok": false,
            "auth_label": "invalid manifest",
            "tools_count": 0,
            "error": invalid.error,
            "fix": fix,
            "directory": invalid.directory,
        });
        invalid_fixes.push((invalid.name.clone(), fix));
        entries.push(ListEntry {
            sort_key: invalid.name.clone(),
            json: row_json,
            name_col: display_name,
            auth_col: "invalid manifest".to_owned(),
            tools_col: "-".to_owned(),
            description_col: desc,
        });
    }

    entries.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));

    if format == OutputFormat::Json {
        let rows: Vec<serde_json::Value> = entries.into_iter().map(|entry| entry.json).collect();
        println!("{}", serde_json::Value::Array(rows));
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    if entries.is_empty() {
        writeln!(
            stdout,
            "no plugins installed; try: ansi plugins add <URL> or ansi plugins install <PATH>"
        )?;
        return Ok(0);
    }
    let name_w = entries
        .iter()
        .map(|entry| entry.name_col.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let auth_w = entries
        .iter()
        .map(|entry| entry.auth_col.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let tools_w = entries
        .iter()
        .map(|entry| entry.tools_col.len())
        .max()
        .unwrap_or(5)
        .max(5);
    writeln!(
        stdout,
        "{:<name_w$}  {:<auth_w$}  {:>tools_w$}  DESCRIPTION",
        "NAME", "AUTH", "TOOLS"
    )?;
    for entry in entries {
        writeln!(
            stdout,
            "{:<name_w$}  {:<auth_w$}  {:>tools_w$}  {}",
            entry.name_col,
            entry.auth_col,
            entry.tools_col,
            cache::truncate_text(&entry.description_col, 72)
        )?;
    }
    if !invalid_fixes.is_empty() {
        writeln!(
            stdout,
            "\n{} plugin(s) have invalid manifests (run `ansi plugins doctor` for full details):",
            invalid_fixes.len()
        )?;
        for (name, fix) in invalid_fixes {
            writeln!(stdout, "  {name}: {fix}")?;
        }
    }
    Ok(0)
}

pub(super) fn show(args: &ShowArgs) -> Result<u8, CliError> {
    let format = OutputFormat::from_json_flag(args.json);
    let plugin = installed(&args.name)?;
    let manifest = &plugin.manifest;
    let key = key_of(manifest);
    let store = credentials()?;
    let accounts = match &key {
        Some(key) => store.accounts(key).map_err(session_backend_error)?,
        None => Vec::new(),
    };
    let default = match &key {
        Some(key) => store
            .default_account(key)
            .map_err(session_backend_error)?
            .filter(|account| accounts.iter().any(|known| known == account)),
        None => None,
    };
    let auth_kind = manifest.auth.as_ref().map(AuthSpec::kind);
    let token_stored = matches!(auth_kind, Some(AuthKind::Bearer | AuthKind::Header))
        && store
            .read_token(manifest.name.as_str())
            .map_err(session_backend_error)?
            .is_some();
    let token_env = manifest
        .auth
        .as_ref()
        .and_then(static_token_env_set)
        .map(str::to_owned);
    let scope = plugin_scope(&plugin);
    let auth_summary = inspect_auth_status(&plugin, scope, &store);
    let webhook_configured = manifest.webhook.is_some()
        && store
            .read_webhook_secret(manifest.name.as_str())
            .map_err(session_backend_error)?
            .is_some();

    let (cached, live_tools) =
        load_show_tool_metadata(&plugin, &store, scope, &auth_summary, args)?;

    let live_name_set: Option<BTreeSet<&str>> = live_tools
        .as_ref()
        .map(|list| list.iter().map(|t| t.name.as_str()).collect());
    let live_desc_map: BTreeMap<&str, String> = live_tools
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|t| {
                    (
                        t.name.as_str(),
                        cache::first_line(t.description.as_deref().unwrap_or("")).to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let mut tools = Vec::new();
    let mut enabled_rows: Vec<(&str, &str, String, bool)> = Vec::new();
    let mut any_description = false;
    for (tool, permission) in &manifest.tools {
        let is_missing = live_name_set
            .as_ref()
            .is_some_and(|set| !set.contains(tool.as_str()));
        let description = live_desc_map
            .get(tool.as_str())
            .cloned()
            .or_else(|| {
                cached
                    .tools
                    .get(tool.as_str())
                    .map(|entry| cache::first_line(&entry.description).to_owned())
            })
            .filter(|d| !d.is_empty());
        if description.is_some() {
            any_description = true;
        }
        let status = if is_missing { "missing" } else { "enabled" };
        tools.push(serde_json::json!({
            "tool": tool,
            "permission": permission,
            "description": description,
            "status": status,
        }));
        enabled_rows.push((
            tool.as_str(),
            permission.name(),
            description.unwrap_or_default(),
            is_missing,
        ));
    }

    let mut available_json = Vec::new();
    let mut available_rows: Vec<(String, &'static str, String)> = Vec::new();
    if args.all
        && let Some(remote) = &live_tools
    {
        let mut extras: Vec<&McpToolDescriptor> = remote
            .iter()
            .filter(|t| t.name != "help" && !manifest.tools.contains_key(t.name.as_str()))
            .collect();
        extras.sort_by(|a, b| a.name.cmp(&b.name));
        for tool in extras {
            let suggested =
                cache::suggest_permission(&tool.name, tool.read_only_hint, tool.destructive_hint);
            let desc = cache::first_line(tool.description.as_deref().unwrap_or("")).to_owned();
            available_json.push(serde_json::json!({
                "tool": tool.name,
                "suggested_permission": suggested,
                "description": (!desc.is_empty()).then_some(desc.as_str()),
            }));
            available_rows.push((tool.name.clone(), suggested.name(), desc));
        }
    }

    let mcp_json = manifest.mcp.as_ref().map(|m| match m {
        McpSpec::Http(url) => serde_json::Value::String(url.clone()),
        McpSpec::Stdio(stdio) => serde_json::json!({
            "command": stdio.command,
            "env": stdio.env,
            "cwd": stdio.cwd,
        }),
    });
    if format == OutputFormat::Json {
        let mut doc = serde_json::json!({
            "name": manifest.name.as_str(),
            "version": manifest.version,
            "description": manifest.description,
            "scope": scope,
            "mcp": mcp_json,
            "auth": auth_kind,
            "auth_status": auth_summary.code,
            "auth_ok": auth_summary.ok,
            "auth_label": auth_summary.label,
            "headers": manifest.headers.keys().collect::<Vec<_>>(),
            "provider": key.as_ref().map(ProviderKey::as_str),
            "scopes": manifest.auth.as_ref().map(AuthSpec::scopes).unwrap_or(&[]),
            "help": plugin.help_path(),
            "tools": tools,
            "accounts": accounts,
            "default_account": default,
            "token_configured": matches!(auth_kind, Some(AuthKind::Bearer | AuthKind::Header)).then_some(token_stored || token_env.is_some()),
            "hooks": manifest.hooks,
            "policy": manifest.policy,
            "webhook": manifest.webhook.as_ref().map(|w| serde_json::json!({
                "path": format!("/hooks/{}", manifest.name),
                "event": w.event,
                "idempotency": w.idempotency,
                "secret_configured": webhook_configured,
            })),
            "listener": manifest.listener.as_ref().map(|l| serde_json::json!({
                "command": l.command,
                "http": l.http,
                "env": l.env,
            })),
        });
        if args.all {
            doc["available_tools"] = serde_json::Value::Array(available_json);
        }
        println!("{doc}");
        return Ok(0);
    }

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}  {}", manifest.name, manifest.description)?;
    writeln!(stdout, "version   {}", manifest.version)?;
    writeln!(stdout, "scope     {scope}")?;
    writeln!(stdout, "status    {}", auth_summary.label)?;
    match &manifest.mcp {
        Some(McpSpec::Http(mcp_url)) => writeln!(stdout, "mcp       {mcp_url}")?,
        Some(McpSpec::Stdio(stdio)) => {
            writeln!(stdout, "mcp       stdio: {}", stdio.command.join(" "))?;
            if !stdio.env.is_empty() {
                writeln!(stdout, "env       {}", stdio.env.join(", "))?;
            }
        }
        None => {}
    }
    if !manifest.headers.is_empty() {
        let names: Vec<&str> = manifest.headers.keys().map(String::as_str).collect();
        writeln!(stdout, "headers   {}", names.join(", "))?;
    }
    if let Some(key) = &key {
        writeln!(stdout, "provider  {key}")?;
    }
    if let Some(auth) = &manifest.auth {
        match auth {
            AuthSpec::OAuth2 { scopes, .. } => {
                if !scopes.is_empty() {
                    writeln!(stdout, "scopes    {}", scopes.join(", "))?;
                }
            }
            AuthSpec::None => writeln!(stdout, "auth      none")?,
            AuthSpec::Bearer { .. } | AuthSpec::Header { .. } => {
                let kind_desc = match auth {
                    AuthSpec::Header { header, .. } => format!("header ({header})"),
                    _ => "bearer".to_owned(),
                };
                let state = if let Some(env_name) = &token_env {
                    format!("env ${env_name}")
                } else if token_stored {
                    "stored".to_owned()
                } else {
                    format!("not set; run: ansi plugins connect {}", manifest.name)
                };
                writeln!(stdout, "auth      {kind_desc} ({state})")?;
            }
        }
    }
    writeln!(stdout, "directory {}", plugin.directory.display())?;
    if key.is_some() {
        match accounts.as_slice() {
            [] => writeln!(
                stdout,
                "accounts  none; run: ansi plugins connect {}",
                manifest.name
            )?,
            several => {
                let rendered: Vec<String> = several
                    .iter()
                    .map(|account| {
                        if default.as_deref() == Some(account.as_str()) {
                            format!("{account} (default)")
                        } else {
                            account.clone()
                        }
                    })
                    .collect();
                writeln!(stdout, "accounts  {}", rendered.join(", "))?;
            }
        }
    }
    if let Some(hooks) = &manifest.hooks {
        for (phase, command) in [
            ("before-call", &hooks.before_call),
            ("after-call", &hooks.after_call),
        ] {
            if let Some(command) = command {
                writeln!(stdout, "hooks     {phase} {command:?}")?;
            }
        }
        if !hooks.env.is_empty() {
            writeln!(stdout, "hooks     env {}", hooks.env.join(", "))?;
        }
    }
    if let Some(policy) = &manifest.policy {
        writeln!(stdout, "policy    {policy}")?;
    }
    if let Some(webhook) = &manifest.webhook {
        writeln!(
            stdout,
            "webhook   POST /hooks/{} -> {} (secret: {})",
            manifest.name,
            webhook.event,
            if webhook_configured {
                "configured"
            } else {
                "not set"
            }
        )?;
    }
    if let Some(listener) = &manifest.listener {
        writeln!(
            stdout,
            "listener  {} (http proxy: {})",
            listener.command.join(" "),
            if listener.http {
                format!("/hooks/{}/*", manifest.name)
            } else {
                "off".to_owned()
            }
        )?;
    }
    if !enabled_rows.is_empty() {
        writeln!(
            stdout,
            "\ntools ({} enabled, mounted at /tools/{}/)",
            enabled_rows.len(),
            manifest.name
        )?;
        let rows: Vec<(&str, &str, String)> = enabled_rows
            .iter()
            .map(|(tool, perm, desc, is_missing)| {
                let rendered_desc = if *is_missing {
                    format!(
                        "[missing on server — run `ansi plugins configure {} --prune`]",
                        manifest.name
                    )
                } else {
                    desc.clone()
                };
                (*tool, *perm, rendered_desc)
            })
            .collect();
        write_tools_table(&mut stdout, "PERMISSION", &rows)?;
        if !any_description && !args.all && !args.refresh && manifest.mcp.is_some() {
            writeln!(
                stdout,
                "  (connect or run `ansi plugins show {} --refresh` to fetch tool descriptions)",
                manifest.name
            )?;
        }
    }
    if args.all {
        if available_rows.is_empty() {
            writeln!(stdout, "\navailable (all remote tools are already enabled)")?;
        } else {
            writeln!(
                stdout,
                "\navailable ({} disabled on this plugin)",
                available_rows.len()
            )?;
            let rows: Vec<(&str, &str, String)> = available_rows
                .iter()
                .map(|(tool, suggested, desc)| (tool.as_str(), *suggested, desc.clone()))
                .collect();
            write_tools_table(&mut stdout, "SUGGESTED", &rows)?;
            writeln!(
                stdout,
                "\nRun `ansi plugins configure {}` to enable tools or adjust permissions.",
                manifest.name
            )?;
        }
    }
    Ok(0)
}

fn load_show_tool_metadata(
    plugin: &InstalledPlugin,
    store: &CredentialStore,
    scope: &str,
    auth_summary: &AuthSummary,
    args: &ShowArgs,
) -> Result<(cache::PluginToolCache, Option<Vec<McpToolDescriptor>>), CliError> {
    let manifest = &plugin.manifest;
    let mut cached = cache::load_tool_cache(manifest.name.as_str());
    if manifest.mcp.is_none() {
        return Ok((cached, None));
    }
    let workspace = std::env::current_dir().ok();
    let trusted = scope == "global";
    if args.all || args.refresh {
        let fetched = block_on(async {
            live::fetch_live_descriptors(plugin, workspace.as_deref(), store, trusted)
                .await
                .map_err(|error| {
                    session_backend_error(format!(
                        "cannot inspect live tools for {}: {error}",
                        manifest.name
                    ))
                })
        })?;
        cached = cache::save_tool_cache(manifest.name.as_str(), &fetched);
        return Ok((cached, Some(fetched)));
    }
    let missing_any_cached = manifest
        .tools
        .keys()
        .any(|tool| !cached.tools.contains_key(tool.as_str()));
    if auth_summary.ok && missing_any_cached {
        let fetched = block_on(async {
            Ok::<_, CliError>(
                live::fetch_live_descriptors_timeout(
                    plugin,
                    workspace.as_deref(),
                    store,
                    trusted,
                    Duration::from_secs(2),
                )
                .await
                .ok(),
            )
        })?;
        if let Some(fetched) = fetched {
            cached = cache::save_tool_cache(manifest.name.as_str(), &fetched);
        }
    }
    Ok((cached, None))
}

fn write_tools_table(
    stdout: &mut impl io::Write,
    perm_header: &str,
    rows: &[(&str, &str, String)],
) -> io::Result<()> {
    let tool_w = rows
        .iter()
        .map(|(tool, _, _)| tool.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let perm_w = rows
        .iter()
        .map(|(_, perm, _)| perm.len())
        .max()
        .unwrap_or(perm_header.len())
        .max(perm_header.len());
    writeln!(
        stdout,
        "  {:<tool_w$}  {:<perm_w$}  DESCRIPTION",
        "TOOL", perm_header
    )?;
    for (tool, perm, desc) in rows {
        let rendered_desc = if desc.is_empty() {
            "-".to_owned()
        } else {
            cache::truncate_text(desc, 84)
        };
        writeln!(
            stdout,
            "  {:<tool_w$}  {:<perm_w$}  {}",
            tool, perm, rendered_desc
        )?;
    }
    Ok(())
}
