//! Retry classification, `Retry-After` parsing, and abortable backoff for HTTP model calls.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::{SignedDuration, Timestamp};
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};

use super::{ABORT_POLL_INTERVAL, ModelRetryPolicy, Protocol, abort_error};
use crate::error::AgentError;
use crate::model::AbortSignal;

pub(super) struct RetryableStreamError {
    pub(super) retry_after: Option<Duration>,
    pub(super) summary: String,
}

pub(super) fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

pub(super) fn is_retryable_transport_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request()
}

/// Classifies an SSE error frame as transiently retryable when emitted before any model output.
///
/// Providers such as OpenAI Responses (`server_is_overloaded` / `service_unavailable_error`)
/// and Anthropic (`overloaded_error` / `rate_limit_error` / `api_error`) often deliver
/// overload or rate-limit failures inside an HTTP 200 SSE stream after connection setup
/// frames (`response.created`, `message_start`) but before any content or tool call arrives.
pub(super) fn classify_retryable_stream_error(
    protocol: Protocol,
    frame: &str,
) -> Option<RetryableStreamError> {
    let Value::Object(event) = serde_json::from_str::<Value>(frame).ok()? else {
        return None;
    };
    let error_obj = extract_stream_error_object(protocol, &event)?;
    let code = error_obj.get("code").and_then(Value::as_str);
    let error_type = error_obj.get("type").and_then(Value::as_str);
    let status = error_obj
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|value| u16::try_from(value).ok());
    let retryable = status.is_some_and(is_retryable_status)
        || code.is_some_and(is_retryable_error_code)
        || error_type.is_some_and(is_retryable_error_type);
    if !retryable {
        return None;
    }
    let retry_after = error_obj
        .get("headers")
        .and_then(Value::as_object)
        .and_then(parse_retry_after_json)
        .or_else(|| {
            event
                .get("headers")
                .and_then(Value::as_object)
                .and_then(parse_retry_after_json)
        });
    let label = code
        .filter(|value| !value.is_empty())
        .or_else(|| error_type.filter(|value| !value.is_empty()));
    let summary = match label {
        Some(label) => format!("Provider stream error ({label})"),
        None => "Provider stream error".to_owned(),
    };
    Some(RetryableStreamError {
        retry_after,
        summary,
    })
}

fn extract_stream_error_object(
    protocol: Protocol,
    event: &Map<String, Value>,
) -> Option<&Map<String, Value>> {
    match protocol {
        Protocol::Responses => match event.get("type").and_then(Value::as_str) {
            Some("error") => Some(
                event
                    .get("error")
                    .and_then(Value::as_object)
                    .unwrap_or(event),
            ),
            Some("response.failed") => event
                .get("response")
                .and_then(Value::as_object)
                .and_then(|response| response.get("error"))
                .and_then(Value::as_object),
            _ => None,
        },
        Protocol::Anthropic => match event.get("type").and_then(Value::as_str) {
            Some("error") => Some(
                event
                    .get("error")
                    .and_then(Value::as_object)
                    .unwrap_or(event),
            ),
            _ => None,
        },
        Protocol::ChatCompletions => event.get("error").and_then(Value::as_object),
    }
}

fn is_retryable_error_type(error_type: &str) -> bool {
    matches!(
        error_type.to_ascii_lowercase().as_str(),
        "service_unavailable_error"
            | "server_error"
            | "internal_server_error"
            | "rate_limit_error"
            | "overloaded_error"
            | "api_error"
            | "timeout_error"
            | "upstream_error"
    )
}

fn is_retryable_error_code(code: &str) -> bool {
    matches!(
        code.to_ascii_lowercase().as_str(),
        "server_is_overloaded"
            | "server_error"
            | "internal_error"
            | "internal_server_error"
            | "rate_limit_exceeded"
            | "rate_limit"
            | "overloaded"
            | "overloaded_error"
            | "service_unavailable"
            | "temporarily_unavailable"
            | "timeout"
            | "request_timeout"
            | "upstream_timeout"
            | "bad_gateway"
            | "gateway_timeout"
            | "too_many_requests"
            | "slow_down"
            | "insufficient_capacity"
            | "model_overloaded"
    )
}

