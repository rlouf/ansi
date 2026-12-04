//! Plugin discovery, scope detection, credential lookup, and offline health checks.

use std::fs;
use std::path::{Path, PathBuf};

use ansi_plugin::{AuthKind, Permission, PluginName, WebhookVerify};

use super::super::{CliError, session_backend_error, usage_error};
use super::BUNDLED;
use crate::host::plugins::{
    CredentialStore, InstalledPlugin, InvalidPlugin, PluginInventory, ProviderKey,
    discover_plugin_inventory, plugins_dir, read_plugin, store::MANIFEST_FILE,
    workspace_plugins_dir,
};

pub(super) fn directory() -> Result<PathBuf, CliError> {
    plugins_dir().ok_or_else(|| usage_error("HOME is not set; plugins live under ~/.ansi/plugins"))
}

pub(super) fn workspace_dir() -> Option<PathBuf> {
    std::env::current_dir()
        .ok()
        .map(|cwd| workspace_plugins_dir(&cwd))
}

pub(super) fn available_plugin_inventory() -> Result<PluginInventory, CliError> {
    let user_dir = directory()?;
    let project_dir = workspace_dir();
    let mut dirs: Vec<&Path> = Vec::new();
    if let Some(dir) = project_dir.as_deref() {
        dirs.push(dir);
    }
    dirs.push(&user_dir);
    discover_plugin_inventory(&dirs).map_err(session_backend_error)
}

pub(super) fn plugin_scope(plugin: &InstalledPlugin) -> &'static str {
    plugin_scope_dir(&plugin.directory, workspace_dir().as_deref())
}

pub(super) fn plugin_scope_for_dir(dir: &Path) -> &'static str {
    plugin_scope_dir(dir, workspace_dir().as_deref())
}

fn plugin_scope_dir(dir: &Path, project_dir: Option<&Path>) -> &'static str {
    if let Some(project_dir) = project_dir {
        let project_root =
            fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
        let plugin_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if plugin_dir.starts_with(&project_root) {
            return "project";
        }
    }
    "global"
}

pub(super) fn invalid_plugin_fix_hint(invalid: &InvalidPlugin, scope: &str) -> String {
    if BUNDLED.iter().any(|(name, _)| *name == invalid.name) {
        return format!("ansi plugins install {}", invalid.name);
    }
    if scope == "project" {
        return format!(
            "fix or remove {}",
            invalid.directory.join(MANIFEST_FILE).display()
        );
    }
    format!(
        "fix {} or run: ansi plugins remove {}",
        invalid.directory.join(MANIFEST_FILE).display(),
        invalid.name
    )
}

pub(super) fn lookup_plugin_or_invalid(
    name: &str,
) -> Result<Result<InstalledPlugin, InvalidPlugin>, CliError> {
    let validated = PluginName::new(name).map_err(|error| usage_error(error.to_string()))?;
    if let Some(project_dir) = workspace_dir() {
        let project_path = project_dir.join(validated.as_str());
        if project_path.join(MANIFEST_FILE).is_file() {
            return Ok(match read_plugin(&project_path) {
                Ok(plugin) => Ok(plugin),
                Err(error) => Err(InvalidPlugin {
                    name: validated.as_str().to_owned(),
                    directory: project_path,
                    error: error.to_string(),
                }),
            });
        }
    }
    let path = directory()?.join(validated.as_str());
    if !path.join(MANIFEST_FILE).is_file() {
        return Err(usage_error(format!(
            "{validated} is not installed; run: ansi plugins install {validated}"
        )));
    }
    Ok(match read_plugin(&path) {
        Ok(plugin) => Ok(plugin),
        Err(error) => Err(InvalidPlugin {
            name: validated.as_str().to_owned(),
            directory: path,
            error: error.to_string(),
        }),
    })
}

pub(super) fn credentials() -> Result<CredentialStore, CliError> {
    CredentialStore::default_location()
        .ok_or_else(|| usage_error("HOME is not set; credentials live under ~/.ansi/credentials"))
}

