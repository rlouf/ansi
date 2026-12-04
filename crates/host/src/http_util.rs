//! Shared `hyper` HTTP/1.1 body, timeout, JSON response, and hop-by-hop header
//! helpers used by both the 9P HTTP bridge and the host LLM reverse proxy.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_TYPE, HeaderName, HeaderValue};
use http::{HeaderMap, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full, LengthLimitError, Limited};
use hyper::body::{Body, Frame, Incoming};
use serde_json::Value;
use tokio::sync::mpsc;

pub(crate) type ResponseBody = BoxBody<Bytes, io::Error>;

/// Streams `Frame<Bytes>` items from an `mpsc::Receiver` as a `hyper` body.
/// Dropping the body closes the receiver and cancels the producer task.
pub(crate) struct ChannelBody(pub(crate) mpsc::Receiver<Result<Frame<Bytes>, io::Error>>);

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.0.poll_recv(cx)
    }
}

/// Collects a `hyper` incoming body while enforcing both a byte limit and a timeout.
pub(crate) async fn read_limited_body(
    body: Incoming,
    max_body_bytes: usize,
    timeout: Duration,
    limit_message: &str,
) -> Result<Bytes, (StatusCode, String)> {
    let limited = Limited::new(body, max_body_bytes);
    match tokio::time::timeout(timeout, limited.collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes()),
        Ok(Err(error)) => {
            if error.downcast_ref::<LengthLimitError>().is_some() {
                Err((StatusCode::PAYLOAD_TOO_LARGE, limit_message.to_owned()))
            } else {
                Err((StatusCode::BAD_REQUEST, error.to_string()))
            }
        }
        Err(_) => Err((StatusCode::REQUEST_TIMEOUT, "request timed out".to_owned())),
    }
}

/// Serializes `value` as a `Content-Type: application/json` HTTP response.
pub(crate) fn json_response(status: StatusCode, value: &Value) -> Response<ResponseBody> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(
        Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// Extracts header field names nominated as hop-by-hop via `Connection` header(s)
/// per RFC 9110 §7.6.1.
pub(crate) fn connection_nominated_headers(headers: &HeaderMap) -> Vec<HeaderName> {
    let mut nominated = Vec::new();
    for value in headers.get_all(CONNECTION) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for token in raw.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(name) = HeaderName::from_bytes(trimmed.as_bytes()) {
                nominated.push(name);
            }
        }
    }
    nominated
}

/// Returns whether `name` is a standard HTTP/1.1 hop-by-hop header.
pub(crate) fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Returns whether `name` must be stripped as hop-by-hop (either standard or
/// nominated via the `Connection` header).
pub(crate) fn should_strip_hop_by_hop(name: &HeaderName, nominated: &[HeaderName]) -> bool {
    is_hop_by_hop_header(name) || nominated.iter().any(|candidate| candidate == name)
}
