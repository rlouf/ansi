//! HTTP/1.1 reverse proxy from `/hooks/<plugin>[/*]` to a plugin's Unix socket.

use std::io;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_LENGTH, HOST, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt as _, Full};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::UnixStream;

use crate::http_util::{
    ResponseBody, connection_nominated_headers, json_response, should_strip_hop_by_hop,
};

pub(super) async fn proxy_to_unix_socket(
    socket_path: &Path,
    subpath: &str,
    query: Option<&str>,
    method: &Method,
    headers: &HeaderMap,
    body: Bytes,
    timeout: Duration,
) -> Response<ResponseBody> {
    let upstream = match tokio::time::timeout(timeout, UnixStream::connect(socket_path)).await {
        Ok(Ok(stream)) => stream,
        _ => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &json!({"error": "plugin HTTP listener is unavailable"}),
            );
        }
    };

    let (mut sender, conn) =
        match hyper::client::conn::http1::handshake(TokioIo::new(upstream)).await {
            Ok(parts) => parts,
            Err(_) => {
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    &json!({"error": "plugin HTTP listener handshake failed"}),
                );
            }
        };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let target = match query {
        Some(q) => format!("{subpath}?{q}"),
        None => subpath.to_owned(),
    };
    let Ok(uri) = target.parse::<Uri>() else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({"error": "invalid target URI"}),
        );
    };

    let req_nominated = connection_nominated_headers(headers);
    let mut proxied = Request::new(Full::new(body));
    *proxied.method_mut() = method.clone();
    *proxied.uri_mut() = uri;
    for (name, value) in headers {
        if should_strip_hop_by_hop(name, &req_nominated) || name == CONTENT_LENGTH {
            continue;
        }
        proxied.headers_mut().append(name.clone(), value.clone());
    }
    if !proxied.headers().contains_key(HOST) {
        proxied
            .headers_mut()
            .insert(HOST, HeaderValue::from_static("localhost"));
    }

    match tokio::time::timeout(timeout, sender.send_request(proxied)).await {
        Ok(Ok(upstream_response)) => {
            let (mut parts, incoming) = upstream_response.into_parts();
            let resp_nominated = connection_nominated_headers(&parts.headers);
            let mut filtered = HeaderMap::with_capacity(parts.headers.len());
            for (name, value) in &parts.headers {
                if should_strip_hop_by_hop(name, &resp_nominated) {
                    continue;
                }
                filtered.append(name.clone(), value.clone());
            }
            parts.headers = filtered;
            Response::from_parts(parts, incoming.map_err(io::Error::other).boxed())
        }
        _ => json_response(
            StatusCode::BAD_GATEWAY,
            &json!({"error": "plugin HTTP listener returned no response"}),
        ),
    }
}
