//! Thin HTTP/1.1 + SSE bridge layered as a pure 9P client on top of the
//! runtime's 9P root socket (Plan 9 `httpd` style).
//!
//! Routes:
//! - `POST /events/<type>` — writes a fact to `journal/publish` over 9P
//!   (optional `Idempotency-Key`, `X-Ansi-Caused-By`, `X-Ansi-Session`,
//!   `X-Ansi-Delivery`).
//! - `GET /events/stream?after=<cursor>` — Server-Sent Events stream reading
//!   `journal/stream` over 9P from `after`.
//! - `GET /consumers/<name>/cursor` & `PUT /consumers/<name>/cursor` —
//!   reads `consumers/<name>/cursor` and writes `consumers/<name>/ctl` over 9P.
//! - `POST /hooks/<plugin>` — verifies and ingests a declarative plugin
//!   webhook via `journal/publish` over 9P.
//! - `ANY /hooks/<plugin>[/*]` — reverse-proxies to `ANSI_HOOK_SOCKET` when
//!   a plugin declares `listener.http: true`.

mod hmac;
mod proxy;
mod sse;
#[cfg(test)]
mod tests;
mod webhooks;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ansi_ninep::Client;
use http::header::AUTHORIZATION;
use http::{HeaderMap, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::RuntimeError;
use crate::http_util::{ResponseBody, json_response, read_limited_body};
use crate::plugins::LazyPluginService;
use crate::project_config::HttpConfig;

use hmac::constant_time_eq;
use proxy::proxy_to_unix_socket;
use sse::serve_sse;
use webhooks::handle_declarative_webhook;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 64;
const BODY_LIMIT_MESSAGE: &str = "request body exceeds max_body_bytes";

/// A running HTTP/SSE bridge acting as a 9P client over the runtime's root socket.
pub(crate) struct HttpBridge {
    local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl HttpBridge {
    pub(crate) async fn start(
        ninep_socket: PathBuf,
        workspace: PathBuf,
        plugins: Arc<LazyPluginService>,
        config: HttpConfig,
        hook_sockets: BTreeMap<String, PathBuf>,
    ) -> Result<Self, RuntimeError> {
        let token = match &config.token_env {
            Some(env_name) => {
                let value = std::env::var(env_name).map_err(|_| {
                    RuntimeError::new(format!(
                        "[http] token_env {env_name:?} is not set in the environment"
                    ))
                })?;
                if value.trim().is_empty() {
                    return Err(RuntimeError::new(format!(
                        "[http] token_env {env_name:?} is empty"
                    )));
                }
                Some(value)
            }
            None => None,
        };

        let listener = TcpListener::bind(&config.bind).await.map_err(|error| {
            RuntimeError::new(format!(
                "cannot bind [http] listener on {:?}: {error}",
                config.bind
            ))
        })?;
        let local_addr = listener.local_addr().map_err(|error| {
            RuntimeError::new(format!("cannot read [http] listener address: {error}"))
        })?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shared = Arc::new(BridgeContext {
            ninep_socket,
            workspace,
            plugins,
            token,
            max_body_bytes: config.max_body_bytes,
            timeout: Duration::from_millis(config.request_timeout_ms.max(100)),
            hook_sockets,
            shutdown: shutdown_tx.clone(),
        });

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let ctx = Arc::clone(&shared);
                        tokio::spawn(serve_connection(stream, ctx));
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            shutdown_tx,
            task: Some(task),
        })
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) async fn shutdown(mut self) {
        self.shutdown_tx.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

pub(super) struct BridgeContext {
    pub(super) ninep_socket: PathBuf,
    pub(super) workspace: PathBuf,
    pub(super) plugins: Arc<LazyPluginService>,
    token: Option<String>,
    max_body_bytes: usize,
    pub(super) timeout: Duration,
    hook_sockets: BTreeMap<String, PathBuf>,
    shutdown: watch::Sender<bool>,
}

async fn serve_connection(stream: TcpStream, ctx: Arc<BridgeContext>) {
    let mut shutdown_rx = ctx.shutdown.subscribe();
    let timeout = ctx.timeout;
    let service = service_fn(move |request: Request<Incoming>| {
        let ctx = Arc::clone(&ctx);
        async move { Ok::<_, Infallible>(handle_request(request, ctx).await) }
    });
    let conn = server_http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(timeout)
        .max_headers(MAX_HEADERS)
        .max_buf_size(MAX_HEADER_BYTES)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(conn);

    tokio::select! {
        _ = &mut conn => {}
        _ = shutdown_rx.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

async fn handle_request(
    request: Request<Incoming>,
    ctx: Arc<BridgeContext>,
) -> Response<ResponseBody> {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path();
    let query = parts.uri.query();

    // 1. SSE event stream: GET /events/stream?after=<cursor>&types=<csv-globs>
    if parts.method == Method::GET && path == "/events/stream" {
        if !check_bearer(&parts.headers, ctx.token.as_deref()) {
            return json_response(StatusCode::UNAUTHORIZED, &json!({"error": "unauthorized"}));
        }
        let after = parse_query_param(query, "after")
            .or_else(|| header_str(&parts.headers, "last-event-id"))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let type_patterns: Vec<ansi_dispatch::EventPattern> = parse_query_param(query, "types")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|segment| !segment.is_empty())
                    .map(ansi_dispatch::EventPattern::new)
                    .collect()
            })
            .unwrap_or_default();
        return serve_sse(
            ctx.ninep_socket.clone(),
            after,
            type_patterns,
            ctx.shutdown.subscribe(),
        )
        .await;
    }

    // 2. Event ingestion: POST /events/<type>
    if parts.method == Method::POST
        && let Some(event_type) = path.strip_prefix("/events/")
    {
        if !check_bearer(&parts.headers, ctx.token.as_deref()) {
            return json_response(StatusCode::UNAUTHORIZED, &json!({"error": "unauthorized"}));
        }
        let body = match read_limited_body(
            body,
            ctx.max_body_bytes,
            ctx.timeout,
            BODY_LIMIT_MESSAGE,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err((status, msg)) => return json_response(status, &json!({"error": msg})),
        };
        return handle_event_post(&ctx, event_type, &parts.headers, &body).await;
    }

    // 3. Consumer cursors: GET / PUT /consumers/<name>/cursor
    if let Some(rest) = path.strip_prefix("/consumers/")
        && let Some(consumer) = rest.strip_suffix("/cursor")
        && !consumer.contains('/')
    {
        if !check_bearer(&parts.headers, ctx.token.as_deref()) {
            return json_response(StatusCode::UNAUTHORIZED, &json!({"error": "unauthorized"}));
        }
        return handle_consumer_cursor(&ctx, consumer, &parts.method, body).await;
    }

    // 4. Plugin webhooks & listener HTTP proxy: /hooks/<plugin>[/*]
    if let Some(rest) = path.strip_prefix("/hooks/") {
        let (plugin_name, subpath) = match rest.split_once('/') {
            Some((name, tail)) => (name, format!("/{tail}")),
            None => (rest, "/".to_owned()),
        };
        if plugin_name.is_empty() {
            return json_response(StatusCode::NOT_FOUND, &json!({"error": "not found"}));
        }
        if let Some(socket_path) = ctx.hook_sockets.get(plugin_name) {
            let body =
                match read_limited_body(body, ctx.max_body_bytes, ctx.timeout, BODY_LIMIT_MESSAGE)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err((status, msg)) => return json_response(status, &json!({"error": msg})),
                };
            return proxy_to_unix_socket(
                socket_path,
                &subpath,
                query,
                &parts.method,
                &parts.headers,
                body,
                ctx.timeout,
            )
            .await;
        }
        if parts.method == Method::POST && subpath == "/" {
            let body =
                match read_limited_body(body, ctx.max_body_bytes, ctx.timeout, BODY_LIMIT_MESSAGE)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err((status, msg)) => return json_response(status, &json!({"error": msg})),
                };
            return handle_declarative_webhook(&ctx, plugin_name, &parts.headers, &body).await;
        }
    }

    json_response(StatusCode::NOT_FOUND, &json!({"error": "not found"}))
}

