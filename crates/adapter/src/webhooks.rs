//! Optional shared HTTP/1.1 webhook ingress router forwarding
//! `<route_prefix>/<adapter_id>[/<subpath>]` to supervised adapters over
//! `adapter-v0` `http` / `http_response` frames.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::process::ManagedAdapter;
use crate::{AdapterError, AdapterErrorKind, WebhookConfig};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 64;
const MIN_READ_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_READ_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct WebhookServer {
    local_addr: SocketAddr,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl WebhookServer {
    pub(crate) fn start(
        config: WebhookConfig,
        adapters: BTreeMap<String, Arc<ManagedAdapter>>,
    ) -> Result<Self, AdapterError> {
        let route_prefix = normalize_prefix(&config.route_prefix)?;
        let max_body_bytes = config.max_body_bytes;
        let timeout = Duration::from_millis(config.request_timeout_ms.max(100));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ansi-webhooks-io")
            .enable_all()
            .build()
            .map_err(|error| {
                AdapterError::new(
                    AdapterErrorKind::Webhook,
                    format!("cannot start webhook runtime: {error}"),
                )
            })?;

        let listener = runtime
            .block_on(TcpListener::bind(&config.bind))
            .map_err(|error| {
                AdapterError::new(
                    AdapterErrorKind::Webhook,
                    format!("cannot bind webhook listener on {:?}: {error}", config.bind),
                )
            })?;
        let local_addr = listener.local_addr().map_err(|error| {
            AdapterError::new(
                AdapterErrorKind::Webhook,
                format!("cannot inspect webhook listener address: {error}"),
            )
        })?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let adapters = Arc::new(adapters);
        let thread = thread::Builder::new()
            .name("ansi-webhooks".to_owned())
            .spawn(move || {
                runtime.block_on(async move {
                    loop {
                        tokio::select! {
                            _ = &mut shutdown_rx => break,
                            accepted = listener.accept() => {
                                let Ok((stream, _peer)) = accepted else {
                                    continue;
                                };
                                let adapters = Arc::clone(&adapters);
                                let prefix = route_prefix.clone();
                                tokio::spawn(async move {
                                    let _ = handle_connection(
                                        stream,
                                        &prefix,
                                        max_body_bytes,
                                        timeout,
                                        adapters,
                                    )
                                    .await;
                                });
                            }
                        }
                    }
                });
            })
            .map_err(|error| {
                AdapterError::new(
                    AdapterErrorKind::Webhook,
                    format!("cannot spawn webhook listener thread: {error}"),
                )
            })?;

        Ok(Self {
            local_addr,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            thread: Mutex::new(Some(thread)),
        })
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) fn shutdown(&self) {
        let tx = self
            .shutdown_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn normalize_prefix(prefix: &str) -> Result<String, AdapterError> {
    let trimmed = prefix.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return Err(AdapterError::new(
            AdapterErrorKind::InvalidConfig,
            format!("webhook route_prefix {prefix:?} must start with '/'"),
        ));
    }
    Ok(trimmed.to_owned())
}

struct ParsedRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn handle_connection(
    mut stream: TcpStream,
    route_prefix: &str,
    max_body_bytes: usize,
    timeout: Duration,
    adapters: Arc<BTreeMap<String, Arc<ManagedAdapter>>>,
) -> std::io::Result<()> {
    let read_timeout = timeout.clamp(MIN_READ_TIMEOUT, MAX_READ_TIMEOUT);
    let parsed =
        match tokio::time::timeout(read_timeout, read_http_request(&mut stream, max_body_bytes))
            .await
        {
            Ok(Ok(request)) => request,
            Ok(Err((status, message))) => {
                return write_http_response(
                    &mut stream,
                    status,
                    &BTreeMap::new(),
                    message.as_bytes(),
                )
                .await;
            }
            Err(_) => {
                return write_http_response(
                    &mut stream,
                    408,
                    &BTreeMap::new(),
                    b"request read timed out",
                )
                .await;
            }
        };

    let (raw_path, query) = match parsed.target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_owned())),
        None => (parsed.target.as_str(), None),
    };

    let Some((adapter_id, subpath)) = route_request(route_prefix, raw_path) else {
        return write_http_response(&mut stream, 404, &BTreeMap::new(), b"not found").await;
    };

    let Some(adapter) = adapters.get(adapter_id).cloned() else {
        return write_http_response(&mut stream, 404, &BTreeMap::new(), b"unknown adapter").await;
    };
    if !adapter.supports_http() {
        return write_http_response(
            &mut stream,
            404,
            &BTreeMap::new(),
            b"adapter does not accept http",
        )
        .await;
    }

    let method = parsed.method;
    let headers = parsed.headers;
    let body = parsed.body;
    let forwarded = tokio::task::spawn_blocking(move || {
        adapter.forward_http(method, subpath, query, headers, &body, timeout)
    })
    .await;

    match forwarded {
        Ok(Ok(response)) => {
            write_http_response(
                &mut stream,
                response.status,
                &response.headers,
                &response.body,
            )
            .await
        }
        Ok(Err((status, detail))) => {
            write_http_response(&mut stream, status, &BTreeMap::new(), detail.as_bytes()).await
        }
        Err(_) => {
            write_http_response(&mut stream, 502, &BTreeMap::new(), b"adapter task failed").await
        }
    }
}

