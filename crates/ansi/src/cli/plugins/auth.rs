//! `ansi plugins connect`, `disconnect`, `accounts`, and `default`.

use std::collections::BTreeSet;
use std::io::{self, Read as _, Write as _};
use std::time::Duration;

use ansi_plugin::{AuthSpec, IdentitySpec, OAuthClientSpec, OAuthProvider};

use super::super::{CliError, OutputFormat, block_on, session_backend_error, usage_error};
use super::inventory::{
    access_summary, available_plugin_inventory, credentials, installed, key_of, plugin_scope,
    resolve_provider_key, static_token_env_set,
};
use super::{cache, live, picker};
use ansi_frontend::McpPluginClient;
use ansi_frontend::plugins::authorize::{Authorized, GOOGLE_IDENTITY_SCOPES};
use ansi_frontend::plugins::{
    CredentialStore, InstalledPlugin, ProviderKey, Registration, StoredCredential, authorize,
    google_identity, google_registration, open_in_browser,
};

/// Connects an account, stores a static API token, configures a webhook secret, or any combination.
pub(super) fn connect(
    name: &str,
    account: Option<&str>,
    token: Option<&str>,
    token_stdin: bool,
    webhook_secret: Option<&str>,
    set_default: bool,
) -> Result<u8, CliError> {
    let plugin = installed(name)?;
    let manifest = &plugin.manifest;
    let store = credentials()?;

    if let Some(secret) = webhook_secret {
        if manifest.webhook.is_none() {
            return Err(usage_error(format!(
                "{} does not declare a webhook",
                manifest.name
            )));
        }
        if secret.trim().is_empty() {
            return Err(usage_error("--webhook-secret must not be empty"));
        }
        store
            .write_webhook_secret(manifest.name.as_str(), secret)
            .map_err(session_backend_error)?;
        println!(
            "✓ Saved webhook secret for {} (POST /hooks/{})",
            manifest.name, manifest.name
        );
        if matches!(manifest.auth, None | Some(AuthSpec::None)) {
            return Ok(0);
        }
    }

    let provided_token = if token_stdin {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        Some(buf)
    } else {
        token.map(str::to_owned)
    };

    if let Some(auth) = &manifest.auth
        && matches!(auth, AuthSpec::Bearer { .. } | AuthSpec::Header { .. })
    {
        if let Some(secret) = provided_token {
            let trimmed = secret.trim();
            if trimmed.is_empty() {
                return Err(usage_error("token must not be empty"));
            }
            store
                .write_token(manifest.name.as_str(), trimmed)
                .map_err(session_backend_error)?;
            println!("✓ Saved token for {}", manifest.name);
            if let Some((tool, _)) = manifest.tools.iter().next() {
                println!("  Try in ansi: /tools/{}/{} --help", manifest.name, tool);
            }
            return Ok(0);
        }
        if let Some(env_name) = static_token_env_set(auth) {
            println!("✓ {} is configured via ${env_name}", manifest.name);
            return Ok(0);
        }
        if picker::is_interactive_tty() {
            let label = match auth {
                AuthSpec::Header { header, .. } => {
                    format!("API key for {} ({header}): ", manifest.name)
                }
                _ => format!("Bearer token for {}: ", manifest.name),
            };
            let secret = picker::read_secret_prompt(&label)?;
            store
                .write_token(manifest.name.as_str(), &secret)
                .map_err(session_backend_error)?;
            println!("✓ Saved token for {}", manifest.name);
            if let Some((tool, _)) = manifest.tools.iter().next() {
                println!("  Try in ansi: /tools/{}/{} --help", manifest.name, tool);
            }
            return Ok(0);
        }
        return Err(usage_error(format!(
            "{} requires a token; pass --token <TOKEN> or --token-stdin",
            manifest.name
        )));
    }

    if provided_token.is_some() {
        return Err(usage_error(format!(
            "{} does not use bearer or header token auth",
            manifest.name
        )));
    }

    let (
        Some(mcp_url),
        Some(AuthSpec::OAuth2 {
            provider,
            scopes: declared_scopes,
            identity: identity_spec,
            client: client_spec,
        }),
        Some(key),
    ) = (manifest.mcp_url(), &manifest.auth, key_of(manifest))
    else {
        if let Some(stdio) = manifest.stdio_mcp() {
            println!(
                "✓ {} runs locally over stdio (no login required)",
                manifest.name
            );
            if !stdio.env.is_empty() {
                let status: Vec<String> = stdio
                    .env
                    .iter()
                    .map(|var| {
                        let present = std::env::var_os(var).is_some_and(|v| !v.is_empty());
                        format!("{var} ({})", if present { "set" } else { "unset" })
                    })
                    .collect();
                println!("  Env: {}", status.join(", "));
            }
            return Ok(0);
        }
        if let Some(webhook) = &manifest.webhook {
            let needs_secret = !matches!(webhook.verify, ansi_plugin::WebhookVerify::None);
            if needs_secret {
                let existing = store
                    .read_webhook_secret(manifest.name.as_str())
                    .map_err(session_backend_error)?;
                let secret = match existing {
                    Some(secret) => secret,
                    None => {
                        let generated = format!(
                            "{}{}",
                            uuid::Uuid::new_v4().simple(),
                            uuid::Uuid::new_v4().simple()
                        );
                        store
                            .write_webhook_secret(manifest.name.as_str(), &generated)
                            .map_err(session_backend_error)?;
                        generated
                    }
                };
                println!(
                    "✓ Webhook {} ready at POST /hooks/{}",
                    manifest.name, manifest.name
                );
                println!("  Secret: {secret}");
            } else {
                println!(
                    "✓ Webhook {} ready at POST /hooks/{}",
                    manifest.name, manifest.name
                );
            }
        } else {
            println!("{} requires no authentication", manifest.name);
        }
        return Ok(0);
    };

    let provider = *provider;
    let target = target_account(&key, &store, account)?;
    let existing = match &target {
        Some(account) => store.read(&key, account).map_err(session_backend_error)?,
        None => None,
    };
    let scopes = scopes_to_request(provider, declared_scopes, existing.as_ref());
    let registration = match provider {
        OAuthProvider::Google => Some(google_registration().map_err(session_backend_error)?),
        OAuthProvider::Mcp => match client_spec {
            Some(client_spec) => Some(resolve_static_oauth_client(client_spec)?),
            None => existing.as_ref().map(|record| record.registration.clone()),
        },
    };
    let mut stderr = io::stderr().lock();
    let _written = match provider {
        OAuthProvider::Google => writeln!(
            stderr,
            "{} needs access to your Google account.",
            manifest.name,
        ),
        OAuthProvider::Mcp => writeln!(stderr, "{} needs access to your account.", manifest.name),
    };
    let (authorized, identity) = block_on(async {
        let authorized = authorize(
            provider,
            mcp_url,
            registration.as_ref(),
            &scopes,
            &open_in_browser,
            &mut stderr,
        )
        .await
        .map_err(session_backend_error)?;
        let identity = learn_identity(
            manifest,
            mcp_url,
            provider,
            identity_spec.as_ref(),
            &authorized,
        )
        .await?;
        Ok((authorized, identity))
    })?;
    if let Some(expected) = &target
        && expected != &identity
    {
        return Err(session_backend_error(format!(
            "you authorized {identity}, not {expected}; nothing was saved"
        )));
    }
    let record = StoredCredential {
        account: identity.clone(),
        provider,
        server: mcp_url.to_owned(),
        registration: authorized.registration,
        credentials: serde_json::to_value(&authorized.credentials)
            .map_err(session_backend_error)?,
    };
    store.write(&key, &record).map_err(session_backend_error)?;
    if set_default {
        store
            .set_default_account(&key, &identity)
            .map_err(session_backend_error)?;
    }
    report_connection(&plugin, &key, &identity, &store, set_default)
}

