//! Host-side allowlisted HTTP/1.1 + SSE reverse proxy for LLM endpoints.
//!
//! Serves a private Unix domain socket that the VM controller relays from a
//! dedicated vsock channel. Requests are forwarded only to explicitly
//! allowlisted provider prefixes (`/anthropic`, `/openai`, `/codex`), with
//! real API keys or OAuth tokens injected on the host so neither general
//! network access nor provider credentials ever enter the Linux micro-VM.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::AbortHandle;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 96;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Host-side credential strategy injected when forwarding to an allowlisted
/// LLM upstream.
#[derive(Clone, Debug)]
pub enum ProviderAuth {
    /// Injects a single named header (for example `x-api-key` for Anthropic).
    Header {
        /// Header name.
        name: String,
        /// Secret value injected on the host.
        value: String,
    },
    /// Injects `Authorization: Bearer <token>`.
    Bearer(String),
    /// Dynamically resolves and refreshes the Codex CLI login from the host's
    /// `~/.codex/auth.json` and injects `Authorization` + `ChatGPT-Account-Id`.
    CodexAuth,
    /// Forwards without injecting authentication headers (used by tests or
    /// unauthenticated local endpoints).
    None,
}

/// One allowlisted provider prefix mapped to a fixed upstream base URL.
#[derive(Clone, Debug)]
pub struct UpstreamRoute {
    /// Origin-form path prefix starting with `/` (for example `/anthropic`).
    pub prefix: String,
    /// Upstream base URL without trailing slash (for example `https://api.anthropic.com`).
    pub base_url: String,
    /// Host credential injected on every forwarded request.
    pub auth: ProviderAuth,
}

/// Configuration for the host-side LLM reverse proxy.
#[derive(Clone, Debug, Default)]
pub struct LlmProxyConfig {
    /// Allowlisted upstream routes.
    pub routes: Vec<UpstreamRoute>,
}

impl LlmProxyConfig {
    /// Builds default routes from host environment credentials and Codex login.
    ///
    /// - `ANTHROPIC_API_KEY` enables `/anthropic` → `https://api.anthropic.com`.
    /// - `OPENAI_API_KEY` enables `/openai` → `https://api.openai.com`.
    /// - `/codex` → `https://chatgpt.com/backend-api/codex` is registered when
    ///   a Codex login file exists on the host.
    #[must_use]
    pub fn from_environment() -> Self {
        let mut routes = Vec::new();
        if let Ok(key) = std::env::var("ANTHROPIC_API_KEY")
            && !key.trim().is_empty()
        {
            let base_url = std::env::var("ANSI_LLM_PROXY_ANTHROPIC_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "https://api.anthropic.com".to_owned());
            routes.push(UpstreamRoute {
                prefix: "/anthropic".to_owned(),
                base_url: base_url.trim_end_matches('/').to_owned(),
                auth: ProviderAuth::Header {
                    name: "x-api-key".to_owned(),
                    value: key.trim().to_owned(),
                },
            });
        }
        if let Ok(key) = std::env::var("OPENAI_API_KEY")
            && !key.trim().is_empty()
        {
            let base_url = std::env::var("ANSI_LLM_PROXY_OPENAI_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "https://api.openai.com".to_owned());
            routes.push(UpstreamRoute {
                prefix: "/openai".to_owned(),
                base_url: base_url.trim_end_matches('/').to_owned(),
                auth: ProviderAuth::Bearer(key.trim().to_owned()),
            });
        }
        if codex_login_exists() {
            let base_url = std::env::var("ANSI_LLM_PROXY_CODEX_URL")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".to_owned());
            routes.push(UpstreamRoute {
                prefix: "/codex".to_owned(),
                base_url: base_url.trim_end_matches('/').to_owned(),
                auth: ProviderAuth::CodexAuth,
            });
        }
        Self { routes }
    }

    /// Returns whether at least one provider route is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.routes.is_empty()
    }
}

fn codex_login_exists() -> bool {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".codex"))
        });
    codex_home.is_some_and(|dir| dir.join("auth.json").is_file())
}

/// Selects the host LLM proxy prefix (`/openai` or `/codex`) that matches
/// the host's configured OpenAI / Codex credentials.
#[must_use]
pub fn preferred_codex_proxy_prefix() -> &'static str {
    if std::env::var("OPENAI_API_KEY")
        .ok()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return "/openai";
    }
    if codex_login_exists() {
        return "/codex";
    }
    "/openai"
}

/// A running host-side allowlisted LLM reverse proxy on a private Unix socket.
pub struct LlmProxy {
    _directory: tempfile::TempDir,
    socket: PathBuf,
    task: AbortHandle,
}

impl LlmProxy {
    /// Starts the proxy on a private Unix socket under `/tmp` using the shared
    /// host I/O runtime.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the socket directory, HTTP client, or listener
    /// cannot be created.
    pub fn start(config: LlmProxyConfig) -> io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("ansi-llm-")
            .tempdir_in("/tmp")?;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = directory.path().join("proxy.sock");

