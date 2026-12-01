//! An MCP client over streamable HTTP, built on the official `rmcp` crate:
//! connection, initialization, paginated tool discovery, calls, and
//! shutdown. It adds no transport and no second MCP stack.
//!
//! Callers supply a bearer token or a credential-aware HTTP client;
//! credential storage, OAuth, authorization policy, sessions, and
//! journaling stay with the host. `list_tools` returns native MCP tool
//! descriptions and `call_tool` the complete `CallToolResult`. Tool-level
//! errors remain results; transport and JSON-RPC failures are [`McpError`],
//! classified without reference to plugins or the CLI.
//!
//! The client is asynchronous and runs on whatever runtime calls it. The
//! bearer token is attached to every request and never appears in an error
//! or a debug rendering.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use rmcp::ServiceExt;
pub use rmcp::model;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ErrorData, Implementation,
    ProtocolVersion,
};
pub use rmcp::model::{CallToolResult, Tool};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError};
use rmcp::transport::DynamicTransportError;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    StreamableHttpError,
};
use serde_json::Value;

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);

/// Classifies connection and protocol failures independently of callers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Indicates that authentication is required.
    AuthenticationRequired,
    /// Indicates that the supplied credentials lack authorization.
    InsufficientScope,
    /// Indicates a missing remote resource.
    NotFound,
    /// Indicates remote rate limiting.
    RateLimited,
    /// Indicates invalid tool arguments.
    InvalidArguments,
    /// Indicates an unavailable connection or another protocol failure.
    Unavailable,
}

impl ErrorKind {
    /// Returns the stable diagnostic name.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ansi_host::mcp::client::ErrorKind::RateLimited.name(), "rate_limited");
    /// ```
    pub const fn name(self) -> &'static str {
        match self {
            Self::AuthenticationRequired => "authentication_required",
            Self::InsufficientScope => "insufficient_scope",
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::InvalidArguments => "invalid_arguments",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Why an MCP exchange failed, classified for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpError {
    /// The transport or protocol failure classification.
    pub code: ErrorKind,
    /// The message shown to the caller; never contains the token.
    pub message: String,
}

impl McpError {
    fn new(code: ErrorKind, message: impl Into<String>) -> Self {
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

/// One initialized connection to an MCP server.
pub struct McpClient {
    service: RunningService<RoleClient, ClientConfig>,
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
    /// Connects with a bearer and completes the `initialize` handshake.
    ///
    /// `extra_headers` are sent on every request beside the bearer, for
    /// servers that need a project or tenant header. Must be called on a
    /// tokio runtime, which the connection then lives on.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] with `authentication_required` for a 401,
    /// `insufficient_scope` for a 403, `not_found` for a 404,
    /// `rate_limited` for a 429, and `unavailable` otherwise.
    pub async fn connect(
        url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
    ) -> Result<McpClient, McpError> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| McpError::new(ErrorKind::Unavailable, error.to_string()))?;
        Self::connect_over(http, url, Some(bearer_token), extra_headers).await
    }

    /// Connects through a client that attaches its own credentials, such as
    /// rmcp's authorized client, and completes the handshake.
    ///
    /// # Errors
    ///
    /// As [`McpClient::connect`].
    pub async fn connect_with<C>(
        http: C,
        url: &str,
        extra_headers: &[(String, String)],
    ) -> Result<McpClient, McpError>
    where
        C: StreamableHttpClient + Send + Sync + 'static,
    {
        Self::connect_over(http, url, None, extra_headers).await
    }

    async fn connect_over<C>(
        http: C,
        url: &str,
        bearer_token: Option<&str>,
        extra_headers: &[(String, String)],
    ) -> Result<McpClient, McpError>
    where
        C: StreamableHttpClient + Send + Sync + 'static,
    {
        let mut headers = HashMap::new();
        for (name, value) in extra_headers {
            let name =
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                    McpError::new(
                        ErrorKind::Unavailable,
                        format!("header {name} is not valid: {error}"),
                    )
                })?;
            let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
                McpError::new(
                    ErrorKind::Unavailable,
                    format!("the value of {name} is not valid: {error}"),
                )
            })?;
            headers.insert(name, value);
        }
        let mut config =
            StreamableHttpClientTransportConfig::with_uri(url.to_owned()).custom_headers(headers);
        if let Some(bearer_token) = bearer_token {
            config = config.auth_header(bearer_token.to_owned());
        }
        config.allow_stateless = true;
        let transport = StreamableHttpClientTransport::with_client(http, config);
        let mut info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("ansi", env!("CARGO_PKG_VERSION")),
        );
        info.protocol_version = ProtocolVersion::V_2025_06_18;
        let service = info
            .serve(transport)
            .await
            .map_err(|error| classify(&error))?;
        Ok(McpClient {
            service,
            url: url.to_owned(),
        })
    }

    /// Lists every tool the server offers, following pagination.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] as [`McpClient::connect`] does.
    pub async fn list_tools(&self) -> Result<Vec<Tool>, McpError> {
        self.service
            .peer()
            .list_all_tools()
            .await
            .map_err(|error| classify(&error))
    }

    /// Calls a tool and preserves its complete MCP result.
    ///
    /// Tool-level failures remain results with `is_error` set. Content blocks,
    /// structured content, and metadata are not rendered or discarded.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] for invalid non-object arguments or protocol failures.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: &Value,
    ) -> Result<CallToolResult, McpError> {
        let Some(arguments) = arguments.as_object() else {
            return Err(McpError::new(
                ErrorKind::InvalidArguments,
                "tool arguments must be a JSON object",
            ));
        };
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = Some(arguments.clone());
        self.service
            .peer()
            .call_tool(params)
            .await
            .map_err(|error| classify(&error))
    }

    /// Closes the connection, telling the server the session is over.
    pub async fn close(self) {
        let _closed = tokio::time::timeout(Duration::from_secs(2), self.service.cancel()).await;
    }
}

