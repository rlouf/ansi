//! Live plugin health checks (`ansi plugins doctor`).

use std::collections::BTreeSet;
use std::io::{self, Write as _};
use std::path::Path;
use std::time::Instant;

use serde_json::json;

use super::super::{CliError, OutputFormat, block_on};
use super::DoctorArgs;
use super::cache::{first_line, save_tool_cache};
use super::inventory::{
    available_plugin_inventory, credentials, inspect_auth_status, invalid_plugin_fix_hint,
    lookup_plugin_or_invalid, plugin_scope, plugin_scope_for_dir,
};
use super::live::connect_live_plugin;
use ansi_frontend::plugins::{CredentialStore, InstalledPlugin};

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
    plugin: InstalledPlugin,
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

    let live_names: BTreeSet<&str> = descriptors.iter().map(|t| t.name.as_str()).collect();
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
