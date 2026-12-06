//! Live MCP client connections for CLI commands (`show`, `configure`, `doctor`, `connect`).

use std::path::Path;
use std::time::{Duration, Instant};

use ansi_plugin::{ErrorCode, PluginError};

use ansi_frontend::plugins::{CredentialStore, InstalledPlugin};
use ansi_frontend::{McpPluginClient, McpToolDescriptor};

/// An active live MCP connection established by a CLI command.
pub(super) struct LiveConnection {
    pub(super) client: McpPluginClient,
    pub(super) connect_ms: u128,
}

/// Connects live to an installed or workspace plugin across all supported
/// transport and authentication modes, recording handshake latency.
pub(super) async fn connect_live_plugin(
    plugin: &InstalledPlugin,
    workspace: Option<&Path>,
    store: &CredentialStore,
    trusted: bool,
) -> Result<LiveConnection, PluginError> {
    let started = Instant::now();
    let client =
        McpPluginClient::connect_installed(plugin, workspace, Some(store), trusted).await?;
    Ok(LiveConnection {
        client,
        connect_ms: started.elapsed().as_millis(),
    })
}

/// Connects live, fetches all remote tool descriptors, and closes cleanly.
pub(super) async fn fetch_live_descriptors(
    plugin: &InstalledPlugin,
    workspace: Option<&Path>,
    store: &CredentialStore,
    trusted: bool,
) -> Result<Vec<McpToolDescriptor>, PluginError> {
    let live = connect_live_plugin(plugin, workspace, store, trusted).await?;
    let descriptors = live.client.list_tool_descriptors().await;
    live.client.close().await;
    descriptors.map_err(PluginError::from)
}

/// Like [`fetch_live_descriptors`], bounded by `timeout` for best-effort CLI calls.
pub(super) async fn fetch_live_descriptors_timeout(
    plugin: &InstalledPlugin,
    workspace: Option<&Path>,
    store: &CredentialStore,
    trusted: bool,
    timeout: Duration,
) -> Result<Vec<McpToolDescriptor>, PluginError> {
    tokio::time::timeout(
        timeout,
        fetch_live_descriptors(plugin, workspace, store, trusted),
    )
    .await
    .map_err(|_| PluginError::new(ErrorCode::ConnectorUnavailable, "timed out"))?
}
