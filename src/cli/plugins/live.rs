//! Live MCP client connections for CLI commands (`show`, `add`, `configure`, `doctor`).

use std::path::Path;
use std::time::Instant;

use ansi_plugin::{AuthKind, AuthSpec, ErrorCode, McpSpec, PluginError, PluginManifest, StdioCwd};

use crate::host::McpPluginClient;
use crate::host::plugins::{CredentialStore, InstalledPlugin, ProviderKey};

/// An active live MCP connection established by a CLI command.
pub(super) struct LiveConnection {
    pub(super) client: McpPluginClient,
    pub(super) connect_ms: u128,
}

/// Connects live to an installed or workspace plugin across all supported
/// transport and authentication modes.
pub(super) async fn connect_live_plugin(
    plugin: &InstalledPlugin,
    workspace: Option<&Path>,
    store: &CredentialStore,
    trusted: bool,
) -> Result<LiveConnection, PluginError> {
    let manifest = &plugin.manifest;
    let (Some(mcp), Some(auth)) = (&manifest.mcp, &manifest.auth) else {
        return Err(PluginError::new(
            ErrorCode::ConnectorUnavailable,
            format!("{} has no MCP endpoint", manifest.name),
        ));
    };
    let static_headers: Vec<(String, String)> = manifest
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let started = Instant::now();
    let client = match mcp {
        McpSpec::Stdio(stdio) => {
            if !trusted {
                return Err(PluginError::new(
                    ErrorCode::PermissionDenied,
                    format!(
                        "{}: workspace stdio MCP plugins must be installed before running host commands; run: ansi plugins install {}",
                        manifest.name,
                        plugin.directory.display()
                    ),
                ));
            }
            let cwd = match stdio.cwd {
                StdioCwd::Workspace => workspace.unwrap_or(&plugin.directory),
                StdioCwd::Plugin => &plugin.directory,
            };
            let mut env = Vec::new();
            for var in &stdio.env {
                if let Ok(value) = std::env::var(var) {
                    env.push((var.clone(), value));
                }
            }
            McpPluginClient::connect_stdio(&stdio.command, &env, Some(cwd)).await?
        }
        McpSpec::Http(url) => match auth.kind {
            AuthKind::None => {
                McpPluginClient::connect_unauthenticated(url, &static_headers).await?
            }
            AuthKind::Bearer => {
                let token = resolve_static_secret(manifest, auth, store)?;
                McpPluginClient::connect(url, &token, &static_headers).await?
            }
            AuthKind::Header => {
                let secret = resolve_static_secret(manifest, auth, store)?;
                let header_name = auth.header.as_deref().ok_or_else(|| {
                    PluginError::new(
                        ErrorCode::ConnectorUnavailable,
                        format!("{}: missing auth.header", manifest.name),
                    )
                })?;
                let prefix = auth.prefix.as_deref().unwrap_or("");
                let mut headers = static_headers;
                headers.push((header_name.to_owned(), format!("{prefix}{secret}")));
                McpPluginClient::connect_unauthenticated(url, &headers).await?
            }
            AuthKind::Oauth2 => {
                let key = ProviderKey::of(auth.provider, url);
                let account = store.resolve_account(manifest, &key, None)?;
                let manager = store.manager(auth.provider, &key, &account, url).await?;
                McpPluginClient::connect_oauth(url, manager, &static_headers).await?
            }
        },
    };
    Ok(LiveConnection {
        client,
        connect_ms: started.elapsed().as_millis(),
    })
}

fn resolve_static_secret(
    manifest: &PluginManifest,
    auth: &AuthSpec,
    store: &CredentialStore,
) -> Result<String, PluginError> {
    if let Some(env_name) = &auth.env
        && let Ok(value) = std::env::var(env_name)
    {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(token) = store
        .read_token(manifest.name.as_str())
        .map_err(|error| PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string()))?
    {
        return Ok(token);
    }
    let name = manifest.name.as_str();
    let kind_label = match auth.kind {
        AuthKind::Bearer => "a bearer token",
        AuthKind::Header => "an API key",
        AuthKind::Oauth2 | AuthKind::None => "credentials",
    };
    let hint = match &auth.env {
        Some(env_name) => format!("set {env_name} or run: ansi plugins connect {name}"),
        None => format!("run: ansi plugins connect {name}"),
    };
    Err(PluginError::new(
        ErrorCode::AuthenticationRequired,
        format!("{name} requires {kind_label}; {hint}"),
    ))
}