pub(super) fn installed(name: &str) -> Result<InstalledPlugin, CliError> {
    let name = PluginName::new(name).map_err(|error| usage_error(error.to_string()))?;
    if let Some(project_dir) = workspace_dir() {
        let project_path = project_dir.join(name.as_str());
        if project_path.join(MANIFEST_FILE).is_file() {
            return read_plugin(&project_path).map_err(session_backend_error);
        }
    }
    let path = directory()?.join(name.as_str());
    if !path.join(MANIFEST_FILE).is_file() {
        return Err(usage_error(format!(
            "{name} is not installed; run: ansi plugins install {name}"
        )));
    }
    read_plugin(&path).map_err(session_backend_error)
}

/// Resolves a plugin name or raw credential provider key to its [`ProviderKey`].
pub(super) fn resolve_provider_key(
    name: &str,
    store: &CredentialStore,
) -> Result<(ProviderKey, String), CliError> {
    if let Ok(plugin) = installed(name) {
        return match key_of(&plugin.manifest) {
            Some(key) => Ok((key, plugin.manifest.name.to_string())),
            None => Err(usage_error(format!(
                "{} does not use OAuth accounts",
                plugin.manifest.name
            ))),
        };
    }
    for (bundled_name, manifest_source) in BUNDLED {
        if *bundled_name == name
            && let Ok(manifest) = ansi_plugin::parse_manifest(manifest_source.as_bytes())
            && let Some(key) = key_of(&manifest)
        {
            return Ok((key, (*bundled_name).to_owned()));
        }
    }
    if let Some(candidate) = ProviderKey::parse(name) {
        let providers = store.providers().map_err(session_backend_error)?;
        if providers.contains(&candidate) {
            let label = candidate.to_string();
            return Ok((candidate, label));
        }
    }
    Err(usage_error(format!(
        "{name} is neither an installed plugin nor a connected provider"
    )))
}

pub(super) fn key_of(manifest: &ansi_plugin::PluginManifest) -> Option<ProviderKey> {
    let (Some(mcp_url), Some(auth)) = (manifest.mcp_url(), &manifest.auth) else {
        return None;
    };
    if auth.kind != AuthKind::Oauth2 {
        return None;
    }
    Some(ProviderKey::of(auth.provider, mcp_url))
}

pub(super) fn static_token_env_set(auth: &ansi_plugin::AuthSpec) -> Option<&str> {
    let env_name = auth.env.as_deref()?;
    let value = std::env::var(env_name).ok()?;
    (!value.trim().is_empty()).then_some(env_name)
}

