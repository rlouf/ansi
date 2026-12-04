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

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ansi_journal::Event;
use ansi_ninep::{Client, Interrupter};
use ansi_plugin::WebhookVerify;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{mpsc, watch};

use crate::RuntimeError;
use crate::plugins::{CredentialStore, InstalledPlugin, LazyPluginService};
use crate::project_config::HttpConfig;

use hmac::{constant_time_eq, hex_encode, hmac_sha256};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 64;
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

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
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, ctx).await;
                        });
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

struct BridgeContext {
    ninep_socket: PathBuf,
    workspace: PathBuf,
    plugins: Arc<LazyPluginService>,
    token: Option<String>,
    max_body_bytes: usize,
    timeout: Duration,
    hook_sockets: BTreeMap<String, PathBuf>,
    shutdown: watch::Sender<bool>,
}

struct HttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn handle_connection(mut stream: TcpStream, ctx: Arc<BridgeContext>) -> std::io::Result<()> {
    let request = match tokio::time::timeout(
        ctx.timeout,
        read_request(&mut stream, ctx.max_body_bytes),
    )
    .await
    {
        Ok(Ok(req)) => req,
        Ok(Err((status, msg))) => {
            write_json(&mut stream, status, &json!({"error": msg})).await?;
            return Ok(());
        }
        Err(_) => {
            write_json(&mut stream, 408, &json!({"error": "request timed out"})).await?;
            return Ok(());
        }
    };

    // 1. SSE event stream: GET /events/stream?after=<cursor>&types=<csv-globs>
    if request.method == "GET" && request.path == "/events/stream" {
        if !check_bearer(&request.headers, ctx.token.as_deref()) {
            write_json(&mut stream, 401, &json!({"error": "unauthorized"})).await?;
            return Ok(());
        }
        let after = parse_query_param(request.query.as_deref(), "after")
            .or_else(|| request.headers.get("last-event-id").map(String::as_str))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let type_patterns: Vec<ansi_dispatch::EventPattern> =
            parse_query_param(request.query.as_deref(), "types")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|segment| !segment.is_empty())
                        .map(ansi_dispatch::EventPattern::new)
                        .collect()
                })
                .unwrap_or_default();
        return serve_sse(
            stream,
            ctx.ninep_socket.clone(),
            after,
            type_patterns,
            ctx.shutdown.subscribe(),
        )
        .await;
    }

    // 2. Event ingestion: POST /events/<type>
    if request.method == "POST"
        && let Some(event_type) = request.path.strip_prefix("/events/")
    {
        if !check_bearer(&request.headers, ctx.token.as_deref()) {
            write_json(&mut stream, 401, &json!({"error": "unauthorized"})).await?;
            return Ok(());
        }
        return handle_event_post(&mut stream, &ctx, event_type, &request).await;
    }

    // 3. Consumer cursors: GET / PUT /consumers/<name>/cursor
    if let Some(rest) = request.path.strip_prefix("/consumers/")
        && let Some(consumer) = rest.strip_suffix("/cursor")
        && !consumer.contains('/')
    {
        if !check_bearer(&request.headers, ctx.token.as_deref()) {
            write_json(&mut stream, 401, &json!({"error": "unauthorized"})).await?;
            return Ok(());
        }
        return handle_consumer_cursor(&mut stream, &ctx, consumer, &request).await;
    }

    // 4. Plugin webhooks & listener HTTP proxy: /hooks/<plugin>[/*]
    if let Some(rest) = request.path.strip_prefix("/hooks/") {
        let (plugin_name, subpath) = match rest.split_once('/') {
            Some((name, tail)) => (name, format!("/{tail}")),
            None => (rest, "/".to_owned()),
        };
        if plugin_name.is_empty() {
            write_json(&mut stream, 404, &json!({"error": "not found"})).await?;
            return Ok(());
        }
        if let Some(socket_path) = ctx.hook_sockets.get(plugin_name) {
            return proxy_to_unix_socket(&mut stream, socket_path, &subpath, &request, ctx.timeout)
                .await;
        }
        if request.method == "POST" && subpath == "/" {
            return handle_declarative_webhook(&mut stream, &ctx, plugin_name, &request).await;
        }
    }

    write_json(&mut stream, 404, &json!({"error": "not found"})).await
}

