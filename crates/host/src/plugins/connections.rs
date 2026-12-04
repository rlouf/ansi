//! Shared MCP connection pool and TTL-cached tool catalogues owned by [`super::PluginService`].

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ansi_plugin::{AuthKind, ErrorCode, McpSpec, PluginError, PluginManifest, StdioCwd};

use crate::mcp::McpPluginClient;
use crate::plugins::credentials::ProviderKey;
use crate::plugins::mcp::resolve_static_secret;

use super::Inner;

const TOOL_CACHE_TTL: Duration = Duration::from_secs(300);

struct CachedTools {
    fetched_at: Instant,
    tools: Vec<crate::mcp::client::Tool>,
}

pub(super) struct Connection {
    pub(super) client: McpPluginClient,
    tools: tokio::sync::Mutex<Option<CachedTools>>,
}

impl Connection {
    fn new(client: McpPluginClient) -> Self {
        Self {
            client,
            tools: tokio::sync::Mutex::new(None),
        }
    }

    pub(super) async fn list_tools(
        &self,
        force_refresh: bool,
    ) -> Result<(Vec<crate::mcp::client::Tool>, bool), crate::mcp::McpError> {
        let mut cache = self.tools.lock().await;
        if !force_refresh
            && let Some(cached) = cache.as_ref()
            && cached.fetched_at.elapsed() < TOOL_CACHE_TTL
        {
            return Ok((cached.tools.clone(), true));
        }
        let tools = self.client.protocol_client().list_tools().await?;
        *cache = Some(CachedTools {
            fetched_at: Instant::now(),
            tools: tools.clone(),
        });
        Ok((tools, false))
    }
}

impl Inner {
    pub(super) async fn connection_for_plugin(
        &self,
        manifest: &PluginManifest,
        plugin_dir: &Path,
        workspace: Option<&Path>,
        trusted: bool,
    ) -> Result<(Arc<Connection>, String), PluginError> {
        let (Some(mcp), Some(auth)) = (&manifest.mcp, &manifest.auth) else {
            return Err(PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("plugin {} has no MCP server", manifest.name),
            ));
        };