        let client = reqwest::Client::builder()
            .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
            .build()
            .map_err(io::Error::other)?;
        let shared = Arc::new(ProxyState {
            routes: config.routes,
            client,
        });

        let runtime = crate::io_runtime::io_runtime()?;
        let _guard = runtime.enter();
        let std_listener = std::os::unix::net::UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener)?;
        let task = runtime
            .spawn(async move {
                loop {
                    let Ok((stream, _addr)) = listener.accept().await else {
                        break;
                    };
                    let state = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let _result = handle_connection(stream, state).await;
                    });
                }
            })
            .abort_handle();

        Ok(Self {
            _directory: directory,
            socket,
            task,
        })
    }

    /// Returns the Unix domain socket path where the proxy accepts HTTP/1.1 requests.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for LlmProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ProxyState {
    routes: Vec<UpstreamRoute>,
    client: reqwest::Client,
}

struct ParsedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn handle_connection(mut stream: UnixStream, state: Arc<ProxyState>) -> io::Result<()> {
    let request =
        match tokio::time::timeout(REQUEST_READ_TIMEOUT, read_http_request(&mut stream)).await {
            Ok(Ok(req)) => req,
            Ok(Err((status, msg))) => {
                write_error_json(&mut stream, status, &msg).await?;
                return Ok(());
            }
            Err(_) => {
                write_error_json(&mut stream, 408, "request timed out").await?;
                return Ok(());
            }
        };

    if request.method.eq_ignore_ascii_case("CONNECT") || !request.target.starts_with('/') {
        write_error_json(&mut stream, 403, "proxy only accepts origin-form paths").await?;
        return Ok(());
    }
    let path_only = request
        .target
        .split_once('?')
        .map_or(request.target.as_str(), |(path, _)| path);
    if has_dot_segments(path_only) {
        write_error_json(&mut stream, 403, "path traversal is forbidden").await?;
        return Ok(());
    }

    let Some((route, upstream_url)) = resolve_route(&state.routes, &request.target) else {
        write_error_json(
            &mut stream,
            403,
            "destination is not allowlisted by the host LLM proxy",
        )
        .await?;
        return Ok(());
    };

    let method = match reqwest::Method::from_bytes(request.method.as_bytes()) {
        Ok(method) => method,
        Err(_) => {
            write_error_json(&mut stream, 400, "invalid HTTP method").await?;
            return Ok(());
        }
    };

    let mut builder = state.client.request(method, &upstream_url);
    for (name, value) in &request.headers {
        if is_stripped_request_header(name) {
            continue;
        }
        builder = builder.header(name.as_str(), value.as_str());
    }

    match &route.auth {
        ProviderAuth::Header { name, value } => {
            builder = builder.header(name.as_str(), value.as_str());
        }
        ProviderAuth::Bearer(token) => {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        ProviderAuth::CodexAuth => {
            match tokio::task::spawn_blocking(crate::codex_credentials).await {
                Ok(Ok(creds)) => {
                    for (name, value) in ansi_agent::codex_request_headers(&creds, "ansi-llm-proxy")
                    {
                        if name.eq_ignore_ascii_case("authorization")
                            || name.eq_ignore_ascii_case("chatgpt-account-id")
                        {
                            builder = builder.header(name.as_str(), value.as_str());
                        }
                    }
                }
                Ok(Err(error)) => {
                    write_error_json(&mut stream, 401, &error.to_string()).await?;
                    return Ok(());
                }
                Err(error) => {
                    write_error_json(&mut stream, 500, &error.to_string()).await?;
                    return Ok(());
                }
            }
        }
        ProviderAuth::None => {}
    }

    if !request.body.is_empty() {
        builder = builder.body(request.body);
    }

    let mut upstream = match builder.send().await {
        Ok(response) => response,
        Err(error) => {
            write_error_json(
                &mut stream,
                502,
                &format!("upstream request failed: {error}"),
            )
            .await?;
            return Ok(());
        }
    };

    let status = upstream.status();
    let reason = status.canonical_reason().unwrap_or("OK");
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", status.as_u16());
    for (name, value) in upstream.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "content-length"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailers"
                | "upgrade"
        ) {
            continue;
        }
        if let Ok(text) = value.to_str() {
            head.push_str(&format!("{}: {text}\r\n", name.as_str()));
        }
    }
    head.push_str("transfer-encoding: chunked\r\nconnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    while let Some(chunk) = upstream.chunk().await.map_err(io::Error::other)? {
        if chunk.is_empty() {
            continue;
        }
        let header = format!("{:x}\r\n", chunk.len());
        stream.write_all(header.as_bytes()).await?;
        stream.write_all(&chunk).await?;
        stream.write_all(b"\r\n").await?;
        stream.flush().await?;
    }
    stream.write_all(b"0\r\n\r\n").await?;
    stream.flush().await
}

