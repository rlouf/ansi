//! Host-side allowlisted HTTP/1.1 + SSE reverse proxy for LLM endpoints.
//!
//! Serves a private Unix domain socket that the VM controller relays from a
//! dedicated vsock channel. Requests are forwarded only to explicitly
//! allowlisted provider prefixes (`/anthropic`, `/openai`, `/codex`), with
//! real API keys or OAuth tokens injected on the host so neither general
//! network access nor provider credentials ever enter the Linux micro-VM.

#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_LENGTH, HeaderName};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::json;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::http_util::{
    ChannelBody, ResponseBody, connection_nominated_headers, json_response, read_limited_body,
    should_strip_hop_by_hop,
};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 96;
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const BODY_LIMIT_MESSAGE: &str = "request body exceeds maximum size";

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
            .redirect(reqwest::redirect::Policy::none())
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
                    tokio::spawn(serve_connection(stream, state));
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

async fn serve_connection(stream: UnixStream, state: Arc<ProxyState>) {
    let service = service_fn(move |request: Request<Incoming>| {
        let state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(handle_request(request, state).await) }
    });
    let _ = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(REQUEST_READ_TIMEOUT)
        .max_headers(MAX_HEADERS)
        .max_buf_size(MAX_HEADER_BYTES)
        .serve_connection(TokioIo::new(stream), service)
        .await;
}

async fn handle_request(
    request: Request<Incoming>,
    state: Arc<ProxyState>,
) -> Response<ResponseBody> {
    let (parts, body) = request.into_parts();

    if parts.method == Method::CONNECT
        || parts.uri.scheme().is_some()
        || parts.uri.authority().is_some()
    {
        return error_response(
            StatusCode::FORBIDDEN,
            "proxy only accepts origin-form paths",
        );
    }

    let Some(path_and_query) = parts.uri.path_and_query() else {
        return error_response(
            StatusCode::FORBIDDEN,
            "proxy only accepts origin-form paths",
        );
    };
    let target = path_and_query.as_str();
    if !target.starts_with('/') {
        return error_response(
            StatusCode::FORBIDDEN,
            "proxy only accepts origin-form paths",
        );
    }
    if has_dot_segments(path_and_query.path()) {
        return error_response(StatusCode::FORBIDDEN, "path traversal is forbidden");
    }

    let Some((route, upstream_url)) = resolve_route(&state.routes, target) else {
        return error_response(
            StatusCode::FORBIDDEN,
            "destination is not allowlisted by the host LLM proxy",
        );
    };

    let body_bytes = match read_limited_body(
        body,
        MAX_BODY_BYTES,
        REQUEST_READ_TIMEOUT,
        BODY_LIMIT_MESSAGE,
    )
    .await
    {
        Ok(bytes) => bytes,
        Err((status, msg)) => return error_response(status, &msg),
    };

    let req_nominated = connection_nominated_headers(&parts.headers);
    let mut builder = state.client.request(parts.method, &upstream_url);
    for (name, value) in &parts.headers {
        if should_strip_hop_by_hop(name, &req_nominated)
            || is_stripped_request_header(name, &route.auth)
        {
            continue;
        }
        builder = builder.header(name, value);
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
                    return error_response(StatusCode::UNAUTHORIZED, &error.to_string());
                }
                Err(error) => {
                    return error_response(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
                }
            }
        }
        ProviderAuth::None => {}
    }

    if !body_bytes.is_empty() {
        builder = builder.body(body_bytes);
    }

    let mut upstream = match builder.send().await {
        Ok(response) => response,
        Err(error) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("upstream request failed: {error}"),
            );
        }
    };

    let status = upstream.status();
    let upstream_headers = upstream.headers().clone();

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(16);
    tokio::spawn(async move {
        loop {
            match upstream.chunk().await {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = tx.send(Err(io::Error::other(error))).await;
                    break;
                }
            }
        }
    });

    let resp_nominated = connection_nominated_headers(&upstream_headers);
    let mut response = Response::new(ChannelBody(rx).boxed());
    *response.status_mut() = status;
    for (name, value) in &upstream_headers {
        if should_strip_hop_by_hop(name, &resp_nominated) || name == CONTENT_LENGTH {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }
    response
}

fn resolve_route<'a>(
    routes: &'a [UpstreamRoute],
    target: &str,
) -> Option<(&'a UpstreamRoute, String)> {
    let mut best: Option<(&UpstreamRoute, usize, &str)> = None;
    for route in routes {
        let prefix = route.prefix.trim_end_matches('/');
        if prefix.is_empty() {
            continue;
        }
        if let Some(rest) = target.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('?'))
            && best.is_none_or(|(_, prev_len, _)| prefix.len() > prev_len)
        {
            best = Some((route, prefix.len(), rest));
        }
    }
    let (route, _, rest) = best?;
    let base = route.base_url.trim_end_matches('/');
    Some((route, format!("{base}{rest}")))
}

fn has_dot_segments(path: &str) -> bool {
    path.split('/').any(|segment| {
        segment == ".."
            || segment.contains('\\')
            || segment.eq_ignore_ascii_case("%2e%2e")
            || segment.eq_ignore_ascii_case(".%2e")
            || segment.eq_ignore_ascii_case("%2e.")
    })
}

fn is_stripped_request_header(name: &HeaderName, auth: &ProviderAuth) -> bool {
    if let ProviderAuth::Header {
        name: auth_header, ..
    } = auth
        && name.as_str().eq_ignore_ascii_case(auth_header)
    {
        return true;
    }
    matches!(
        name.as_str(),
        "host" | "content-length" | "authorization" | "x-api-key" | "chatgpt-account-id"
    )
}

fn error_response(status: StatusCode, message: &str) -> Response<ResponseBody> {
    json_response(status, &json!({ "error": message }))
}