async fn handle_event_post(
    stream: &mut TcpStream,
    ctx: &BridgeContext,
    event_type: &str,
    request: &HttpRequest,
) -> std::io::Result<()> {
    if event_type.is_empty() || event_type.contains('/') {
        return write_json(stream, 400, &json!({"error": "invalid event type"})).await;
    }
    let payload: Map<String, Value> = if request.body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                return write_json(
                    stream,
                    400,
                    &json!({"error": "event body must be a JSON object"}),
                )
                .await;
            }
            Err(error) => {
                return write_json(
                    stream,
                    400,
                    &json!({"error": format!("invalid JSON body: {error}")}),
                )
                .await;
            }
        }
    };

    let mut fact = Map::new();
    fact.insert("type".to_owned(), Value::String(event_type.to_owned()));
    fact.insert("payload".to_owned(), Value::Object(payload));
    fact.insert(
        "source".to_owned(),
        Value::String(
            request
                .headers
                .get("x-ansi-source")
                .cloned()
                .unwrap_or_else(|| "http".to_owned()),
        ),
    );
    if let Some(key) = request.headers.get("idempotency-key")
        && !key.is_empty()
    {
        fact.insert("idempotency_key".to_owned(), Value::String(key.clone()));
    }
    if let Some(caused_by) = request.headers.get("x-ansi-caused-by")
        && !caused_by.is_empty()
    {
        fact.insert("caused_by".to_owned(), Value::String(caused_by.clone()));
    }
    if let Some(session_id) = request.headers.get("x-ansi-session")
        && !session_id.is_empty()
    {
        fact.insert("session_id".to_owned(), Value::String(session_id.clone()));
    }
    if let Some(delivery) = request.headers.get("x-ansi-delivery")
        && !delivery.is_empty()
    {
        fact.insert("delivery".to_owned(), Value::String(delivery.clone()));
    }

    match ninep_publish(&ctx.ninep_socket, fact, ctx.timeout).await {
        Ok(result) => {
            let status = if result["inserted"].as_bool() == Some(true) {
                201
            } else {
                200
            };
            write_json(stream, status, &result).await
        }
        Err(error) => write_json(stream, 400, &json!({"error": error.to_string()})).await,
    }
}

async fn handle_consumer_cursor(
    stream: &mut TcpStream,
    ctx: &BridgeContext,
    consumer: &str,
    request: &HttpRequest,
) -> std::io::Result<()> {
    match request.method.as_str() {
        "GET" => {
            let path = format!("consumers/{consumer}/cursor");
            match ninep_read_json(&ctx.ninep_socket, &path, ctx.timeout).await {
                Ok(doc) => write_json(stream, 200, &doc).await,
                Err(error) => write_json(stream, 400, &json!({"error": error.to_string()})).await,
            }
        }
        "PUT" => {
            let body_str = String::from_utf8_lossy(&request.body);
            let trimmed = body_str.trim();
            let cursor = if let Ok(n) = trimmed.parse::<u64>() {
                n
            } else if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
                && let Some(n) = map.get("cursor").and_then(Value::as_u64)
            {
                n
            } else {
                return write_json(
                    stream,
                    400,
                    &json!({"error": "body must be a cursor integer or {\"cursor\": N}"}),
                )
                .await;
            };
            let path = format!("consumers/{consumer}/ctl");
            let line = format!("{{\"cursor\":{cursor}}}\n").into_bytes();
            match ninep_call_json(&ctx.ninep_socket, &path, line, ctx.timeout).await {
                Ok(doc) => write_json(stream, 200, &doc).await,
                Err(error) => write_json(stream, 400, &json!({"error": error.to_string()})).await,
            }
        }
        _ => write_json(stream, 405, &json!({"error": "method not allowed"})).await,
    }
}