async fn handle_event_post(
    ctx: &BridgeContext,
    event_type: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Response<ResponseBody> {
    if event_type.is_empty() || event_type.contains('/') {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": "invalid event type"}),
        );
    }
    let payload: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": "event body must be a JSON object"}),
                );
            }
            Err(error) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": format!("invalid JSON body: {error}")}),
                );
            }
        }
    };

    let mut fact = Map::new();
    fact.insert("type".to_owned(), Value::String(event_type.to_owned()));
    fact.insert("payload".to_owned(), Value::Object(payload));
    fact.insert(
        "source".to_owned(),
        Value::String(
            header_str(headers, "x-ansi-source")
                .unwrap_or("http")
                .to_owned(),
        ),
    );
    if let Some(key) = header_str(headers, "idempotency-key")
        && !key.is_empty()
    {
        fact.insert("idempotency_key".to_owned(), Value::String(key.to_owned()));
    }
    if let Some(caused_by) = header_str(headers, "x-ansi-caused-by")
        && !caused_by.is_empty()
    {
        fact.insert("caused_by".to_owned(), Value::String(caused_by.to_owned()));
    }
    if let Some(session_id) = header_str(headers, "x-ansi-session")
        && !session_id.is_empty()
    {
        fact.insert(
            "session_id".to_owned(),
            Value::String(session_id.to_owned()),
        );
    }
    if let Some(delivery) = header_str(headers, "x-ansi-delivery")
        && !delivery.is_empty()
    {
        fact.insert("delivery".to_owned(), Value::String(delivery.to_owned()));
    }

    match ninep_publish(&ctx.ninep_socket, fact, ctx.timeout).await {
        Ok(result) => {
            let status = if result["inserted"].as_bool() == Some(true) {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            json_response(status, &result)
        }
        Err(error) => json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": error.to_string()}),
        ),
    }
}