pub(super) fn parse_header_pair(raw: &str) -> Result<(String, String), CliError> {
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

/// Offline auth and readiness status for one installed plugin.
pub(super) struct AuthSummary {
    pub(super) ok: bool,
    pub(super) code: &'static str,
    pub(super) label: String,
    pub(super) fix_hint: Option<String>,
}

pub(super) fn inspect_auth_status(
    plugin: &InstalledPlugin,
    scope: &str,
    store: &CredentialStore,
) -> AuthSummary {
    let manifest = &plugin.manifest;
    let name = manifest.name.as_str();

    if let Some(key) = key_of(manifest) {
        let accounts = store.accounts(&key).unwrap_or_default();
        let default = store
            .default_account(&key)
            .ok()
            .flatten()
            .filter(|account| accounts.iter().any(|known| known == account));
        if accounts.is_empty() {
            return AuthSummary {
                ok: false,
                code: "not_connected",
                label: "not connected".to_owned(),
                fix_hint: Some(format!("ansi plugins connect {name}")),
            };
        }
        let active = if accounts.len() == 1 {
            Some(accounts[0].as_str())
        } else {
            default.as_deref()
        };
        let Some(active) = active else {
            return AuthSummary {
                ok: false,
                code: "ambiguous",
                label: format!("ambiguous ({} accounts, no default)", accounts.len()),
                fix_hint: Some(format!("ansi plugins default {name} <ACCOUNT>")),
            };
        };
        if let Some(auth) = &manifest.auth
            && !auth.scopes.is_empty()
            && let Ok(Some(record)) = store.read(&key, active)
        {
            let granted = record.granted_scopes();
            let missing: Vec<&str> = auth
                .scopes
                .iter()
                .filter(|needed| !granted.contains(*needed))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                return AuthSummary {
                    ok: false,
                    code: "missing_scopes",
                    label: format!("missing scopes ({})", missing.join(", ")),
                    fix_hint: Some(format!("ansi plugins connect {name}")),
                };
            }
        }
        let label = if accounts.len() == 1 {
            format!("connected ({active})")
        } else {
            format!("connected ({active}, +{} more)", accounts.len() - 1)
        };
        return AuthSummary {
            ok: true,
            code: "connected",
            label,
            fix_hint: None,
        };
    }

    if let Some(auth) = &manifest.auth
        && matches!(auth.kind, AuthKind::Bearer | AuthKind::Header)
    {
        if let Some(env_name) = static_token_env_set(auth) {
            return AuthSummary {
                ok: true,
                code: "token_env",
                label: format!("env ${env_name}"),
                fix_hint: None,
            };
        }
        if store.read_token(name).ok().flatten().is_some() {
            return AuthSummary {
                ok: true,
                code: "token_stored",
                label: "token configured".to_owned(),
                fix_hint: None,
            };
        }
        let label = match &auth.env {
            Some(env_name) => format!("token not set (or set ${env_name})"),
            None => "token not set".to_owned(),
        };
        return AuthSummary {
            ok: false,
            code: "token_missing",
            label,
            fix_hint: Some(format!("ansi plugins connect {name}")),
        };
    }

    if let Some(stdio) = manifest.stdio_mcp() {
        if scope == "project" {
            return AuthSummary {
                ok: false,
                code: "stdio_untrusted",
                label: "untrusted stdio (run: plugins install)".to_owned(),
                fix_hint: Some(format!(
                    "ansi plugins install {}",
                    plugin.directory.display()
                )),
            };
        }
        let missing: Vec<&str> = stdio
            .env
            .iter()
            .filter(|var| std::env::var_os(var).is_none_or(|v| v.is_empty()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return AuthSummary {
                ok: false,
                code: "stdio_missing_env",
                label: format!("stdio (unset env: {})", missing.join(", ")),
                fix_hint: Some(format!("export {}=...", missing[0])),
            };
        }
        return AuthSummary {
            ok: true,
            code: "stdio_ready",
            label: "stdio (ready)".to_owned(),
            fix_hint: None,
        };
    }

    if manifest.mcp_url().is_some() {
        return AuthSummary {
            ok: true,
            code: "no_auth",
            label: "no auth".to_owned(),
            fix_hint: None,
        };
    }

    if let Some(webhook) = &manifest.webhook {
        if matches!(webhook.verify, WebhookVerify::None) {
            return AuthSummary {
                ok: true,
                code: "webhook_ready",
                label: format!("webhook /hooks/{name}"),
                fix_hint: None,
            };
        }
        if store.read_webhook_secret(name).ok().flatten().is_some() {
            return AuthSummary {
                ok: true,
                code: "webhook_ready",
                label: format!("webhook /hooks/{name} (secret set)"),
                fix_hint: None,
            };
        }
        return AuthSummary {
            ok: false,
            code: "webhook_secret_missing",
            label: format!("webhook /hooks/{name} (secret not set)"),
            fix_hint: Some(format!("ansi plugins connect {name}")),
        };
    }

    if manifest.listener.is_some() {
        return AuthSummary {
            ok: true,
            code: "listener",
            label: "listener".to_owned(),
            fix_hint: None,
        };
    }

    AuthSummary {
        ok: true,
        code: "none",
        label: "ready".to_owned(),
        fix_hint: None,
    }
}

/// Fast offline plugin health summary for top-level `ansi doctor`.
pub(in crate::cli) fn offline_plugin_checks(
    workspace: &Path,
) -> Vec<(String, &'static str, String)> {
    let project_dir = workspace_plugins_dir(workspace);
    let user_dir = plugins_dir();
    let mut dirs: Vec<&Path> = Vec::new();
    dirs.push(&project_dir);
    if let Some(dir) = user_dir.as_deref() {
        dirs.push(dir);
    }
    let inventory = match discover_plugin_inventory(&dirs) {
        Ok(inventory) => inventory,
        Err(error) => {
            return vec![("plugins".to_owned(), "error", error.to_string())];
        }
    };
    if inventory.is_empty() {
        return vec![(
            "plugins".to_owned(),
            "ok",
            "no plugins installed".to_owned(),
        )];
    }

    let mut invalid_notes = Vec::with_capacity(inventory.invalid.len());
    for bad in &inventory.invalid {
        let scope = plugin_scope_dir(&bad.directory, Some(&project_dir));
        let fix = invalid_plugin_fix_hint(bad, scope);
        invalid_notes.push(format!("{}: invalid manifest (fix: {fix})", bad.name));
    }

    let Some(store) = CredentialStore::default_location() else {
        if !invalid_notes.is_empty() {
            return vec![(
                "plugins".to_owned(),
                "error",
                format!(
                    "{} invalid plugin manifest(s): {}",
                    invalid_notes.len(),
                    invalid_notes.join("; ")
                ),
            )];
        }
        return vec![(
            "plugins".to_owned(),
            "warn",
            format!(
                "{} plugin(s) installed, but HOME is not set for credentials",
                inventory.plugins.len()
            ),
        )];
    };

    let mut ready = 0usize;
    let mut names = Vec::with_capacity(inventory.plugins.len());
    let mut issues = Vec::new();
    for plugin in &inventory.plugins {
        let scope = plugin_scope_dir(&plugin.directory, Some(&project_dir));
        let auth = inspect_auth_status(plugin, scope, &store);
        names.push(plugin.manifest.name.as_str());
        if auth.ok {
            ready += 1;
        } else {
            issues.push(format!("{}: {}", plugin.manifest.name, auth.label));
        }
    }

    let total = inventory.plugins.len() + inventory.invalid.len();
    if !invalid_notes.is_empty() {
        let mut all_issues = invalid_notes;
        all_issues.extend(issues);
        return vec![(
            "plugins".to_owned(),
            "error",
            format!(
                "{ready}/{total} plugin(s) ready ({}; run `ansi plugins doctor` for details)",
                all_issues.join("; ")
            ),
        )];
    }
    if issues.is_empty() {
        vec![(
            "plugins".to_owned(),
            "ok",
            format!("{total} plugin(s) ready ({})", names.join(", ")),
        )]
    } else {
        vec![(
            "plugins".to_owned(),
            "warn",
            format!(
                "{ready}/{total} plugin(s) ready ({}; run `ansi plugins doctor` for details)",
                issues.join("; ")
            ),
        )]
    }
}

/// Returns `(name, description)` for every installed MCP plugin in `workspace`
/// or `~/.ansi/plugins` whose offline credentials are ready to mount under
/// `/tools/<name>/`.
pub(in crate::cli) fn ready_mcp_plugins(workspace: &Path) -> Vec<(String, String)> {
    let project_dir = workspace_plugins_dir(workspace);
    let user_dir = plugins_dir();
    let mut dirs: Vec<&Path> = Vec::new();
    dirs.push(&project_dir);
    if let Some(dir) = user_dir.as_deref() {
        dirs.push(dir);
    }
    let Ok(inventory) = discover_plugin_inventory(&dirs) else {
        return Vec::new();
    };
    let store = CredentialStore::default_location();
    let mut mounted = Vec::new();
    for plugin in inventory.plugins {
        if plugin.manifest.mcp.is_none() {
            continue;
        }
        let scope = plugin_scope_dir(&plugin.directory, Some(&project_dir));
        let ready = match &store {
            Some(store) => inspect_auth_status(&plugin, scope, store).ok,
            None => matches!(
                plugin.manifest.auth.as_ref().map(|auth| auth.kind),
                None | Some(AuthKind::None)
            ),
        };
        if ready {
            mounted.push((
                plugin.manifest.name.as_str().to_owned(),
                plugin.manifest.description,
            ));
        }
    }
    mounted
}

pub(super) fn access_summary(manifest: &ansi_plugin::PluginManifest) -> String {
    let mut classes = Vec::new();
    for &class in manifest.tools.values() {
        if !classes.contains(&class) {
            classes.push(class);
        }
    }
    classes.sort();
    let mut names = Vec::with_capacity(classes.len());
    for class in classes {
        names.push(match class {
            Permission::Read => "read",
            Permission::Write => "write",
            Permission::Sensitive => "send",
            Permission::Destructive => "delete",
        });
    }
    names.join(", ")
}