        let static_headers: Vec<(String, String)> = manifest
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        match mcp {
            McpSpec::Stdio(stdio) => {
                if !trusted {
                    return Err(PluginError::new(
                        ErrorCode::PermissionDenied,
                        format!(
                            "{}: workspace stdio MCP plugins must be installed before running host commands; run: ansi plugins install {}",
                            manifest.name,
                            plugin_dir.display()
                        ),
                    ));
                }
                let cwd = match stdio.cwd {
                    StdioCwd::Workspace => workspace.unwrap_or(plugin_dir),
                    StdioCwd::Plugin => plugin_dir,
                };
                let mut env = Vec::new();
                for name in &stdio.env {
                    if let Ok(value) = std::env::var(name) {
                        env.push((name.clone(), value));
                    }
                }
                let env_fingerprint = ansi_substrate::hash_bytes(
                    env.iter()
                        .map(|(k, v)| format!("{k}={v}\0"))
                        .collect::<String>()
                        .as_bytes(),
                );
                let connection_key = format!(
                    "{}:stdio:{}:{}:{env_fingerprint}",
                    manifest.name,
                    manifest.content_address,
                    cwd.display()
                );
                if let Some(existing) = self.cached_connection(&connection_key).await {
                    return Ok((existing, connection_key));
                }
                let client =
                    McpPluginClient::connect_stdio(&stdio.command, &env, Some(cwd)).await?;
                let conn = self.insert_connection(connection_key.clone(), client).await;
                Ok((conn, connection_key))
            }
            McpSpec::Http(mcp_url) => match auth.kind {
                AuthKind::None => {
                    let connection_key = format!(
                        "{}:http:{mcp_url}:{}:none",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let client =
                        McpPluginClient::connect_unauthenticated(mcp_url, &static_headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
                AuthKind::Bearer => {
                    let token =
                        resolve_static_secret(manifest, auth, self.config.credentials.as_ref())?;
                    let token_hash = ansi_substrate::hash_bytes(token.as_bytes());
                    let connection_key = format!(
                        "{}:bearer:{mcp_url}:{}:{token_hash}",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let client = McpPluginClient::connect(mcp_url, &token, &static_headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
                AuthKind::Header => {
                    let secret =
                        resolve_static_secret(manifest, auth, self.config.credentials.as_ref())?;
                    let header_name = auth.header.as_deref().ok_or_else(|| {
                        PluginError::new(
                            ErrorCode::ConnectorUnavailable,
                            format!("{}: missing auth.header", manifest.name),
                        )
                    })?;
                    let prefix = auth.prefix.as_deref().unwrap_or("");
                    let header_value = format!("{prefix}{secret}");
                    let secret_hash = ansi_substrate::hash_bytes(header_value.as_bytes());
                    let connection_key = format!(
                        "{}:header:{mcp_url}:{}:{secret_hash}",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let mut headers = static_headers;
                    headers.push((header_name.to_owned(), header_value));
                    let client =
                        McpPluginClient::connect_unauthenticated(mcp_url, &headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
                AuthKind::Oauth2 => {
                    let credentials = self.config.credentials.as_ref().ok_or_else(|| {
                        PluginError::new(
                            ErrorCode::AuthenticationRequired,
                            "no credential store; HOME is not set",
                        )
                    })?;
                    let key = ProviderKey::of(auth.provider, mcp_url);
                    let account = credentials.resolve_account(manifest, &key, None)?;
                    let connection_key = format!(
                        "{}:oauth2:{mcp_url}:{}:{account}",
                        manifest.name, manifest.content_address
                    );
                    if let Some(existing) = self.cached_connection(&connection_key).await {
                        return Ok((existing, connection_key));
                    }
                    let manager = credentials
                        .manager(auth.provider, &key, &account, mcp_url)
                        .await?;
                    let client =
                        McpPluginClient::connect_oauth(mcp_url, manager, &static_headers).await?;
                    let conn = self.insert_connection(connection_key.clone(), client).await;
                    Ok((conn, connection_key))
                }
            },
        }
    }

    async fn cached_connection(&self, key: &str) -> Option<Arc<Connection>> {
        let connections = self.connections.lock().await;
        connections.get(key).map(Arc::clone)
    }

    async fn insert_connection(
        &self,
        connection_key: String,
        client: McpPluginClient,
    ) -> Arc<Connection> {
        let created = Arc::new(Connection::new(client));
        let mut connections = self.connections.lock().await;
        if let Some(existing) = connections.get(&connection_key) {
            let existing = Arc::clone(existing);
            drop(connections);
            if let Ok(conn) = Arc::try_unwrap(created) {
                conn.client.close().await;
            }
            return existing;
        }
        connections.insert(connection_key, Arc::clone(&created));
        created
    }

    /// Drops a connection whose server refused it or whose child exited, so
    /// the next call rebuilds it cleanly.
    pub(super) async fn forget_key(&self, connection_key: &str, error: &PluginError) {
        let stale = match error.code {
            ErrorCode::AuthenticationRequired | ErrorCode::ConnectorUnavailable => true,
            ErrorCode::InvalidArguments
            | ErrorCode::PermissionDenied
            | ErrorCode::ApprovalRequired
            | ErrorCode::AuthorizationScopeRequired
            | ErrorCode::AccountAmbiguous
            | ErrorCode::NotFound
            | ErrorCode::RateLimited
            | ErrorCode::InvalidQuery
            | ErrorCode::ToolUnavailable
            | ErrorCode::OutputTruncated => false,
        };
        if !stale {
            return;
        }
        let mut connections = self.connections.lock().await;
        connections.remove(connection_key);
    }
}