/// Maps an rmcp failure onto a protocol error kind by walking its causes.
///
/// rmcp reports a refused status without a challenge as an unexpected
/// server response whose text starts with the status line, so that one
/// variant is read for its status; everything else is matched by type.
fn classify(error: &(dyn std::error::Error + 'static)) -> McpError {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = current {
        if let Some(dynamic) = cause.downcast_ref::<DynamicTransportError>() {
            let inner: &(dyn std::error::Error + 'static) = dynamic.error.as_ref();
            return classify(inner);
        }
        if let Some(initialize) = cause.downcast_ref::<ClientInitializeError>()
            && let ClientInitializeError::TransportError { error, .. } = initialize
        {
            let inner: &(dyn std::error::Error + 'static) = error.error.as_ref();
            return classify(inner);
        }
        if let Some(data) = cause.downcast_ref::<ErrorData>() {
            return rpc_error(data);
        }
        if let Some(service) = cause.downcast_ref::<ServiceError>()
            && let ServiceError::McpError(data) = service
        {
            return rpc_error(data);
        }
        if let Some(transport) = cause.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
            if let StreamableHttpError::AuthRequired(_challenge) = transport {
                return McpError::new(
                    ErrorKind::AuthenticationRequired,
                    "the server requires authentication",
                );
            }
            if let StreamableHttpError::InsufficientScope(_challenge) = transport {
                return McpError::new(
                    ErrorKind::InsufficientScope,
                    "the connected account lacks a scope this needs",
                );
            }
            if let StreamableHttpError::SessionExpired = transport {
                return McpError::new(ErrorKind::Unavailable, "the server session expired");
            }
            if let StreamableHttpError::Client(inner) = transport {
                return reqwest_error(inner);
            }
            if let StreamableHttpError::HttpStatus(http) = transport {
                return status_error(http.status);
            }
            if let StreamableHttpError::UnexpectedServerResponse(text) = transport
                && let Some(status) = status_of_response(text)
            {
                return status_error(status);
            }
        }
        if let Some(inner) = cause.downcast_ref::<reqwest::Error>() {
            return reqwest_error(inner);
        }
        current = cause.source();
    }
    McpError::new(ErrorKind::Unavailable, error.to_string())
}

fn reqwest_error(error: &reqwest::Error) -> McpError {
    if let Some(status) = error.status() {
        return status_error(status.as_u16());
    }
    if error.is_timeout() {
        return McpError::new(ErrorKind::Unavailable, "the server did not answer in time");
    }
    McpError::new(
        ErrorKind::Unavailable,
        format!("the request failed: {error}"),
    )
}

fn rpc_error(data: &ErrorData) -> McpError {
    let code = if data.code.0 == -32602 {
        ErrorKind::InvalidArguments
    } else {
        ErrorKind::Unavailable
    };
    McpError::new(code, data.message.to_string())
}

/// Reads the status from rmcp's "HTTP 401 Unauthorized: ..." response text.
fn status_of_response(text: &str) -> Option<u16> {
    let rest = text.strip_prefix("HTTP ")?;
    let digits: String = rest
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    if digits.len() != 3 {
        return None;
    }
    digits.parse().ok()
}

/// Maps an HTTP status onto an MCP error.
///
/// # Examples
///
/// ```
/// assert_eq!(ansi_host::mcp::client::status_error(401).code, ansi_host::mcp::client::ErrorKind::AuthenticationRequired);
/// ```
pub fn status_error(status: u16) -> McpError {
    match status {
        401 => McpError::new(
            ErrorKind::AuthenticationRequired,
            "the server requires authentication",
        ),
        403 => McpError::new(
            ErrorKind::InsufficientScope,
            "the connected account lacks a scope this needs",
        ),
        404 => McpError::new(ErrorKind::NotFound, "the server has no such resource"),
        429 => McpError::new(
            ErrorKind::RateLimited,
            "the server is rate limiting; retry later",
        ),
        other => McpError::new(
            ErrorKind::Unavailable,
            format!("the server returned HTTP {other}"),
        ),
    }
}
