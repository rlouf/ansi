//! The backend that reaches a plugin's MCP server and its REST escape hatch.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use ansi_plugin::{ErrorCode, PluginError, PluginManifest, ToolCatalogue, Transport};
use serde_json::Value;

use super::broker::{AccessToken, PluginBackend};
use crate::host::mcp::{McpClient, status_error};

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

/// Talks to each plugin's server over HTTP, one connection per account.
///
/// The broker's threads are synchronous, so the backend owns one runtime
/// for every connection and blocks on it.
pub struct McpBackend {
    runtime: tokio::runtime::Runtime,
    clients: Mutex<BTreeMap<String, McpClient>>,
}

impl Default for McpBackend {
    fn default() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("a tokio runtime can be built");
        McpBackend {
            runtime,
            clients: Mutex::new(BTreeMap::new()),
        }
    }
}

impl McpBackend {
    fn with_client<T>(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
        operation: impl FnOnce(&McpClient) -> Result<T, PluginError>,
    ) -> Result<T, PluginError> {
        let Transport::Http = manifest.server.transport;
        let key = format!("{}:{}", manifest.name, access.account);
        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !clients.contains_key(&key) {
            let client = self.runtime.block_on(McpClient::connect(
                &manifest.server.url,
                &access.secret,
                &access.headers,
            ))?;
            clients.insert(key.clone(), client);
        }
        let Some(client) = clients.get(&key) else {
            return Err(PluginError::new(
                ErrorCode::ConnectorUnavailable,
                "the server connection was lost",
            ));
        };
        let outcome = operation(client);
        if let Err(error) = &outcome {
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
            if stale {
                clients.remove(&key);
            }
        }
        outcome
    }
}

impl PluginBackend for McpBackend {
    fn catalogue(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
    ) -> Result<ToolCatalogue, PluginError> {
        self.with_client(manifest, access, |client| {
            Ok(self.runtime.block_on(client.list_tools())?)
        })
    }

    fn call_tool(
        &self,
        manifest: &PluginManifest,
        access: &AccessToken,
        name: &str,
        input: &Value,
    ) -> Result<Value, PluginError> {
        self.with_client(manifest, access, |client| {
            Ok(self.runtime.block_on(client.call_tool(name, input))?)
        })
    }

    fn http_get(&self, access: &AccessToken, url: &str) -> Result<Value, PluginError> {
        let config = ureq::config::Config::builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .http_status_as_error(false)
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let mut request = agent
            .get(url)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {}", access.secret));
        for (name, value) in &access.headers {
            request = request.header(name, value);
        }
        let mut response = request.call().map_err(|error| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("the request failed: {error}"),
            )
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(status_error(status).into());
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
            .map_err(|error| {
                PluginError::new(
                    ErrorCode::ConnectorUnavailable,
                    format!("the response could not be read: {error}"),
                )
            })?;
        serde_json::from_str(&body).map_err(|error| {
            PluginError::new(
                ErrorCode::ConnectorUnavailable,
                format!("the response is not JSON: {error}"),
            )
        })
    }
}
