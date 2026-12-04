//! Plugin tool and setting maintenance (`ansi plugins configure`).

use std::collections::{BTreeMap, BTreeSet};

use ansi_plugin::{AuthKind, McpSpec, OAuthProvider, Permission};

use super::super::{CliError, block_on, session_backend_error, usage_error};
use super::ConfigureArgs;
use super::auth::connect;
use super::cache::{save_tool_cache, suggest_permission};
use super::inventory::{credentials, installed, key_of, parse_header_pair, plugin_scope};
use super::live::fetch_live_descriptors;
use super::manifest_io::{ManifestDraft, parse_tool_permission, write_manifest};
use super::picker::{
    ToolPreset, apply_preset, build_picker_items, is_interactive_tty, prompt_yes_no,
    run_tool_picker,
};
use crate::host::McpToolDescriptor;
use crate::host::plugins::discover;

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
            Ok::<_, CliError>(
                fetch_live_descriptors(&plugin, workspace.as_deref(), &store, trusted).await,
            )
        })?;
        match live_result {
            Ok(tools) => {
                let _ = save_tool_cache(manifest.name.as_str(), &tools);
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
            let live_names: BTreeSet<&str> = descriptors.iter().map(|t| t.name.as_str()).collect();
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
                return connect(manifest.name.as_str(), None, None, false, None, false);
            }
        }
        println!(
            "  Run `ansi plugins connect {}` to authorize the updated scopes.",
            manifest.name
        );
    }

    Ok(0)
}
