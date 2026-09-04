//! A minimal MCP client over the Streamable HTTP transport.
//!
//! The client speaks the 2025-06-18 revision of the protocol: every message
//! is one HTTP POST to the server URL, the server answers with one JSON
//! document or with a server-sent event stream carrying the response, and
//! a session, when the server opens one, travels in the `Mcp-Session-Id`
//! header. Only the three calls a plugin host needs are implemented:
//! the initialize handshake, listing tools, and calling one.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ansi_plugin::{ErrorCode, PluginError, ToolCatalogue, ToolSpec};
use serde_json::{Value, json};

const PROTOCOL_VERSION: &str = "2025-06-18";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_LIMIT: u64 = 4 * 1024 * 1024;
const JSON_RPC_INVALID_PARAMS: i64 = -32602;

/// One failure of an MCP call, classified with the plugin error codes.
///
/// # Examples
///
/// ```
/// use ansi::host::McpError;
/// use ansi_plugin::{ErrorCode, PluginError};
///
/// let error = McpError { code: ErrorCode::NotFound, message: "no such server".to_owned() };
/// assert_eq!(error.to_string(), "not_found: no such server");
/// assert_eq!(PluginError::from(error).code, ErrorCode::NotFound);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpError {
    /// The stable classification.
    pub code: ErrorCode,
    /// The message shown to the caller; never carries the credential.
    pub message: String,
}

impl McpError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        McpError {
            code,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        McpError::new(ErrorCode::ConnectorUnavailable, message)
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
        let McpError { code, message } = error;
        PluginError::new(code, message)
    }
}

/// A connection to one MCP server over Streamable HTTP.
///
/// The client is created by [`McpClient::connect`], which performs the
/// initialize handshake; afterwards every call is one request-response
/// exchange carrying the negotiated protocol version and, when the server
/// opened one, the session.
///
/// # Examples
///
/// ```no_run
/// use ansi::host::McpClient;
/// use serde_json::json;
///
/// let client = McpClient::connect("https://example.test/mcp", "token", &[]).unwrap();
/// let catalogue = client.list_tools().unwrap();
/// assert!(catalogue.get("get_thread").is_some());
/// let result = client.call_tool("get_thread", &json!({"threadId": "18c4"})).unwrap();
/// println!("{result}");
/// ```
pub struct McpClient {
    agent: ureq::Agent,
    url: String,
    bearer_token: String,
    protocol_version: String,
    session_id: Option<String>,
    extra_headers: Vec<(String, String)>,
    next_id: AtomicU64,
}

