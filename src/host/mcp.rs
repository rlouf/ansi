//! Adapts the MCP client to the existing plugin catalogue and result presentation.
//!
//! Protocol consumers should use `ansi_mcp` directly to retain complete results.

use ansi_mcp::model::{CallToolResult, ContentBlock};
use ansi_plugin::{ErrorCode, PluginError, ToolCatalogue, ToolSpec};
use rmcp::transport::streamable_http_client::StreamableHttpClient;
use serde_json::Value;
use std::fmt;
use std::sync::Arc;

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

impl From<ansi_mcp::McpError> for McpError {
    fn from(error: ansi_mcp::McpError) -> Self {
        let ansi_mcp::McpError { code, message } = error;
        let code = match code {
            ansi_mcp::ErrorKind::AuthenticationRequired => ErrorCode::AuthenticationRequired,
            ansi_mcp::ErrorKind::InsufficientScope => ErrorCode::AuthorizationScopeRequired,
            ansi_mcp::ErrorKind::NotFound => ErrorCode::NotFound,
            ansi_mcp::ErrorKind::RateLimited => ErrorCode::RateLimited,
            ansi_mcp::ErrorKind::InvalidArguments => ErrorCode::InvalidArguments,
            ansi_mcp::ErrorKind::Unavailable => ErrorCode::ConnectorUnavailable,
        };
        Self { code, message }
    }
}

/// An MCP connection seen as a plugin: its tools as a [`ToolCatalogue`],
/// its results in the plugin presentation, and its failures as plugin
/// error codes. The protocol client itself is [`ansi_mcp::McpClient`].
#[derive(Debug)]
pub struct McpPluginClient {
    client: Arc<ansi_mcp::McpClient>,
}

impl McpPluginClient {
    /// The protocol client underneath, for a mount that serves complete
    /// results rather than the plugin projection.
    pub(crate) fn protocol_client(&self) -> Arc<ansi_mcp::McpClient> {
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
            client: Arc::new(ansi_mcp::McpClient::connect(url, bearer_token, extra_headers).await?),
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
            client: Arc::new(ansi_mcp::McpClient::connect_with(http, url, extra_headers).await?),
        })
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