pub(super) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .and_then(parse_nonnegative_number)
    {
        return Some(Duration::from_secs_f64(ms / 1000.0));
    }
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)?;
    parse_retry_after_header_value(raw)
}

fn parse_retry_after_json(headers: &Map<String, Value>) -> Option<Duration> {
    if let Some(value) = find_header_ci(headers, "retry-after-ms")
        && let Some(ms) = json_nonnegative_number(value)
    {
        return Some(Duration::from_secs_f64(ms / 1000.0));
    }
    let value = find_header_ci(headers, "retry-after")?;
    if let Some(seconds) = json_nonnegative_number(value) {
        return Some(Duration::from_secs_f64(seconds));
    }
    value
        .as_str()
        .map(str::trim)
        .and_then(parse_retry_after_header_value)
}

fn find_header_ci<'a>(headers: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn json_nonnegative_number(value: &Value) -> Option<f64> {
    if let Some(number) = value.as_f64() {
        return (number.is_finite() && number >= 0.0).then_some(number);
    }
    value
        .as_str()
        .map(str::trim)
        .and_then(parse_nonnegative_number)
}

fn parse_retry_after_header_value(raw: &str) -> Option<Duration> {
    if let Some(seconds) = parse_nonnegative_number(raw) {
        return Some(Duration::from_secs_f64(seconds));
    }
    let target = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(raw)
        .ok()?;
    let delta = target.duration_since(Timestamp::now());
    if delta < SignedDuration::ZERO {
        Some(Duration::ZERO)
    } else {
        Duration::try_from(delta).ok()
    }
}

fn parse_nonnegative_number(raw: &str) -> Option<f64> {
    let parsed = raw.parse::<f64>().ok()?;
    if parsed.is_finite() && parsed >= 0.0 {
        Some(parsed)
    } else {
        None
    }
}

pub(super) fn compute_backoff(
    policy: ModelRetryPolicy,
    attempt: usize,
    retry_after: Option<Duration>,
) -> Duration {
    if let Some(server_delay) = retry_after {
        return server_delay.min(policy.max_backoff);
    }
    let factor = 1_u32
        .checked_shl(attempt.min(20) as u32)
        .unwrap_or(u32::MAX);
    let base = policy
        .initial_backoff
        .saturating_mul(factor)
        .min(policy.max_backoff);
    if base.is_zero() {
        return Duration::ZERO;
    }
    let jitter_budget_ms = (base.as_millis() / 4) as u64;
    if jitter_budget_ms == 0 {
        return base;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos.wrapping_add((attempt as u64).wrapping_mul(0x9e37_79b9));
    let jitter_ms = mixed % (jitter_budget_ms + 1);
    base.saturating_add(Duration::from_millis(jitter_ms))
        .min(policy.max_backoff)
}

pub(super) fn format_delay(delay: Duration) -> String {
    let millis = delay.as_millis();
    if millis >= 1000 && millis.is_multiple_of(1000) {
        format!("{}s", millis / 1000)
    } else if millis >= 1000 {
        format!("{:.1}s", delay.as_secs_f64())
    } else {
        format!("{millis}ms")
    }
}

pub(super) async fn sleep_abortable(
    delay: Duration,
    abort: &dyn AbortSignal,
) -> Result<(), AgentError> {
    if let Some(reason) = abort.reason() {
        return Err(abort_error(reason));
    }
    if delay.is_zero() {
        return Ok(());
    }
    let sleep = tokio::time::sleep(delay);
    let mut sleep = Box::pin(sleep);
    loop {
        if let Some(reason) = abort.reason() {
            return Err(abort_error(reason));
        }
        tokio::select! {
            () = &mut sleep => return Ok(()),
            () = tokio::time::sleep(ABORT_POLL_INTERVAL) => {}
        }
    }
}
