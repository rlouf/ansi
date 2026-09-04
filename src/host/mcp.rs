//! An MCP client over streamable HTTP, built on the official `rmcp` crate.
//!
//! The broker's threads are synchronous, so the client owns a small tokio
//! runtime and blocks on it. The bearer token is attached to every request
//! and never appears in an error or a debug rendering.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use ansi_plugin::{ErrorCode, PluginError, ToolCatalogue, ToolSpec};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientInfo, ContentBlock, ErrorData,
    Implementation, ProtocolVersion,
};
use rmcp::service::{RoleClient, RunningService, ServiceError};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig, StreamableHttpError,
};
use serde_json::Value;

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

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

/// One initialized connection to an MCP server.
pub struct McpClient {
    runtime: tokio::runtime::Runtime,
    service: Option<RunningService<RoleClient, ClientInfo>>,
    url: String,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// Connects and completes the `initialize` handshake.
    ///
    /// `extra_headers` are sent on every request beside the bearer, for
    /// servers that need a project or tenant header.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] with `authentication_required` for a 401,
    /// `authorization_scope_required` for a 403, `not_found` for a 404,
    /// `rate_limited` for a 429, and `connector_unavailable` otherwise.
    pub fn connect(
        url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
    ) -> Result<McpClient, McpError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| McpError::new(ErrorCode::ConnectorUnavailable, error.to_string()))?;
        let mut headers = HashMap::new();
        for (name, value) in extra_headers {
            let name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    McpError::new(
                        ErrorCode::ConnectorUnavailable,
                        format!("header {name} is not valid: {error}"),
                    )
                })?;
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
                McpError::new(
                    ErrorCode::ConnectorUnavailable,
                    format!("the value of {name} is not valid: {error}"),
                )
            })?;
            headers.insert(name, value);
        }
        let mut config = StreamableHttpClientTransportConfig::with_uri(url.to_owned())
            .auth_header(bearer_token.to_owned())
            .custom_headers(headers);
        config.allow_stateless = true;
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| McpError::new(ErrorCode::ConnectorUnavailable, error.to_string()))?;
        let entered = runtime.enter();
        let transport = StreamableHttpClientTransport::with_client(http, config);
        let mut info = ClientInfo::new(
            ClientCapabilities::default(),
            Implementation::new("ansi", env!("CARGO_PKG_VERSION")),
        );
        info.protocol_version = ProtocolVersion::V_2025_06_18;
        let service = runtime
            .block_on(info.serve(transport))
            .map_err(|error| classify(&error))?;
        drop(entered);
        Ok(McpClient {
            runtime,
            service: Some(service),
            url: url.to_owned(),
        })
    }

    fn service(&self) -> Result<&RunningService<RoleClient, ClientInfo>, McpError> {
        self.service.as_ref().ok_or_else(|| {
            McpError::new(ErrorCode::ConnectorUnavailable, "the connection was closed")
        })
    }

    /// Lists every tool the server offers, following pagination.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] as [`McpClient::connect`] does.
    pub fn list_tools(&self) -> Result<ToolCatalogue, McpError> {
        let service = self.service()?;
        let tools = self
            .runtime
            .block_on(service.peer().list_all_tools())
            .map_err(|error| classify(&error))?;
        let mut catalogue = ToolCatalogue::default();
        for tool in tools {
            let description = tool.description.as_deref().unwrap_or_default().to_owned();
            let input_schema = Value::Object((*tool.input_schema).clone());
            catalogue.insert(
                tool.name.into_owned(),
                ToolSpec {
                    description,
                    input_schema,
                },
            );
        }
        Ok(catalogue)
    }

    /// Calls one tool and returns its structured result.
    ///
    /// The structured content is returned when the server sends one. Else a
    /// single text item that parses as JSON is that JSON, and any other text
    /// items are joined into one JSON string.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] as [`McpClient::connect`] does, with
    /// `invalid_arguments` for a JSON-RPC invalid-params error and
    /// `connector_unavailable` carrying the text when the tool reports an
    /// error result.
    pub fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, McpError> {
        let service = self.service()?;
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = arguments.as_object().cloned();
        let result = self
            .runtime
            .block_on(service.peer().call_tool(params))
            .map_err(|error| classify(&error))?;
        tool_result(result)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let Some(service) = self.service.take() else {
            return;
        };
        let _closed = self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), service.cancel()).await
        });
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
        return Err(McpError::new(ErrorCode::ConnectorUnavailable, message));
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

