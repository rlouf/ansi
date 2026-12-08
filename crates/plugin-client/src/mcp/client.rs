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
//!
//! A call made on behalf of a session names its [`Caller`]: the host's
//! account of who is calling, sent in `_meta.ansi` and, over HTTP, as
//! `Ansi-*` headers. Tool arguments never carry it.

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::ServiceExt;
pub use rmcp::model;
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientConfig, ClientJsonRpcMessage, ClientRequest,
    ErrorData, Implementation, JsonRpcMessage, ProtocolVersion, RequestMetaObject,
};
pub use rmcp::model::{CallToolResult, Tool};
use rmcp::service::{ClientInitializeError, RoleClient, RunningService, ServiceError};
use rmcp::transport::DynamicTransportError;
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransport,
    StreamableHttpClientTransportConfig, StreamableHttpError, StreamableHttpPostResponse,
    StreamableHttpResponseLimits,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;

const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_STDERR_BYTES: usize = 4096;

/// The `_meta` key under which a tool call names its [`Caller`].
pub const CALLER_META_KEY: &str = "ansi";

/// Who makes a tool call, as the host knows it.
///
/// The host fills this in from the session the call runs in; the model
/// cannot set or change it. [`McpClient::call_tool_as`] sends it as
/// `_meta.ansi` on `tools/call`, and an HTTP connection also sends it as the
/// [`Caller::headers`].
///
/// # Examples
///
/// ```
/// use ansi_plugin_client::mcp::client::Caller;
///
/// let caller = Caller {
///     session_id: "s-2".to_owned(),
///     agent: Some("liaison".to_owned()),
///     revision_id: Some("r-9".to_owned()),
///     root_session_id: "s-1".to_owned(),
/// };
/// assert_eq!(
///     serde_json::to_value(&caller).unwrap(),
///     serde_json::json!({
///         "session_id": "s-2", "agent": "liaison",
///         "revision_id": "r-9", "root_session_id": "s-1",
///     }),
/// );
/// assert_eq!(caller.headers()[0], ("Ansi-Session-Id", "s-2".to_owned()));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caller {
    /// The session the call runs in.
    pub session_id: String,
    /// The declared agent's slug; absent for a person's shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The project revision the session runs under, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    /// The session at the root of the delegation tree; the session itself
    /// when it was not delegated.
    pub root_session_id: String,
}

impl Caller {
    /// The HTTP headers that carry this caller, in a fixed order; absent
    /// fields have no header.
    #[must_use]
    pub fn headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![("Ansi-Session-Id", self.session_id.clone())];
        if let Some(agent) = &self.agent {
            headers.push(("Ansi-Agent", agent.clone()));
        }
        if let Some(revision_id) = &self.revision_id {
            headers.push(("Ansi-Revision-Id", revision_id.clone()));
        }
        headers.push(("Ansi-Root-Session-Id", self.root_session_id.clone()));
        headers
    }

    /// Reads the caller a `tools/call` message names, if any.
    fn of_message(message: &ClientJsonRpcMessage) -> Option<Self> {
        let JsonRpcMessage::Request(request) = message else {
            return None;
        };
        let ClientRequest::CallToolRequest(call) = &request.request else {
            return None;
        };
        let value = call.params.meta.as_ref()?.get(CALLER_META_KEY)?;
        serde_json::from_value(value.clone()).ok()
    }
}

/// Every header a [`Caller`] can set, so a call without one sends none.
const CALLER_HEADERS: [&str; 4] = [
    "Ansi-Session-Id",
    "Ansi-Agent",
    "Ansi-Revision-Id",
    "Ansi-Root-Session-Id",
];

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
    /// assert_eq!(ansi_plugin_client::mcp::client::ErrorKind::RateLimited.name(), "rate_limited");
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

struct ChildGuard(Mutex<Option<tokio::process::Child>>);

impl ChildGuard {
    fn none() -> Self {
        Self(Mutex::new(None))
    }

    fn new(child: tokio::process::Child) -> Self {
        Self(Mutex::new(Some(child)))
    }

    fn take(&self) -> Option<tokio::process::Child> {
        self.0.lock().ok().and_then(|mut guard| guard.take())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.take() {
            let _ = child.start_kill();
        }
    }
}

