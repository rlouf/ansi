//! Shares the HTTP and Server-Sent Events plumbing between model adapters.
//!
//! Every adapter posts one JSON document and reads either a JSON body or an
//! SSE stream back. The framing, body bounds, status handling, and request
//! identification are identical across providers, so they live here and the
//! adapters keep only the parsing of their own wire shapes.

use std::io::{self, BufRead, BufReader};
use std::time::{Duration, Instant};

use crate::capability::CancellationToken;
use crate::provider::conversation::ToolResultMessage;
use crate::provider::model::{ModelConfigError, ModelError, ModelTiming};

const MAX_ERROR_CHARS: usize = 1_024;

/// Builds the HTTP client shared by generation and credential requests.
///
/// Non-success statuses are surfaced as responses rather than errors so the
/// adapters can keep the provider's diagnostic body, and redirects are refused
/// so bearer credentials never follow a relocation to another host. The
/// timeout bounds each phase of the exchange separately: a streamed body may
/// take longer in total as long as the server keeps sending.
pub(crate) fn http_agent(timeout: Duration) -> ureq::Agent {
    let config = ureq::config::Config::builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_resolve(Some(timeout))
        .timeout_connect(Some(timeout))
        .timeout_send_request(Some(timeout))
        .timeout_send_body(Some(timeout))
        .timeout_recv_body(Some(timeout))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Joins a validated HTTP(S) base URL with one provider path.
///
/// # Errors
///
/// Returns [`ModelConfigError::InvalidBaseUrl`] when the base URL has no
/// HTTP(S) scheme or authority, or carries a query or fragment that would
/// corrupt the joined endpoint.
pub(crate) fn endpoint(base_url: &str, path: &str) -> Result<String, ModelConfigError> {
    let endpoint = format!("{}{path}", base_url.trim_end_matches('/'));
    let invalid = || ModelConfigError::InvalidBaseUrl {
        value: base_url.to_owned(),
    };
    let Ok(uri) = endpoint.parse::<ureq::http::Uri>() else {
        return Err(invalid());
    };
    let valid_scheme = match uri.scheme_str() {
        Some("http") | Some("https") => true,
        Some(_scheme) => false,
        None => false,
    };
    if !valid_scheme || uri.authority().is_none() || base_url.contains(['?', '#']) {
        return Err(invalid());
    }
    Ok(endpoint)
}

/// Holds one successful provider response whose body is still unread.
pub(crate) struct HttpResponse {
    request_id: Option<String>,
    body: ureq::Body,
    limit: u64,
}

impl HttpResponse {
    /// Returns the provider's request identifier when the response carried one.
    pub(crate) fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    /// Reads the whole body as a JSON document within the configured bound.
    ///
    /// # Errors
    ///
    /// Returns [`ModelError::ResponseTooLarge`] past the bound,
    /// [`ModelError::Transport`] when the read fails, and
    /// [`ModelError::MalformedResponse`] when the body is not JSON.
    pub(crate) fn read_json(mut self) -> Result<serde_json::Value, ModelError> {
        let body = read_text(&mut self.body, self.limit)?;
        serde_json::from_str(&body).map_err(|error| ModelError::MalformedResponse {
            message: error.to_string(),
        })
    }

    /// Delivers each SSE `data` payload of the body to `on_event` in order.
    ///
    /// # Errors
    ///
    /// Returns the first error from the stream or from `on_event`, and
    /// [`ModelError::Cancelled`] as soon as the token is cancelled between
    /// events.
    pub(crate) fn for_each_sse_event(
        &mut self,
        cancellation: &CancellationToken,
        on_event: impl FnMut(&str) -> Result<(), ModelError>,
    ) -> Result<(), ModelError> {
        let reader = self.body.with_config().limit(self.limit).reader();
        for_each_sse_event(BufReader::new(reader), cancellation, on_event)
    }
}

/// Posts one JSON payload and returns the response once its status is 2xx.
///
/// # Errors
///
/// Returns [`ModelError::Transport`] when the request cannot be sent and
/// [`ModelError::HttpStatus`] with the provider's bounded error message for
/// any other status.
pub(crate) fn post_json(
    agent: &ureq::Agent,
    endpoint: &str,
    headers: &[(&str, &str)],
    payload: &serde_json::Value,
    limit: u64,
) -> Result<HttpResponse, ModelError> {
    let mut request = agent.post(endpoint);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request
        .send_json(payload)
        .map_err(|error| ModelError::Transport {
            message: format!("{endpoint}: {error}"),
        })?;
    let (parts, mut body) = response.into_parts();
    let status = parts.status.as_u16();
    let request_id = parts
        .headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if !(200..300).contains(&status) {
        let body = read_text(&mut body, limit)?;
        return Err(ModelError::HttpStatus {
            status,
            request_id,
            message: error_message(&body),
        });
    }
    Ok(HttpResponse {
        request_id,
        body,
        limit,
    })
}

/// Frames an SSE byte stream and hands each `data` payload to `on_event`.
///
/// Consecutive `data:` lines of one event are joined with newlines, comments
/// and other fields are ignored, and an unterminated final event is still
/// delivered so a server that closes without a trailing blank line loses
/// nothing.
///
/// # Errors
///
/// Returns the first error from the reader or from `on_event`, and
/// [`ModelError::Cancelled`] as soon as the token is cancelled between events.
pub(crate) fn for_each_sse_event(
    mut reader: impl BufRead,
    cancellation: &CancellationToken,
    mut on_event: impl FnMut(&str) -> Result<(), ModelError>,
) -> Result<(), ModelError> {
    let mut data = String::new();
    let mut line = String::new();
    loop {
        if cancellation.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        line.clear();
        let count = reader.read_line(&mut line).map_err(stream_read_error)?;
        if count == 0 {
            if !data.is_empty() {
                on_event(&data)?;
            }
            return Ok(());
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data.is_empty() {
                on_event(&data)?;
                data.clear();
            }
            continue;
        }
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        if !data.is_empty() {
            data.push('\n');
        }
        data.push_str(value);
    }
}

/// Measures the wall time of one request since `started`.
pub(crate) fn timing_since(started: Instant) -> ModelTiming {
    ModelTiming {
        wall_time_millis: elapsed_millis(started),
    }
}

/// Returns the milliseconds elapsed since `started`, saturating at `u64::MAX`.
pub(crate) fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Truncates provider diagnostics so an error body cannot flood a transcript.
pub(crate) fn bounded_text(value: &str) -> String {
    value.chars().take(MAX_ERROR_CHARS).collect()
}

/// Returns the text a model should see for one tool result.
///
/// Providers have no error flag on tool results, so a failed result is
/// prefixed with `Error:` unless the content already announces itself as an
/// error; otherwise the model would read a failure as ordinary output.
pub(crate) fn tool_result_text(message: &ToolResultMessage) -> String {
    let content = message.content();
    if message.is_error() && !content.trim_start().starts_with("Error") {
        return format!("Error: {content}");
    }
    content.to_owned()
}

fn read_text(body: &mut ureq::Body, limit: u64) -> Result<String, ModelError> {
    body.with_config()
        .limit(limit)
        .read_to_string()
        .map_err(|error| match error {
            ureq::Error::BodyExceedsLimit(limit) => ModelError::ResponseTooLarge { limit },
            other => ModelError::Transport {
                message: other.to_string(),
            },
        })
}

fn stream_read_error(error: io::Error) -> ModelError {
    if let Some(source) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<ureq::Error>())
        && let ureq::Error::BodyExceedsLimit(limit) = source
    {
        return ModelError::ResponseTooLarge { limit: *limit };
    }
    ModelError::Transport {
        message: error.to_string(),
    }
}