pub(super) fn resolve_static_oauth_client(
    spec: &OAuthClientSpec,
) -> Result<Registration, CliError> {
    let client_id = if let Some(id) = &spec.client_id {
        id.clone()
    } else if let Some(env_name) = &spec.client_id_env {
        std::env::var(env_name)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| {
                usage_error(format!(
                    "OAuth client ID environment variable {env_name} is not set"
                ))
            })?
    } else {
        return Err(usage_error("manifest auth client has no client_id"));
    };
    let client_secret = match &spec.client_secret_env {
        Some(env_name) => {
            let value = std::env::var(env_name)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    usage_error(format!(
                        "OAuth client secret environment variable {env_name} is not set"
                    ))
                })?;
            Some(value)
        }
        None => None,
    };
    Ok(Registration {
        client_id,
        client_secret,
    })
}

/// Which account the flow must end up with: the named one, the only one,
/// the default one, or none yet.
fn target_account(
    key: &ProviderKey,
    store: &CredentialStore,
    account: Option<&str>,
) -> Result<Option<String>, CliError> {
    let connected = store.accounts(key).map_err(session_backend_error)?;
    match (account, connected.as_slice()) {
        (Some(named), _) => Ok(Some(named.to_owned())),
        (None, []) => Ok(None),
        (None, [only]) => Ok(Some(only.clone())),
        (None, several) => {
            if let Some(default) = store.default_account(key).map_err(session_backend_error)?
                && several.iter().any(|known| known == &default)
            {
                return Ok(Some(default));
            }
            Err(usage_error(format!(
                "{key} has several accounts; pass --account with one of: {}",
                several.join(", ")
            )))
        }
    }
}