/// One initialized connection to an MCP server (Streamable HTTP or stdio).
pub struct McpClient {
    service: RunningService<RoleClient, ClientConfig>,
    target: String,
    child: ChildGuard,
    stderr: Option<Arc<Mutex<String>>>,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("target", &self.target)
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

    /// Connects without an `Authorization` header (for unauthenticated servers
    /// or servers authenticated through a custom header in `extra_headers`).
    ///
    /// # Errors
    ///
    /// As [`McpClient::connect`].
    pub async fn connect_unauthenticated(
        url: &str,
        extra_headers: &[(String, String)],
    ) -> Result<McpClient, McpError> {
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|error| McpError::new(ErrorKind::Unavailable, error.to_string()))?;
        Self::connect_over(http, url, None, extra_headers).await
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

    /// Spawns a local host-side MCP server speaking newline-delimited JSON-RPC
    /// over stdin/stdout and completes the `initialize` handshake.
    ///
    /// The child runs with a cleared environment containing only base runtime
    /// variables (`PATH`, `HOME`, `TMPDIR`, `USER`, `LANG`, `LC_ALL`) plus
    /// `env`, and is terminated automatically when the client is closed or
    /// dropped.
    ///
    /// # Errors
    ///
    /// Returns [`McpError`] with `unavailable` when spawning or initialization
    /// fails, including any captured stderr output from the child process.
    pub async fn connect_stdio(
        command: &[String],
        env: &[(String, String)],
        cwd: Option<&Path>,
    ) -> Result<McpClient, McpError> {
        let Some(program) = command.first() else {
            return Err(McpError::new(
                ErrorKind::Unavailable,
                "stdio MCP command must not be empty",
            ));
        };
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear();
        for base_var in ["PATH", "HOME", "TMPDIR", "USER", "LANG", "LC_ALL"] {
            if let Some(value) = std::env::var_os(base_var) {
                cmd.env(base_var, value);
            }
        }
        for (name, value) in env {
            cmd.env(name, value);
        }
        if let Some(directory) = cwd {
            cmd.current_dir(directory);
        }
        let mut child = cmd.spawn().map_err(|error| {
            McpError::new(
                ErrorKind::Unavailable,
                format!("cannot spawn stdio MCP command {program:?}: {error}"),
            )
        })?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.start_kill();
            return Err(McpError::new(
                ErrorKind::Unavailable,
                "stdio MCP child has no stdin pipe",
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            return Err(McpError::new(
                ErrorKind::Unavailable,
                "stdio MCP child has no stdout pipe",
            ));
        };
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr_pipe) = child.stderr.take() {
            let sink = Arc::clone(&stderr_buf);
            tokio::spawn(async move {
                let mut chunk = [0u8; 1024];
                while let Ok(read) = stderr_pipe.read(&mut chunk).await {
                    if read == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&chunk[..read]);
                    let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.push_str(&text);
                    if guard.len() > MAX_STDERR_BYTES {
                        let excess = guard.len() - MAX_STDERR_BYTES;
                        let cut = guard.ceil_char_boundary(excess);
                        guard.drain(..cut);
                    }
                }
            });
        }