/// Extracts the provider's message from an `{"error": {"message": ..}}` body.
///
/// OpenAI-style and Anthropic-style APIs share this envelope; anything else is
/// reported verbatim so an unexpected proxy page still reaches the user.
fn error_message(body: &str) -> String {
    let document = serde_json::from_str::<serde_json::Value>(body).ok();
    let message = document
        .as_ref()
        .and_then(|value| value.pointer("/error/message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| body.trim());
    bounded_text(message)
}

#[cfg(test)]
pub(crate) mod testing {
    use std::io::Read as _;
    use std::net::TcpStream;
    use std::time::Duration;

    /// Reads one complete HTTP request from a test server socket.
    pub(crate) fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0_u8; 4_096];
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0, "client disconnected before sending its request");
            bytes.extend_from_slice(&chunk[..count]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
            let mut content_length = None;
            for line in headers.split("\r\n") {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse::<usize>().ok();
                }
            }
            let content_length = content_length.unwrap();
            if bytes.len() >= header_end + 4 + content_length {
                bytes.truncate(header_end + 4 + content_length);
                return String::from_utf8(bytes).unwrap();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_events_join_data_lines_and_flush_the_unterminated_tail() {
        let stream = concat!(
            ": comment\n",
            "event: ping\n",
            "data: first\n",
            "data:second\n",
            "\n",
            "data: tail",
        );
        let mut events = Vec::new();

        for_each_sse_event(stream.as_bytes(), &CancellationToken::new(), |data| {
            events.push(data.to_owned());
            Ok(())
        })
        .unwrap();

        assert_eq!(events, vec!["first\nsecond".to_owned(), "tail".to_owned()]);
    }

    #[test]
    fn sse_events_observe_cancellation_before_reading() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let result = for_each_sse_event("data: x\n\n".as_bytes(), &cancellation, |_data| Ok(()));

        assert_eq!(result, Err(ModelError::Cancelled));
    }

    #[test]
    fn endpoints_require_an_http_authority_without_query_or_fragment() {
        assert_eq!(
            endpoint("http://localhost:8080/v1/", "/chat/completions").unwrap(),
            "http://localhost:8080/v1/chat/completions"
        );
        for base_url in ["file:///tmp/socket", "localhost", "http://host/v1?x=1"] {
            assert_eq!(
                endpoint(base_url, "/chat/completions"),
                Err(ModelConfigError::InvalidBaseUrl {
                    value: base_url.to_owned(),
                })
            );
        }
    }

    #[test]
    fn error_messages_prefer_the_envelope_and_stay_bounded() {
        assert_eq!(
            error_message(r#"{"error":{"message":"quota exceeded"}}"#),
            "quota exceeded"
        );
        assert_eq!(
            error_message("  <html>gateway</html>\n"),
            "<html>gateway</html>"
        );
        let long = "x".repeat(MAX_ERROR_CHARS + 10);
        assert_eq!(error_message(&long).chars().count(), MAX_ERROR_CHARS);
    }

    #[test]
    fn failed_tool_results_are_flagged_once() {
        let flagged = ToolResultMessage::error("call", "Read", "file does not exist");
        let announced = ToolResultMessage::error("call", "Read", "Error: already flagged");
        let succeeded = ToolResultMessage::success("call", "Read", "contents");

        assert_eq!(tool_result_text(&flagged), "Error: file does not exist");
        assert_eq!(tool_result_text(&announced), "Error: already flagged");
        assert_eq!(tool_result_text(&succeeded), "contents");
    }
}
