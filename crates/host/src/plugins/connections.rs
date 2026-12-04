//! Shared MCP connection pool and TTL-cached tool catalogues owned by [`super::PluginService`].

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ansi_plugin::{ErrorCode, PluginError, PluginManifest};
use ansi_plugin_client::ConnectionPlan;

use crate::mcp::McpPluginClient;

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
        let plan = ConnectionPlan::resolve(
            manifest,
            plugin_dir,
            workspace,
            self.config.credentials.as_ref(),
            trusted,
        )?;
        let connection_key = plan.cache_key(|bytes| ansi_substrate::hash_bytes(bytes).to_string());
        if let Some(existing) = self.cached_connection(&connection_key).await {
            return Ok((existing, connection_key));
        }
        let client = plan.connect().await?;
        let conn = self.insert_connection(connection_key.clone(), client).await;
        Ok((conn, connection_key))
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