fn route_request<'a>(route_prefix: &str, raw_path: &'a str) -> Option<(&'a str, String)> {
    let rest = raw_path.strip_prefix(route_prefix)?;
    let rest = rest.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        Some((adapter_id, tail)) if !adapter_id.is_empty() => {
            Some((adapter_id, format!("/{tail}")))
        }
        None => Some((rest, "/".to_owned())),
        _ => None,
    }
}

async fn read_http_request(
    stream: &mut TcpStream,
    max_body_bytes: usize,
) -> Result<ParsedRequest, (u16, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];

    let (method, target, headers, content_length, body_start) = loop {
        let mut parsed_headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut request = httparse::Request::new(&mut parsed_headers);
        match request.parse(&buffer) {
            Ok(httparse::Status::Complete(body_start)) => {
                let method = request
                    .method
                    .ok_or_else(|| (400, "missing HTTP method".to_owned()))?
                    .to_owned();
                let target = request
                    .path
                    .ok_or_else(|| (400, "missing HTTP request target".to_owned()))?
                    .to_owned();
                let (headers, content_length) = collect_headers(request.headers, max_body_bytes)?;
                break (method, target, headers, content_length, body_start);
            }
            Ok(httparse::Status::Partial) => {
                if buffer.len() >= MAX_HEADER_BYTES {
                    return Err((431, "request headers too large".to_owned()));
                }
            }
            Err(httparse::Error::TooManyHeaders) => {
                return Err((431, "too many HTTP headers".to_owned()));
            }
            Err(error) => {
                return Err((400, format!("malformed HTTP request: {error}")));
            }
        }
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|error| (400, format!("read error: {error}")))?;
        if count == 0 {
            return Err((400, "unexpected eof reading headers".to_owned()));
        }
        buffer.extend_from_slice(&chunk[..count]);
    };

    let mut body = buffer[body_start..].to_vec();
    if body.len() > max_body_bytes {
        return Err((413, "payload too large".to_owned()));
    }
    while body.len() < content_length {
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|error| (400, format!("read error: {error}")))?;
        if count == 0 {
            return Err((400, "unexpected eof reading body".to_owned()));
        }
        body.extend_from_slice(&chunk[..count]);
        if body.len() > max_body_bytes {
            return Err((413, "payload too large".to_owned()));
        }
    }
    body.truncate(content_length);

    Ok(ParsedRequest {
        method,
        target,
        headers,
        body,
    })
}

fn collect_headers(
    raw_headers: &[httparse::Header<'_>],
    max_body_bytes: usize,
) -> Result<(BTreeMap<String, String>, usize), (u16, String)> {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut content_length: Option<usize> = None;

    for header in raw_headers {
        let key = header.name.trim().to_ascii_lowercase();
        let value = std::str::from_utf8(header.value)
            .map_err(|_| (400, "header values must be valid UTF-8".to_owned()))?
            .trim()
            .to_owned();
        if key == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            return Err((501, "chunked transfer encoding is not supported".to_owned()));
        }
        if key == "content-length" {
            let parsed = value
                .parse::<usize>()
                .map_err(|_| (400, "invalid Content-Length".to_owned()))?;
            if let Some(previous) = content_length
                && previous != parsed
            {
                return Err((400, "conflicting Content-Length headers".to_owned()));
            }
            if parsed > max_body_bytes {
                return Err((413, "payload too large".to_owned()));
            }
            content_length = Some(parsed);
        }
        headers
            .entry(key)
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(&value);
            })
            .or_insert(value);
    }

    Ok((headers, content_length.unwrap_or(0)))
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = status_reason(status);
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("connection") {
            continue;
        }
        let sanitized_name = name.replace(['\r', '\n'], "");
        let sanitized_value = value.replace(['\r', '\n'], "");
        head.push_str(&format!("{sanitized_name}: {sanitized_value}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}