/// The plugin's scopes plus everything the account already granted, since
/// Google's installed-app flow has no incremental consent, plus the
/// identity scopes Google needs to name the account.
fn scopes_to_request(
    provider: OAuthProvider,
    declared_scopes: &[String],
    existing: Option<&StoredCredential>,
) -> Vec<String> {
    let mut scopes = declared_scopes.to_vec();
    if let Some(record) = existing {
        for scope in record.granted_scopes() {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
    }
    match provider {
        OAuthProvider::Google => {
            for scope in GOOGLE_IDENTITY_SCOPES {
                if !scopes.iter().any(|granted| granted == scope) {
                    scopes.push((*scope).to_owned());
                }
            }
        }
        OAuthProvider::Mcp => {}
    }
    scopes
}

/// Asks the provider which account the fresh token belongs to.
async fn learn_identity(
    manifest: &ansi_plugin::PluginManifest,
    mcp_url: &str,
    provider: OAuthProvider,
    identity: Option<&IdentitySpec>,
    authorized: &Authorized,
) -> Result<String, CliError> {
    let Some(bearer) = authorized.access_token() else {
        return Err(session_backend_error("the flow produced no token"));
    };
    match (provider, identity) {
        (OAuthProvider::Google, _) => google_identity(bearer).await.map_err(session_backend_error),
        (OAuthProvider::Mcp, Some(identity)) => {
            let headers: Vec<(String, String)> = manifest
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let client = McpPluginClient::connect(mcp_url, bearer, &headers)
                .await
                .map_err(session_backend_error)?;
            let result = client
                .call_tool(&identity.tool, &serde_json::json!({}))
                .await;
            client.close().await;
            let result = result.map_err(session_backend_error)?;
            match result.get(&identity.field) {
                Some(serde_json::Value::String(account)) => Ok(account.clone()),
                Some(_) | None => Err(session_backend_error(format!(
                    "{} did not name the account: {} has no {} field",
                    manifest.name, identity.tool, identity.field
                ))),
            }
        }
        (OAuthProvider::Mcp, None) => Ok("default".to_owned()),
    }
}

fn report_connection(
    plugin: &InstalledPlugin,
    key: &ProviderKey,
    identity: &str,
    store: &CredentialStore,
    set_default: bool,
) -> Result<u8, CliError> {
    let manifest = &plugin.manifest;
    let connected = store.accounts(key).map_err(session_backend_error)?;
    let mut default = store.default_account(key).map_err(session_backend_error)?;
    if connected.len() > 1 && default.is_none() && picker::is_interactive_tty() {
        let make_default = picker::prompt_yes_no(
            &format!("Set {identity} as the default account for {key}?"),
            true,
        )?;
        if make_default {
            store
                .set_default_account(key, identity)
                .map_err(session_backend_error)?;
            default = Some(identity.to_owned());
        }
    }

    // Best-effort post-OAuth smoke check to warm the tool description cache and detect drift early.
    let smoke = if manifest.mcp.is_some() {
        let workspace = std::env::current_dir().ok();
        let trusted = plugin_scope(plugin) == "global";
        let fetched = block_on(async {
            Ok::<_, CliError>(
                live::fetch_live_descriptors_timeout(
                    plugin,
                    workspace.as_deref(),
                    store,
                    trusted,
                    Duration::from_secs(5),
                )
                .await
                .ok(),
            )
        })
        .ok()
        .flatten();
        fetched.map(|descriptors| {
            let _ = cache::save_tool_cache(manifest.name.as_str(), &descriptors);
            let live_names: BTreeSet<&str> = descriptors.iter().map(|t| t.name.as_str()).collect();
            let missing: Vec<&str> = manifest
                .tools
                .keys()
                .filter(|t| !live_names.contains(t.as_str()))
                .map(String::as_str)
                .collect();
            (descriptors.len(), missing)
        })
    } else {
        None
    };

    let mut stdout = io::stdout().lock();
    if set_default || default.as_deref() == Some(identity) && connected.len() > 1 {
        writeln!(stdout, "✓ Connected {identity} (default)")?;
    } else {
        writeln!(stdout, "✓ Connected {identity}")?;
    }
    writeln!(stdout, "  Access: {}", access_summary(manifest))?;
    if let Some((remote_count, missing)) = smoke {
        writeln!(
            stdout,
            "  Verified: {} of {remote_count} remote tools enabled",
            manifest.tools.len().saturating_sub(missing.len())
        )?;
        if !missing.is_empty() {
            writeln!(
                stdout,
                "  Warning: {} configured tool(s) not found on server: {} (run: ansi plugins configure {} --prune)",
                missing.len(),
                missing.join(", "),
                manifest.name
            )?;
        }
    }
    let mut siblings = Vec::new();
    for other in available_plugin_inventory()?.plugins {
        if other.manifest.name != manifest.name && key_of(&other.manifest).as_ref() == Some(key) {
            siblings.push(other.manifest.name.as_str().to_owned());
        }
    }
    if !siblings.is_empty() {
        writeln!(stdout, "  Shared with: {}", siblings.join(", "))?;
    }
    if connected.len() > 1 && default.is_none() {
        writeln!(
            stdout,
            "  Multiple accounts connected; pick a default: ansi plugins default {} {identity}",
            manifest.name
        )?;
    }
    if let Some((tool, _policies)) = manifest.tools.iter().next() {
        writeln!(
            stdout,
            "  Try in ansi: /tools/{}/{} --help",
            manifest.name, tool
        )?;
    }
    if manifest.webhook.is_some() {
        writeln!(stdout, "  Webhook: POST /hooks/{}", manifest.name)?;
    }
    Ok(0)
}

pub(super) fn disconnect(name: &str, account: Option<&str>) -> Result<u8, CliError> {
    let store = credentials()?;
    if let Ok(plugin) = installed(name)
        && key_of(&plugin.manifest).is_none()
    {
        if plugin
            .manifest
            .auth
            .as_ref()
            .is_some_and(|a| matches!(a, AuthSpec::Bearer { .. } | AuthSpec::Header { .. }))
        {
            if store
                .remove_token(plugin.manifest.name.as_str())
                .map_err(session_backend_error)?
            {
                println!("removed stored token for {}", plugin.manifest.name);
            } else {
                println!("{} has no stored token", plugin.manifest.name);
            }
            return Ok(0);
        }
        if store
            .remove_webhook_secret(plugin.manifest.name.as_str())
            .map_err(session_backend_error)?
        {
            println!("removed webhook secret for {}", plugin.manifest.name);
        } else {
            println!("{} has no connected account", plugin.manifest.name);
        }
        return Ok(0);
    }
    let (key, _label) = resolve_provider_key(name, &store)?;
    let accounts = store.accounts(&key).map_err(session_backend_error)?;
    let account = match (account, accounts.as_slice()) {
        (Some(named), _) => named.to_owned(),
        (None, []) => {
            println!("{key} has no connected account");
            return Ok(0);
        }
        (None, [only]) => only.clone(),
        (None, several) => {
            return Err(usage_error(format!(
                "{key} has several accounts; pass --account with one of: {}",
                several.join(", ")
            )));
        }
    };
    let removed = store
        .remove(&key, &account)
        .map_err(session_backend_error)?;
    if removed {
        println!("disconnected {account} from {key}");
    } else {
        println!("{account} was not connected");
    }
    Ok(0)
}

pub(super) fn accounts(name: &str, format: OutputFormat) -> Result<u8, CliError> {
    let store = credentials()?;
    if let Ok(plugin) = installed(name)
        && key_of(&plugin.manifest).is_none()
    {
        if format == OutputFormat::Json {
            println!("[]");
        } else {
            println!("{} has no OAuth accounts", plugin.manifest.name);
        }
        return Ok(0);
    }
    let (key, label) = resolve_provider_key(name, &store)?;
    let accounts = store.accounts(&key).map_err(session_backend_error)?;
    let default = store
        .default_account(&key)
        .map_err(session_backend_error)?
        .filter(|account| accounts.iter().any(|known| known == account));
    if format == OutputFormat::Json {
        println!("{}", serde_json::json!(accounts));
        return Ok(0);
    }
    if accounts.is_empty() {
        println!("{label} has no connected account; run: ansi plugins connect {label}");
        return Ok(0);
    }
    for account in accounts {
        if default.as_deref() == Some(account.as_str()) {
            println!("{account} (default)");
        } else {
            println!("{account}");
        }
    }
    Ok(0)
}

pub(super) fn default_account(
    name: &str,
    account: Option<&str>,
    clear: bool,
) -> Result<u8, CliError> {
    let store = credentials()?;
    let (key, label) = resolve_provider_key(name, &store)?;
    if clear {
        if store
            .clear_default_account(&key)
            .map_err(session_backend_error)?
        {
            println!("cleared default account for {label} ({key})");
        } else {
            println!("no default account was set for {label} ({key})");
        }
        return Ok(0);
    }
    let accounts = store.accounts(&key).map_err(session_backend_error)?;
    if let Some(target) = account {
        if !accounts.iter().any(|known| known == target) {
            return Err(usage_error(format!(
                "{target} is not connected for {label} ({key}); connected: {}",
                if accounts.is_empty() {
                    "none".to_owned()
                } else {
                    accounts.join(", ")
                }
            )));
        }
        store
            .set_default_account(&key, target)
            .map_err(session_backend_error)?;
        println!("✓ Default account for {label} ({key}): {target}");
        return Ok(0);
    }
    let current = store
        .default_account(&key)
        .map_err(session_backend_error)?
        .filter(|known| accounts.iter().any(|a| a == known));
    match current {
        Some(default) => println!("{default}"),
        None => match accounts.as_slice() {
            [] => println!("{label} ({key}) has no connected account"),
            [only] => println!("{only} (only connected account)"),
            several => println!(
                "no default account set for {label} ({key}); connected: {}",
                several.join(", ")
            ),
        },
    }
    Ok(0)
}