/// Shows the connection without the credential it carries.
impl fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let McpClient {
            agent: _,
            url,
            bearer_token: _,
            protocol_version,
            session_id,
            extra_headers,
            next_id,
        } = self;
        formatter
            .debug_struct("McpClient")
            .field("url", url)
            .field("protocol_version", protocol_version)
            .field("session_id", session_id)
            .field("extra_headers", extra_headers)
            .field("next_id", next_id)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// Opens a session with the server and completes the initialize handshake.
    ///
    /// The extra headers are sent on every request, for servers that need
    /// more than the bearer token to route a call.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::AuthenticationRequired`] when the server rejects
    /// the token, [`ErrorCode::AuthorizationScopeRequired`] when it forbids
    /// the call, and [`ErrorCode::ConnectorUnavailable`] when it cannot be
    /// reached or answers something other than an initialize result.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::host::McpClient;
    ///
    /// let project = ("x-goog-user-project".to_owned(), "my-project".to_owned());
    /// let client = McpClient::connect("https://example.test/mcp", "token", &[project]);
    /// assert!(client.is_ok());
    /// ```
    pub fn connect(
        url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
    ) -> Result<McpClient, McpError> {
        let config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_resolve(Some(REQUEST_TIMEOUT))
            .timeout_connect(Some(REQUEST_TIMEOUT))
            .timeout_send_request(Some(REQUEST_TIMEOUT))
            .timeout_send_body(Some(REQUEST_TIMEOUT))
            .timeout_recv_response(Some(REQUEST_TIMEOUT))
            .timeout_recv_body(Some(REQUEST_TIMEOUT))
            .build();
        let mut client = McpClient {
            agent: ureq::Agent::new_with_config(config),
            url: url.to_owned(),
            bearer_token: bearer_token.to_owned(),
            protocol_version: PROTOCOL_VERSION.to_owned(),
            session_id: None,
            extra_headers: extra_headers.to_vec(),
            next_id: AtomicU64::new(1),
        };
        client.initialize()?;
        Ok(client)
    }

    /// Lists every tool the server offers, following pagination to the end.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::ConnectorUnavailable`] when the server cannot be
    /// reached, answers with a JSON-RPC error, or lists a tool without a
    /// name, and the HTTP status classifications of [`McpClient::connect`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::host::McpClient;
    ///
    /// let client = McpClient::connect("https://example.test/mcp", "token", &[]).unwrap();
    /// for name in client.list_tools().unwrap().names() {
    ///     println!("{name}");
    /// }
    /// ```
    pub fn list_tools(&self) -> Result<ToolCatalogue, McpError> {
        let mut catalogue = ToolCatalogue::default();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.request("tools/list", params)?;
            let Some(tools) = result.get("tools").and_then(Value::as_array) else {
                return Err(McpError::unavailable(
                    "the server's tools/list result carries no tools array",
                ));
            };
            for tool in tools {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    return Err(McpError::unavailable(
                        "the server listed a tool without a name",
                    ));
                };
                let description = tool
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let input_schema = tool.get("inputSchema").cloned().unwrap_or(json!({}));
                catalogue.insert(
                    name,
                    ToolSpec {
                        description,
                        input_schema,
                    },
                );
            }
            match result.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => cursor = Some(next.to_owned()),
                Some(_) | None => return Ok(catalogue),
            }
        }
    }

    /// Calls one tool and returns its structured result.
    ///
    /// The result is `structuredContent` when the server provides it;
    /// otherwise a single text item that parses as JSON is returned as that
    /// JSON, and any other text content is returned as one string.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::InvalidArguments`] when the server rejects the
    /// parameters, [`ErrorCode::ConnectorUnavailable`] when the tool reports
    /// an error result or the server cannot be reached, and the HTTP status
    /// classifications of [`McpClient::connect`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use ansi::host::McpClient;
    /// use serde_json::json;
    ///
    /// let client = McpClient::connect("https://example.test/mcp", "token", &[]).unwrap();
    /// let result = client.call_tool("search", &json!({"query": "invoices"})).unwrap();
    /// println!("{result}");
    /// ```
    pub fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, McpError> {
        let params = json!({"name": name, "arguments": arguments});
        let result = self.request("tools/call", params)?;
        tool_result(result)
    }

    fn initialize(&mut self) -> Result<(), McpError> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "ansi", "version": env!("CARGO_PKG_VERSION")},
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": params});
        let response = self.post(&message)?;
        let session_id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let result = read_result(response, id)?;
        if let Some(version) = result.get("protocolVersion").and_then(Value::as_str) {
            self.protocol_version = version.to_owned();
        }
        self.session_id = session_id;
        let message = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let response = self.post(&message)?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(status_error(status));
        }
        Ok(())
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let response = self.post(&message)?;
        read_result(response, id)
    }

    fn post(&self, message: &Value) -> Result<ureq::http::Response<ureq::Body>, McpError> {
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("Authorization", format!("Bearer {}", self.bearer_token))
            .header("MCP-Protocol-Version", &self.protocol_version);
        if let Some(session_id) = &self.session_id {
            request = request.header("Mcp-Session-Id", session_id);
        }
        for (name, value) in &self.extra_headers {
            request = request.header(name, value);
        }
        let body = message.to_string();
        request
            .send(body)
            .map_err(|error| McpError::unavailable(format!("could not reach the server: {error}")))
    }
}