async fn handle_declarative_webhook(
    stream: &mut TcpStream,
    ctx: &BridgeContext,
    plugin_name: &str,
    request: &HttpRequest,
) -> std::io::Result<()> {
    let installed = match ctx.plugins.installed_for_workspace(Some(&ctx.workspace)) {
        Ok(plugins) => plugins,
        Err(error) => {
            return write_json(stream, 500, &json!({"error": error.to_string()})).await;
        }
    };
    let Some(plugin) = installed
        .into_iter()
        .find(|p| p.manifest.name.as_str() == plugin_name)
    else {
        return write_json(stream, 404, &json!({"error": "unknown webhook plugin"})).await;
    };
    let Some(webhook) = &plugin.manifest.webhook else {
        return write_json(stream, 404, &json!({"error": "plugin declares no webhook"})).await;
    };

    if let Err((status, message)) = verify_webhook(&plugin, &webhook.verify, request) {
        return write_json(stream, status, &json!({"error": message})).await;
    }

    let event_type = match expand_header_template(&webhook.event, &request.headers) {
        Ok(event_type) if !event_type.trim().is_empty() => event_type,
        Ok(_) => {
            return write_json(
                stream,
                400,
                &json!({"error": "resolved event type is empty"}),
            )
            .await;
        }
        Err(missing) => {
            return write_json(
                stream,
                400,
                &json!({"error": format!("missing webhook header {missing:?}")}),
            )
            .await;
        }
    };
    let idempotency_key = match &webhook.idempotency {
        Some(template) => match expand_header_template(template, &request.headers) {
            Ok(key) if !key.trim().is_empty() => Some(key),
            _ => None,
        },
        None => None,
    };

    let payload: Map<String, Value> = if request.body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => map,
            Ok(other) => {
                let mut map = Map::new();
                map.insert("body".to_owned(), other);
                map
            }
            Err(error) => {
                return write_json(
                    stream,
                    400,
                    &json!({"error": format!("invalid webhook JSON body: {error}")}),
                )
                .await;
            }
        }
    };

    let mut fact = Map::new();
    fact.insert("type".to_owned(), Value::String(event_type));
    fact.insert("payload".to_owned(), Value::Object(payload));
    fact.insert(
        "source".to_owned(),
        Value::String(format!("webhook:{plugin_name}")),
    );
    if let Some(key) = idempotency_key {
        fact.insert("idempotency_key".to_owned(), Value::String(key));
    }

    match ninep_publish(&ctx.ninep_socket, fact, ctx.timeout).await {
        Ok(result) => write_json(stream, 200, &result).await,
        Err(error) => write_json(stream, 400, &json!({"error": error.to_string()})).await,
    }
}

fn verify_webhook(
    plugin: &InstalledPlugin,
    verify: &WebhookVerify,
    request: &HttpRequest,
) -> Result<(), (u16, String)> {
    match verify {
        WebhookVerify::None => Ok(()),
        WebhookVerify::Bearer => {
            let secret = load_webhook_secret(plugin.manifest.name.as_str())?;
            if check_bearer(&request.headers, Some(&secret)) {
                Ok(())
            } else {
                Err((401, "invalid webhook bearer token".to_owned()))
            }
        }
        WebhookVerify::HmacSha256 { header, prefix } => {
            let secret = load_webhook_secret(plugin.manifest.name.as_str())?;
            let Some(raw_sig) = request.headers.get(header) else {
                return Err((401, format!("missing signature header {header:?}")));
            };
            let provided = match prefix {
                Some(prefix) => raw_sig
                    .strip_prefix(prefix.as_str())
                    .ok_or_else(|| (401, format!("signature header missing prefix {prefix:?}")))?,
                None => raw_sig.as_str(),
            };
            let expected = hex_encode(&hmac_sha256(secret.as_bytes(), &request.body));
            if constant_time_eq(
                provided.to_ascii_lowercase().as_bytes(),
                expected.as_bytes(),
            ) {
                Ok(())
            } else {
                Err((401, "webhook signature mismatch".to_owned()))
            }
        }
    }
}

fn load_webhook_secret(plugin: &str) -> Result<String, (u16, String)> {
    let Some(store) = CredentialStore::default_location() else {
        return Err((
            500,
            "credential store unavailable (HOME not set)".to_owned(),
        ));
    };
    match store.read_webhook_secret(plugin) {
        Ok(Some(secret)) => Ok(secret),
        Ok(None) => Err((
            401,
            format!(
                "no webhook secret configured for plugin {plugin}; run: ansi plugins connect {plugin}"
            ),
        )),
        Err(error) => Err((500, error.to_string())),
    }
}

