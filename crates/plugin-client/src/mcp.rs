//! Adapts the MCP client to the existing plugin catalogue and result presentation.
//!
//! Protocol consumers should use [`client`] directly to retain complete results.

pub mod client;

use ansi_plugin::{
    AuthKind, AuthSpec, ErrorCode, McpSpec, PluginError, PluginManifest, StdioCwd, ToolCatalogue,
    ToolSpec,
};
use client::model::{CallToolResult, ContentBlock};
use rmcp::transport::auth::{AuthClient, AuthorizationManager};
use rmcp::transport::streamable_http_client::StreamableHttpClient;
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::credentials::{CredentialStore, ProviderKey};
use super::store::InstalledPlugin;

const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(60);

/// Metadata for a single remote MCP tool including its human description and
/// MCP safety annotations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpToolDescriptor {
    /// Wire tool name advertised by the MCP server.
    pub name: String,
    /// Optional human-readable description from `tools/list`.
    pub description: Option<String>,
    /// Optional MCP `readOnlyHint` annotation.
    pub read_only_hint: Option<bool>,
    /// Optional MCP `destructiveHint` annotation.
    pub destructive_hint: Option<bool>,
}

/// Server identity captured during the MCP `initialize` handshake.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpServerMetadata {
    /// Server name from `serverInfo.name`, when non-empty.
    pub name: Option<String>,
    /// Server description or title from `serverInfo`, when non-empty.
    pub description: Option<String>,
}

/// Why an MCP exchange failed, classified for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpError {
    /// The classification a shell exit status is derived from.
    pub code: ErrorCode,
    /// The message shown to the caller; never contains the token.
    pub message: String,
}

impl McpError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        McpError {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.name(), self.message)
    }
}

impl std::error::Error for McpError {}

impl From<McpError> for PluginError {
    fn from(error: McpError) -> Self {
        PluginError::new(error.code, error.message)
    }
}

impl From<client::McpError> for McpError {
    fn from(error: client::McpError) -> Self {
        let client::McpError { code, message } = error;
        let code = match code {
            client::ErrorKind::AuthenticationRequired => ErrorCode::AuthenticationRequired,
            client::ErrorKind::InsufficientScope => ErrorCode::AuthorizationScopeRequired,
            client::ErrorKind::NotFound => ErrorCode::NotFound,
            client::ErrorKind::RateLimited => ErrorCode::RateLimited,
            client::ErrorKind::InvalidArguments => ErrorCode::InvalidArguments,
            client::ErrorKind::Unavailable => ErrorCode::ConnectorUnavailable,
        };
        Self { code, message }
    }
}

/// An MCP connection seen as a plugin: its tools as a [`ToolCatalogue`],
/// its results in the plugin presentation, and its failures as plugin
/// error codes. The protocol client itself is [`client::McpClient`].
#[derive(Debug)]
pub struct McpPluginClient {
    client: Arc<client::McpClient>,
}

impl McpPluginClient {
    /// The protocol client underneath, for a mount that serves complete
    /// results rather than the plugin projection.
    pub fn protocol_client(&self) -> Arc<client::McpClient> {
        Arc::clone(&self.client)
    }

    /// Connects with host-supplied credentials.
    ///
    /// # Errors
    ///
    /// Returns the plugin classification of connection or initialization errors.
    pub async fn connect(
        url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        Ok(Self {
            client: Arc::new(client::McpClient::connect(url, bearer_token, extra_headers).await?),
        })
    }

    /// Connects without an `Authorization` header (for unauthenticated servers
    /// or custom header auth).
    ///
    /// # Errors
    ///
    /// Returns the plugin classification of connection or initialization errors.
    pub async fn connect_unauthenticated(
        url: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        Ok(Self {
            client: Arc::new(client::McpClient::connect_unauthenticated(url, extra_headers).await?),
        })
    }

    /// Connects through a client that supplies its own credentials.
    ///
    /// # Errors
    ///
    /// Returns the plugin classification of connection or initialization errors.
    pub async fn connect_with<C>(
        http: C,
        url: &str,
        extra_headers: &[(String, String)],
    ) -> Result<Self, McpError>
    where
        C: StreamableHttpClient + Send + Sync + 'static,
    {
        Ok(Self {
            client: Arc::new(client::McpClient::connect_with(http, url, extra_headers).await?),
        })
    }

    /// Connects using a host-managed OAuth 2.0 [`AuthorizationManager`].
    ///
    /// # Errors
    ///
    /// Returns the plugin classification of connection or initialization errors.
    pub async fn connect_oauth(
        url: &str,
        manager: AuthorizationManager,
        extra_headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        let http = reqwest::Client::builder()
            .timeout(OAUTH_HTTP_TIMEOUT)
            .build()
            .map_err(|error| McpError::new(ErrorCode::ConnectorUnavailable, error.to_string()))?;
        let authorized = AuthClient::new(http, manager);
        Self::connect_with(authorized, url, extra_headers).await
    }