fn read_result(response: ureq::http::Response<ureq::Body>, id: u64) -> Result<Value, McpError> {
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(status_error(status));
    }
    let mime_type = response.body().mime_type().map(str::to_owned);
    let body = response
        .into_body()
        .with_config()
        .limit(RESPONSE_LIMIT)
        .read_to_string()
        .map_err(|error| McpError::unavailable(format!("could not read the response: {error}")))?;
    let payloads = match mime_type.as_deref() {
        Some("text/event-stream") => event_stream_payloads(&body),
        Some(_) | None => vec![body],
    };
    let Some(message) = matching_response(&payloads, id)? else {
        return Err(McpError::unavailable(format!(
            "the server did not answer request {id}"
        )));
    };
    if let Some(error) = message.get("error") {
        return Err(rpc_error(error));
    }
    let Some(result) = message.get("result") else {
        return Err(McpError::unavailable(format!(
            "the server's answer to request {id} carries neither result nor error"
        )));
    };
    Ok(result.clone())
}

/// Splits an SSE body into the `data` payloads of its events.
///
/// Comment, `event`, `id`, and `retry` lines are dropped; the `data` lines
/// of one event are joined with newlines, as the SSE specification requires.
fn event_stream_payloads(body: &str) -> Vec<String> {
    let mut payloads = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !data.is_empty() {
                payloads.push(data.join("\n"));
                data.clear();
            }
            continue;
        }
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        data.push(value.strip_prefix(' ').unwrap_or(value));
    }
    if !data.is_empty() {
        payloads.push(data.join("\n"));
    }
    payloads
}

/// Finds the JSON-RPC response to request `id` among the payloads, skipping
/// notifications and responses to other requests.
fn matching_response(payloads: &[String], id: u64) -> Result<Option<Value>, McpError> {
    let expected = Value::from(id);
    for payload in payloads {
        let message: Value = serde_json::from_str(payload).map_err(|error| {
            McpError::unavailable(format!("the server sent malformed JSON: {error}"))
        })?;
        let candidates = match message {
            Value::Array(messages) => messages,
            Value::Object(_) => vec![message],
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => Vec::new(),
        };
        for candidate in candidates {
            if candidate.get("id") == Some(&expected) {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

fn rpc_error(error: &Value) -> McpError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("no error message")
        .to_owned();
    let code = match error.get("code").and_then(Value::as_i64) {
        Some(JSON_RPC_INVALID_PARAMS) => ErrorCode::InvalidArguments,
        Some(_) | None => ErrorCode::ConnectorUnavailable,
    };
    McpError::new(code, message)
}

pub(crate) fn status_error(status: u16) -> McpError {
    match status {
        401 => McpError::new(
            ErrorCode::AuthenticationRequired,
            "the server rejected the credential (HTTP 401)",
        ),
        403 => McpError::new(
            ErrorCode::AuthorizationScopeRequired,
            "the server forbade the call (HTTP 403)",
        ),
        404 => McpError::new(
            ErrorCode::NotFound,
            "the server has no such resource (HTTP 404)",
        ),
        429 => McpError::new(
            ErrorCode::RateLimited,
            "the server is rate limiting calls (HTTP 429)",
        ),
        status => McpError::unavailable(format!("the server answered HTTP {status}")),
    }
}

/// Reduces a `tools/call` result to one JSON value.
fn tool_result(result: Value) -> Result<Value, McpError> {
    let mut texts = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(text) = item.get("text").and_then(Value::as_str) else {
                continue;
            };
            texts.push(text);
        }
    }
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let message = if texts.is_empty() {
            "the tool reported an error".to_owned()
        } else {
            texts.join("\n")
        };
        return Err(McpError::unavailable(message));
    }
    if let Some(structured) = result.get("structuredContent") {
        return Ok(structured.clone());
    }
    if let [text] = texts.as_slice()
        && let Ok(parsed) = serde_json::from_str::<Value>(text)
    {
        return Ok(parsed);
    }
    Ok(Value::String(texts.join("\n")))
}