/// Expands `{header:<name>}` placeholders against lowercased request headers.
fn expand_header_template(
    template: &str,
    headers: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{header:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "{header:".len()..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let header_name = after[..end].trim().to_ascii_lowercase();
        let Some(value) = headers.get(&header_name) else {
            return Err(header_name);
        };
        out.push_str(value.trim());
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

async fn ninep_publish(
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

struct InterruptOnDrop(Interrupter);

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        self.0.interrupt();
    }
}

async fn serve_sse(
    mut stream: TcpStream,
    ninep_socket: PathBuf,
    after: u64,
    type_patterns: Vec<ansi_dispatch::EventPattern>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let (mut client, interrupter, fid) = tokio::task::spawn_blocking(move || {
        let mut client = Client::attach(&ninep_socket, "")?;
        let interrupter = client.interrupter()?;
        let fid = client.open_for_reading("journal/stream")?;
        Ok::<_, io::Error>((client, interrupter, fid))
    })
    .await
    .map_err(io::Error::other)??;
    let _guard = InterruptOnDrop(interrupter);

    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n",
        )
        .await?;
    stream.flush().await?;

    let (tx, mut rx) = mpsc::channel::<String>(64);
    tokio::task::spawn_blocking(move || {
        let mut offset = after;
        let mut pending = Vec::new();
        loop {
            let chunk = match client.read_fid_at(&fid, offset) {
                Ok(chunk) if !chunk.is_empty() => chunk,
                _ => break,
            };
            offset = offset.saturating_add(chunk.len() as u64);
            pending.extend_from_slice(&chunk);
            while let Some(newline) = pending.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = pending.drain(..=newline).collect();
                let Ok(line) = String::from_utf8(line_bytes) else {
                    continue;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if tx.blocking_send(trimmed.to_owned()).is_err() {
                    let _ = client.close(fid);
                    return;
                }
            }
        }
        let _ = client.close(fid);
    });

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => return Ok(()),
            item = rx.recv() => {
                let Some(line) = item else {
                    return Ok(());
                };
                let Ok(event) = serde_json::from_str::<Event>(&line) else {
                    continue;
                };
                if !type_patterns.is_empty()
                    && !type_patterns.iter().any(|pattern| pattern.matches(&event))
                {
                    continue;
                }
                let id = event.cursor.unwrap_or(after);
                let frame = format!("id: {id}\nevent: {}\ndata: {line}\n\n", event.event_type);
                stream.write_all(frame.as_bytes()).await?;
                stream.flush().await?;
            }
            _ = tokio::time::sleep(SSE_KEEPALIVE_INTERVAL) => {
                stream.write_all(b": keepalive\n\n").await?;
                stream.flush().await?;
            }
        }
    }
}

async fn proxy_to_unix_socket(
    client: &mut TcpStream,
    socket_path: &Path,
    subpath: &str,
    request: &HttpRequest,
    timeout: Duration,
) -> std::io::Result<()> {
    let mut upstream = match tokio::time::timeout(timeout, UnixStream::connect(socket_path)).await {
        Ok(Ok(stream)) => stream,
        _ => {
            return write_json(
                client,
                502,
                &json!({"error": "plugin HTTP listener is unavailable"}),
            )
            .await;
        }
    };

    let target = match &request.query {
        Some(q) => format!("{subpath}?{q}"),
        None => subpath.to_owned(),
    };
    let mut raw = format!("{} {target} HTTP/1.1\r\n", request.method);
    for (key, value) in &request.headers {
        if key == "connection" || key == "transfer-encoding" || key == "content-length" {
            continue;
        }
        raw.push_str(&format!("{key}: {value}\r\n"));
    }
    raw.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        request.body.len()
    ));
    upstream.write_all(raw.as_bytes()).await?;
    upstream.write_all(&request.body).await?;
    upstream.flush().await?;

    let mut response = Vec::new();
    match tokio::time::timeout(timeout, upstream.read_to_end(&mut response)).await {
        Ok(Ok(_)) if !response.is_empty() => {
            client.write_all(&response).await?;
            client.flush().await
        }
        _ => {
            write_json(
                client,
                502,
                &json!({"error": "plugin HTTP listener returned no response"}),
            )
            .await
        }
    }
}