async fn handle_consumer_cursor(
    ctx: &BridgeContext,
    consumer: &str,
    method: &Method,
    body: Incoming,
) -> Response<ResponseBody> {
    match *method {
        Method::GET => {
            let path = format!("consumers/{consumer}/cursor");
            match ninep_read_json(&ctx.ninep_socket, &path, ctx.timeout).await {
                Ok(doc) => json_response(StatusCode::OK, &doc),
                Err(error) => json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": error.to_string()}),
                ),
            }
        }
        Method::PUT => {
            let body =
                match read_limited_body(body, ctx.max_body_bytes, ctx.timeout, BODY_LIMIT_MESSAGE)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err((status, msg)) => return json_response(status, &json!({"error": msg})),
                };
            let body_str = String::from_utf8_lossy(&body);
            let trimmed = body_str.trim();
            let cursor = if let Ok(n) = trimmed.parse::<u64>() {
                n
            } else if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
                && let Some(n) = map.get("cursor").and_then(Value::as_u64)
            {
                n
            } else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": "body must be a cursor integer or {\"cursor\": N}"}),
                );
            };
            let path = format!("consumers/{consumer}/ctl");
            let line = format!("{{\"cursor\":{cursor}}}\n").into_bytes();
            match ninep_call_json(&ctx.ninep_socket, &path, line, ctx.timeout).await {
                Ok(doc) => json_response(StatusCode::OK, &doc),
                Err(error) => json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": error.to_string()}),
                ),
            }
        }
        _ => json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({"error": "method not allowed"}),
        ),
    }
}

pub(super) async fn ninep_publish(
    socket: &Path,
    fact: Map<String, Value>,
    timeout: Duration,
) -> io::Result<Value> {
    let mut bytes = serde_json::to_vec(&Value::Object(fact)).map_err(io::Error::other)?;
    bytes.push(b'\n');
    ninep_call_json(socket, "journal/publish", bytes, timeout).await
}

async fn ninep_call_json(
    socket: &Path,
    path: &str,
    line: Vec<u8>,
    timeout: Duration,
) -> io::Result<Value> {
    let socket = socket.to_path_buf();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = Client::attach(&socket, "")?;
        client.set_reply_timeout(Some(timeout))?;
        let reply = client.call(&path, &line)?;
        serde_json::from_slice(&reply).map_err(io::Error::other)
    })
    .await
    .map_err(io::Error::other)?
}

async fn ninep_read_json(socket: &Path, path: &str, timeout: Duration) -> io::Result<Value> {
    let socket = socket.to_path_buf();
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut client = Client::attach(&socket, "")?;
        client.set_reply_timeout(Some(timeout))?;
        let bytes = client.read(&path)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    })
    .await
    .map_err(io::Error::other)?
}

pub(super) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

pub(super) fn check_bearer(headers: &HeaderMap, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let Some(auth) = values.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Some(token) = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
    else {
        return false;
    };
    constant_time_eq(token.trim().as_bytes(), expected.as_bytes())
}

fn parse_query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    let query = query?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}