    /// Connects live to an installed or workspace plugin across all supported
    /// transport (`http`, `stdio`) and authentication (`none`, `bearer`,
    /// `header`, `oauth2`) modes.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError`] when the plugin has no MCP endpoint, is an
    /// untrusted workspace stdio plugin, lacks required credentials, or fails
    /// to connect/initialize.
    pub async fn connect_installed(
        plugin: &InstalledPlugin,
        workspace: Option<&Path>,
        store: Option<&CredentialStore>,
        trusted: bool,
    ) -> Result<Self, PluginError> {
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
        match mcp {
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
                Ok(Self::connect_stdio(&stdio.command, &env, Some(cwd)).await?)
            }
            McpSpec::Http(url) => match auth.kind {
                AuthKind::None => Ok(Self::connect_unauthenticated(url, &static_headers).await?),
                AuthKind::Bearer => {
                    let token = resolve_static_secret(manifest, auth, store)?;
                    Ok(Self::connect(url, &token, &static_headers).await?)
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
                    Ok(Self::connect_unauthenticated(url, &headers).await?)
                }
                AuthKind::Oauth2 => {
                    let store = store.ok_or_else(|| {
                        PluginError::new(
                            ErrorCode::AuthenticationRequired,
                            "no credential store; HOME is not set",
                        )
                    })?;
                    let key = ProviderKey::of(auth.provider, url);
                    let account = store.resolve_account(manifest, &key, None)?;
                    let manager = store.manager(auth.provider, &key, &account, url).await?;
                    Ok(Self::connect_oauth(url, manager, &static_headers).await?)
                }
            },
        }
    }

    /// Connects to a host-side stdio MCP child process.
    ///
    /// # Errors
    ///
    /// Returns the plugin classification of spawn or initialization errors.
    pub async fn connect_stdio(
        command: &[String],
        env: &[(String, String)],
        cwd: Option<&std::path::Path>,
    ) -> Result<Self, McpError> {
        Ok(Self {
            client: Arc::new(client::McpClient::connect_stdio(command, env, cwd).await?),
        })
    }

    /// Returns the server's `initialize` metadata (`serverInfo.name` and description/title).
    #[must_use]
    pub fn server_metadata(&self) -> McpServerMetadata {
        let Some(peer) = self.client.peer_info() else {
            return McpServerMetadata::default();
        };
        let Some(info) = peer.server_info.as_ref() else {
            return McpServerMetadata::default();
        };
        let name = (!info.name.trim().is_empty()).then(|| info.name.clone());
        let description = info
            .description
            .clone()
            .or_else(|| info.title.clone())
            .filter(|s| !s.trim().is_empty());
        McpServerMetadata { name, description }
    }

    /// Returns MCP tool descriptors (including descriptions and safety annotations).
    ///
    /// # Errors
    ///
    /// Returns a plugin error when discovery fails.
    pub async fn list_tool_descriptors(&self) -> Result<Vec<McpToolDescriptor>, McpError> {
        let mut out = Vec::new();
        for tool in self.client.list_tools().await? {
            let (read_only_hint, destructive_hint) = tool
                .annotations
                .as_ref()
                .map(|a| (a.read_only_hint, a.destructive_hint))
                .unwrap_or((None, None));
            out.push(McpToolDescriptor {
                name: tool.name.into_owned(),
                description: tool.description.map(|d| d.into_owned()),
                read_only_hint,
                destructive_hint,
            });
        }
        Ok(out)
    }

    /// Projects the MCP tool catalogue into plugin command metadata.
    ///
    /// # Errors
    ///
    /// Returns a plugin error when discovery fails.
    pub async fn list_tools(&self) -> Result<ToolCatalogue, McpError> {
        let mut catalogue = ToolCatalogue::default();
        for tool in self.client.list_tools().await? {
            catalogue.insert(
                tool.name.into_owned(),
                ToolSpec {
                    description: tool.description.as_deref().unwrap_or_default().to_owned(),
                    input_schema: Value::Object((*tool.input_schema).clone()),
                },
            );
        }
        Ok(catalogue)
    }

    /// Calls a tool and applies the existing plugin result projection.
    ///
    /// # Errors
    ///
    /// Returns a plugin error for protocol failures or MCP tool error results.
    pub async fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, McpError> {
        tool_result(self.client.call_tool(name, arguments).await?)
    }

    /// Releases this client, closing the connection if no shared users remain.
    pub async fn close(self) {
        if let Ok(client) = Arc::try_unwrap(self.client) {
            client.close().await;
        }
    }
}

/// Resolves the bearer token or custom header secret for a static-auth plugin
/// from its configured host env var (if set) or the host credential store.
///
/// # Errors
///
/// Returns `authentication_required` when no token is configured or
/// `connector_unavailable` when the credential store cannot be read.
pub fn resolve_static_secret(
    manifest: &PluginManifest,
    auth: &AuthSpec,
    credentials: Option<&CredentialStore>,
) -> Result<String, PluginError> {
    if let Some(env_name) = &auth.env
        && let Ok(value) = std::env::var(env_name)
    {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    if let Some(store) = credentials {
        let stored = store.read_token(manifest.name.as_str()).map_err(|error| {
            PluginError::new(ErrorCode::ConnectorUnavailable, error.to_string())
        })?;
        if let Some(token) = stored {
            return Ok(token);
        }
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

fn tool_result(result: CallToolResult) -> Result<Value, McpError> {
    let CallToolResult {
        content,
        structured_content,
        is_error,
        ..
    } = result;
    let mut texts = Vec::new();
    for block in &content {
        if let Some(text) = block.as_text() {
            texts.push(text.text.clone());
        }
    }
    if is_error == Some(true) {
        let message = if texts.is_empty() {
            "the tool reported an error".to_owned()
        } else {
            texts.join("\n")
        };
        let code = if message.starts_with("MCP error -32602") {
            ErrorCode::InvalidArguments
        } else {
            ErrorCode::ConnectorUnavailable
        };
        return Err(McpError::new(code, message));
    }
    if let Some(structured) = structured_content {
        return Ok(structured);
    }
    if let [only] = texts.as_slice()
        && let Ok(parsed) = serde_json::from_str::<Value>(only)
    {
        return Ok(parsed);
    }
    let _blocks: Vec<ContentBlock> = content;
    Ok(Value::String(texts.join("\n")))
}