/// Maps an rmcp failure onto a plugin error code by walking its causes.
fn classify(error: &(dyn std::error::Error + 'static)) -> McpError {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = current {
        if let Some(data) = cause.downcast_ref::<ErrorData>() {
            return rpc_error(data);
        }
        if let Some(service) = cause.downcast_ref::<ServiceError>()
            && let ServiceError::McpError(data) = service
        {
            return rpc_error(data);
        }
        if let Some(transport) = cause.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            match transport {
                StreamableHttpError::AuthRequired(_) => {
                    return McpError::new(
                        ErrorCode::AuthenticationRequired,
                        "the server requires authentication",
                    );
                }
                StreamableHttpError::InsufficientScope(_) => {
                    return McpError::new(
                        ErrorCode::AuthorizationScopeRequired,
                        "the connected account lacks a scope this needs",
                    );
                }
                StreamableHttpError::SessionExpired => {
                    return McpError::new(
                        ErrorCode::ConnectorUnavailable,
                        "the server session expired",
                    );
                }
                StreamableHttpError::Client(inner) => return reqwest_error(inner),
                _ => {}
            }
        }
        if let Some(inner) = cause.downcast_ref::<reqwest::Error>() {
            return reqwest_error(inner);
        }
        current = cause.source();
    }
    let text = error.to_string();
    if let Some(status) = status_in_text(&text) {
        return status_error(status);
    }
    McpError::new(ErrorCode::ConnectorUnavailable, text)
}

fn reqwest_error(error: &reqwest::Error) -> McpError {
    if let Some(status) = error.status() {
        return status_error(status.as_u16());
    }
    if error.is_timeout() {
        return McpError::new(
            ErrorCode::ConnectorUnavailable,
            "the server did not answer in time",
        );
    }
    McpError::new(
        ErrorCode::ConnectorUnavailable,
        format!("the request failed: {error}"),
    )
}

fn rpc_error(data: &ErrorData) -> McpError {
    let code = if data.code.0 == -32602 {
        ErrorCode::InvalidArguments
    } else {
        ErrorCode::ConnectorUnavailable
    };
    McpError::new(code, data.message.to_string())
}

/// Reads an HTTP status out of an error's text, for causes that carry one
/// only in their message, such as "HTTP 401 Unauthorized".
fn status_in_text(text: &str) -> Option<u16> {
    let mut rest = text;
    while let Some(index) = rest.find("HTTP ") {
        let after = &rest[index + 5..];
        let digits: String = after
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        if digits.len() == 3
            && let Ok(status) = digits.parse::<u16>()
        {
            return Some(status);
        }
        rest = after;
    }
    None
}

/// Maps an HTTP status onto a plugin error.
pub(crate) fn status_error(status: u16) -> McpError {
    match status {
        401 => McpError::new(
            ErrorCode::AuthenticationRequired,
            "the server requires authentication",
        ),
        403 => McpError::new(
            ErrorCode::AuthorizationScopeRequired,
            "the connected account lacks a scope this needs",
        ),
        404 => McpError::new(ErrorCode::NotFound, "the server has no such resource"),
        429 => McpError::new(
            ErrorCode::RateLimited,
            "the server is rate limiting; retry later",
        ),
        other => McpError::new(
            ErrorCode::ConnectorUnavailable,
            format!("the server returned HTTP {other}"),
        ),
    }
}