fn resolve_route<'a>(
    routes: &'a [UpstreamRoute],
    target: &str,
) -> Option<(&'a UpstreamRoute, String)> {
    let mut best: Option<(&UpstreamRoute, &str)> = None;
    for route in routes {
        let prefix = route.prefix.trim_end_matches('/');
        if prefix.is_empty() {
            continue;
        }
        if let Some(rest) = target.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'))
            && best.is_none_or(|(prev, _)| prefix.len() > prev.prefix.len())
        {
            best = Some((route, rest));
        }
    }
    let (route, rest) = best?;
    let base = route.base_url.trim_end_matches('/');
    Some((route, format!("{base}{rest}")))
}

fn has_dot_segments(path: &str) -> bool {
    path.split('/').any(|segment| {
        segment == ".."
            || segment.eq_ignore_ascii_case("%2e%2e")
            || segment.eq_ignore_ascii_case(".%2e")
            || segment.eq_ignore_ascii_case("%2e.")
    })
}

fn is_stripped_request_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "content-length"
            | "transfer-encoding"
            | "te"
            | "trailers"
            | "upgrade"
            | "authorization"
            | "x-api-key"
            | "chatgpt-account-id"
            | "proxy-authorization"
            | "proxy-connection"
    )
}

async fn write_error_json(stream: &mut UnixStream, status: u16, message: &str) -> io::Result<()> {
    let body = serde_json::to_vec(&json!({ "error": message })).unwrap_or_default();
    let reason = match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}

async fn read_http_request(stream: &mut UnixStream) -> Result<ParsedRequest, (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((431, "request headers too large".to_owned()));
        }
        let count = stream
            .read(&mut temp)
            .await
            .map_err(|error| (400, error.to_string()))?;
        if count == 0 {
            return Err((400, "unexpected EOF".to_owned()));
        }
        buf.extend_from_slice(&temp[..count]);
    };

    let header_text = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| (400, "request headers are not UTF-8".to_owned()))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| (400, "missing request line".to_owned()))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP method".to_owned()))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| (400, "missing request target".to_owned()))?
        .to_owned();
    let _version = parts
        .next()
        .ok_or_else(|| (400, "missing HTTP version".to_owned()))?;

    let mut headers = Vec::new();
    let mut lookup = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if headers.len() >= MAX_HEADERS {
            return Err((431, "too many headers".to_owned()));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err((400, "malformed header line".to_owned()));
        };
        let key = name.trim().to_owned();
        let val = value.trim().to_owned();
        lookup.insert(key.to_ascii_lowercase(), val.clone());
        headers.push((key, val));
    }

    let is_chunked = lookup.get("transfer-encoding").is_some_and(|value| {
        value
            .split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
    });
    let body_start = header_end + 4;
    let body = if is_chunked {
        read_chunked_body(stream, buf[body_start..].to_vec()).await?
    } else {
        let content_length = lookup
            .get("content-length")
            .map(|value| {
                value
                    .parse::<usize>()
                    .map_err(|_| (400, "invalid Content-Length".to_owned()))
            })
            .transpose()?
            .unwrap_or(0);
        if content_length > MAX_BODY_BYTES {
            return Err((413, "request body exceeds maximum size".to_owned()));
        }
        let mut body = Vec::with_capacity(content_length);
        if buf.len() > body_start {
            let take = (buf.len() - body_start).min(content_length);
            body.extend_from_slice(&buf[body_start..body_start + take]);
        }
        while body.len() < content_length {
            let remaining = content_length - body.len();
            let read_len = remaining.min(temp.len());
            let count = stream
                .read(&mut temp[..read_len])
                .await
                .map_err(|error| (400, error.to_string()))?;
            if count == 0 {
                return Err((400, "truncated request body".to_owned()));
            }
            body.extend_from_slice(&temp[..count]);
        }
        body
    };

    Ok(ParsedRequest {
        method,
        target,
        headers,
        body,
    })
}

async fn read_chunked_body(
    stream: &mut UnixStream,
    mut buf: Vec<u8>,
) -> Result<Vec<u8>, (u16, String)> {
    let mut body = Vec::new();
    let mut temp = [0u8; 4096];
    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            let count = stream
                .read(&mut temp)
                .await
                .map_err(|error| (400, error.to_string()))?;
            if count == 0 {
                return Err((400, "truncated chunked request".to_owned()));
            }
            buf.extend_from_slice(&temp[..count]);
        };
        let size_text = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| (400, "invalid chunk size".to_owned()))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| (400, "invalid chunk hex size".to_owned()))?;
        buf.drain(..line_end + 2);
        if size == 0 {
            return Ok(body);
        }
        if body.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err((413, "chunked request body exceeds maximum size".to_owned()));
        }
        while buf.len() < size + 2 {
            let count = stream
                .read(&mut temp)
                .await
                .map_err(|error| (400, error.to_string()))?;
            if count == 0 {
                return Err((400, "truncated chunk payload".to_owned()));
            }
            buf.extend_from_slice(&temp[..count]);
        }
        body.extend_from_slice(&buf[..size]);
        if &buf[size..size + 2] != b"\r\n" {
            return Err((400, "missing chunk CRLF terminator".to_owned()));
        }
        buf.drain(..size + 2);
    }
}