fn check_bearer(headers: &BTreeMap<String, String>, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(auth) = headers.get("authorization") else {
        return false;
    };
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

async fn read_request(
    stream: &mut TcpStream,
    max_body_bytes: usize,
) -> Result<HttpRequest, (u16, String)> {
    let mut buf = Vec::with_capacity(4096);
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err((431, "request headers too large".to_owned()));
        }
        let n = stream
            .read(&mut temp)
            .await
            .map_err(|error| (400, error.to_string()))?;
        if n == 0 {
            return Err((400, "unexpected EOF".to_owned()));
        }
        buf.extend_from_slice(&temp[..n]);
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

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (target.clone(), None),
    };

    let mut headers = BTreeMap::new();
    let mut count = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        count += 1;
        if count > MAX_HEADERS {
            return Err((431, "too many headers".to_owned()));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err((400, "malformed header line".to_owned()));
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }

    let is_chunked = headers.get("transfer-encoding").is_some_and(|v| {
        v.split(',')
            .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
    });
    let body_start = header_end + 4;
    let body = if is_chunked {
        let initial = buf[body_start..].to_vec();
        read_chunked_body(stream, initial, max_body_bytes).await?
    } else {
        let content_length = headers
            .get("content-length")
            .map(|v| {
                v.parse::<usize>()
                    .map_err(|_| (400, "invalid Content-Length".to_owned()))
            })
            .transpose()?
            .unwrap_or(0);
        if content_length > max_body_bytes {
            return Err((413, "request body exceeds max_body_bytes".to_owned()));
        }
        let mut body = Vec::with_capacity(content_length);
        if buf.len() > body_start {
            let take = (buf.len() - body_start).min(content_length);
            body.extend_from_slice(&buf[body_start..body_start + take]);
        }
        while body.len() < content_length {
            let remaining = content_length - body.len();
            let read_len = remaining.min(temp.len());
            let n = stream
                .read(&mut temp[..read_len])
                .await
                .map_err(|error| (400, error.to_string()))?;
            if n == 0 {
                return Err((400, "truncated request body".to_owned()));
            }
            body.extend_from_slice(&temp[..n]);
        }
        body
    };

    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut buf: Vec<u8>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, (u16, String)> {
    let mut body = Vec::new();
    let mut pos = 0usize;
    let mut temp = [0u8; 4096];

    loop {
        let line_end = loop {
            if let Some(rel) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                break pos + rel;
            }
            if buf.len().saturating_sub(pos) > MAX_HEADER_BYTES {
                return Err((400, "chunk size line too long".to_owned()));
            }
            let n = stream
                .read(&mut temp)
                .await
                .map_err(|error| (400, error.to_string()))?;
            if n == 0 {
                return Err((400, "truncated chunked request body".to_owned()));
            }
            buf.extend_from_slice(&temp[..n]);
        };

        let size_line = std::str::from_utf8(&buf[pos..line_end])
            .map_err(|_| (400, "invalid chunk size line".to_owned()))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| (400, "invalid chunk size".to_owned()))?;
        pos = line_end + 2;

        if chunk_size == 0 {
            // Drain any optional trailer headers until empty CRLF line (if already buffered or arriving).
            loop {
                if let Some(rel) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                    if rel == 0 {
                        return Ok(body);
                    }
                    pos += rel + 2;
                    continue;
                }
                let n = stream
                    .read(&mut temp)
                    .await
                    .map_err(|error| (400, error.to_string()))?;
                if n == 0 {
                    return Ok(body);
                }
                buf.extend_from_slice(&temp[..n]);
            }
        }

        if body.len().saturating_add(chunk_size) > max_body_bytes {
            return Err((413, "request body exceeds max_body_bytes".to_owned()));
        }

        let needed = pos.saturating_add(chunk_size).saturating_add(2);
        while buf.len() < needed {
            let n = stream
                .read(&mut temp)
                .await
                .map_err(|error| (400, error.to_string()))?;
            if n == 0 {
                return Err((400, "truncated chunk data".to_owned()));
            }
            buf.extend_from_slice(&temp[..n]);
        }
        if &buf[pos + chunk_size..pos + chunk_size + 2] != b"\r\n" {
            return Err((400, "missing CRLF after chunk data".to_owned()));
        }
        body.extend_from_slice(&buf[pos..pos + chunk_size]);
        pos += chunk_size + 2;

        if pos > 65536 {
            buf.drain(..pos);
            pos = 0;
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn write_json(stream: &mut TcpStream, status: u16, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await
}