        let mut info = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("ansi", env!("CARGO_PKG_VERSION")),
        );
        info.protocol_version = ProtocolVersion::V_2025_06_18;
        let service = match info.serve((stdout, stdin)).await {
            Ok(service) => service,
            Err(error) => {
                let _ = child.start_kill();
                tokio::time::sleep(Duration::from_millis(25)).await;
                return Err(with_stderr(classify(&error), Some(&stderr_buf)));
            }
        };
        Ok(McpClient {
            service,
            target: format!("stdio:{program}"),
            child: ChildGuard::new(child),
            stderr: Some(stderr_buf),
        })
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
        let transport = StreamableHttpClientTransport::with_client(CallerHeaders(http), config);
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
            target: url.to_owned(),
            child: ChildGuard::none(),
            stderr: None,
        })
    }

    /// Returns the server's `initialize` metadata (`serverInfo`, capabilities,
    /// and instructions) captured during handshake, when available.
    #[must_use]
    pub fn peer_info(&self) -> Option<Arc<rmcp::model::ServerPeerInfo>> {
        self.service.peer().peer_info()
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
            .map_err(|error| with_stderr(classify(&error), self.stderr.as_ref()))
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
        self.call_tool_as(name, arguments, None).await
    }

    /// Calls a tool on behalf of `caller`, as [`McpClient::call_tool`] does.
    ///
    /// The caller goes in the request's `_meta` under [`CALLER_META_KEY`]
    /// and, over HTTP, in the [`Caller::headers`]. A `_meta` member of the
    /// arguments is dropped: request metadata comes from the host, never
    /// from whoever wrote the arguments.
    ///
    /// # Errors
    ///
    /// As [`McpClient::call_tool`].
    pub async fn call_tool_as(
        &self,
        name: &str,
        arguments: &Value,
        caller: Option<&Caller>,
    ) -> Result<CallToolResult, McpError> {
        let Some(arguments) = arguments.as_object() else {
            return Err(McpError::new(
                ErrorKind::InvalidArguments,
                "tool arguments must be a JSON object",
            ));
        };
        let mut arguments = arguments.clone();
        arguments.remove("_meta");
        let mut params = CallToolRequestParams::new(name.to_owned());
        params.arguments = Some(arguments);
        if let Some(caller) = caller {
            let value = serde_json::to_value(caller)
                .map_err(|error| McpError::new(ErrorKind::Unavailable, error.to_string()))?;
            let mut meta = RequestMetaObject::new();
            meta.insert(CALLER_META_KEY.to_owned(), value);
            params.meta = Some(meta);
        }
        self.service
            .peer()
            .call_tool(params)
            .await
            .map_err(|error| with_stderr(classify(&error), self.stderr.as_ref()))
    }

    /// Closes the connection, telling the server the session is over and
    /// terminating any local stdio child process.
    pub async fn close(self) {
        let _closed = tokio::time::timeout(Duration::from_secs(2), self.service.cancel()).await;
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
    }
}

/// An HTTP client that copies a `tools/call`'s [`Caller`] into headers.
///
/// Connections are shared between sessions, so the caller cannot be a
/// connection-wide header: it is read from each outgoing message. Any
/// `Ansi-*` caller header configured on the connection is replaced on a call
/// and removed from every other request.
#[derive(Clone)]
struct CallerHeaders<C>(C);

impl<C> CallerHeaders<C> {
    fn headers_for(
        message: &ClientJsonRpcMessage,
        mut headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue> {
        for name in CALLER_HEADERS {
            if let Ok(name) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) {
                headers.remove(&name);
            }
        }
        if let Some(caller) = Caller::of_message(message) {
            for (name, value) in caller.headers() {
                if let (Ok(name), Ok(value)) = (
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                    reqwest::header::HeaderValue::from_str(&value),
                ) {
                    headers.insert(name, value);
                }
            }
        }
        headers
    }
}

impl<C: StreamableHttpClient + Sync> StreamableHttpClient for CallerHeaders<C> {
    type Error = C::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let headers = Self::headers_for(&message, custom_headers);
        self.0
            .post_message(uri, message, session_id, auth_header, headers)
            .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let headers = Self::headers_for(&message, custom_headers);
        self.0
            .post_message_with_max_sse_event_size(
                uri,
                message,
                session_id,
                auth_header,
                headers,
                max_sse_event_size,
            )
            .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let headers = Self::headers_for(&message, custom_headers);
        self.0
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                auth_header,
                headers,
                limits,
            )
            .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.0
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
    ) -> Result<
        futures_util::stream::BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        self.0
            .get_stream(uri, session_id, last_event_id, auth_header, custom_headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<reqwest::header::HeaderName, reqwest::header::HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<
        futures_util::stream::BoxStream<'static, Result<sse_stream::Sse, SseError>>,
        StreamableHttpError<Self::Error>,
    > {
        self.0
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

fn with_stderr(mut error: McpError, stderr: Option<&Arc<Mutex<String>>>) -> McpError {
    if error.code != ErrorKind::Unavailable {
        return error;
    }
    if let Some(sink) = stderr
        && let Ok(guard) = sink.lock()
    {
        let tail = guard.trim();
        if !tail.is_empty() {
            error.message = format!("{}; stderr: {tail}", error.message);
        }
    }
    error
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
/// assert_eq!(ansi_plugin_client::mcp::client::status_error(401).code, ansi_plugin_client::mcp::client::ErrorKind::AuthenticationRequired);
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
