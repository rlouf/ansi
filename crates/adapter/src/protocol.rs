//! Wire types, encoding, and strict validation for `adapter-v0` NDJSON frames.

use std::collections::BTreeMap;

use ansi_manifest::DeliverySemantics;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{AdapterError, AdapterErrorKind};

/// Maximum permitted wire frame length in bytes (`2 MiB`).
pub const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;

/// Completion disposition sent by an adapter in a `result` frame.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryResultStatus {
    /// The external operation completed.
    Completed,
    /// The external operation failed.
    Failed,
}

/// Message sent from an external adapter to the `ansi` host on `stdout`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum AdapterMessage {
    /// Submits an ingress event for durable admission and routing.
    Publish {
        /// Correlation identifier echoed in `ack` or `error`.
        req: String,
        /// Owned event type name.
        event_type: String,
        /// Event payload object.
        payload: Map<String, Value>,
        /// Optional retry-stable idempotency key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    /// Answers a forwarded `http` request.
    HttpResponse {
        /// Correlation identifier matching the pending `http` frame.
        req: String,
        /// HTTP status code (`100..=599`).
        status: u16,
        /// Optional response headers.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
        /// Optional UTF-8 response body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        /// Optional base64-encoded binary response body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_b64: Option<String>,
    },
    /// Signals ongoing progress for an in-flight `deliver` operation.
    Heartbeat {
        /// Effect key of the active delivery.
        effect_key: String,
    },
    /// Reports completion or failure for an in-flight `deliver` operation.
    Result {
        /// Effect key of the active delivery.
        effect_key: String,
        /// Terminal status (`completed` or `failed`).
        status: DeliveryResultStatus,
        /// Optional structured result object when `status == completed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Map<String, Value>>,
        /// Required non-empty error detail when `status == failed`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// Message sent from the `ansi` host to an external adapter on `stdin`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum HostMessage {
    /// Confirms durable admission of a `publish` frame.
    Ack {
        /// Correlation identifier copied from `publish`.
        req: String,
        /// Durable journal event identifier.
        event_id: String,
        /// `true` if newly inserted; `false` if deduplicated by idempotency key.
        inserted: bool,
    },
    /// Rejects an invalid or failed `publish` frame.
    Error {
        /// Correlation identifier copied from `publish`.
        req: String,
        /// Human-readable reason.
        error: String,
    },
    /// Forwards an inbound HTTP request from `[webhooks]`.
    Http {
        /// Correlation identifier echoed in `http_response`.
        req: String,
        /// HTTP method (for example `POST`).
        method: String,
        /// Subpath after `<route_prefix>/<adapter_id>` (always starts with `/`).
        path: String,
        /// Optional raw query string without leading `?`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        /// Lowercased request headers.
        #[serde(default)]
        headers: BTreeMap<String, String>,
        /// Standard base64 encoding of the raw request body bytes.
        body_b64: String,
    },
    /// Dispatches one leased outbound delivery to the adapter.
    Deliver {
        /// Durable effect key echoed in `heartbeat` and `result`.
        effect_key: String,
        /// Declared operation / event name.
        operation: String,
        /// Stable idempotency key for upstream deduplication.
        idempotency_key: String,
        /// Published event payload.
        payload: Map<String, Value>,
        /// Authored delivery options (`with:` block).
        options: Map<String, Value>,
        /// Declared retry semantics.
        semantics: DeliverySemantics,
    },
    /// Asks the adapter process to flush and exit cleanly.
    Shutdown,
}

/// Serializes any protocol message as one newline-terminated UTF-8 JSON line.
///
/// # Errors
///
/// Returns [`AdapterError`] if serialization fails or exceeds [`MAX_LINE_BYTES`].
pub fn encode_line<T: Serialize>(message: &T) -> Result<String, AdapterError> {
    let mut line = serde_json::to_string(message)
        .map_err(|error| AdapterError::new(AdapterErrorKind::Protocol, error.to_string()))?;
    line.push('\n');
    if line.len() > MAX_LINE_BYTES {
        return Err(AdapterError::new(
            AdapterErrorKind::Protocol,
            format!("wire frame exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    Ok(line)
}

/// Parses and validates one `adapter-v0` message sent from an adapter.
///
/// # Errors
///
/// Returns [`AdapterError`] with [`AdapterErrorKind::Protocol`] on oversized
/// lines, invalid JSON, unknown operations, or invariant violations.
pub fn decode_adapter_message(line: &str) -> Result<AdapterMessage, AdapterError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(AdapterError::new(
            AdapterErrorKind::Protocol,
            format!("adapter line exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    let message: AdapterMessage = serde_json::from_str(line)
        .map_err(|error| AdapterError::new(AdapterErrorKind::Protocol, error.to_string()))?;
    validate_adapter_message(&message)?;
    Ok(message)
}

/// Parses and validates one `adapter-v0` message sent from the host.
///
/// # Errors
///
/// Returns [`AdapterError`] with [`AdapterErrorKind::Protocol`] on invalid JSON
/// or invariant violations.
pub fn decode_host_message(line: &str) -> Result<HostMessage, AdapterError> {
    if line.len() > MAX_LINE_BYTES {
        return Err(AdapterError::new(
            AdapterErrorKind::Protocol,
            format!("host line exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    let message: HostMessage = serde_json::from_str(line)
        .map_err(|error| AdapterError::new(AdapterErrorKind::Protocol, error.to_string()))?;
    validate_host_message(&message)?;
    Ok(message)
}

fn validate_adapter_message(message: &AdapterMessage) -> Result<(), AdapterError> {
    match message {
        AdapterMessage::Publish {
            req,
            event_type,
            idempotency_key,
            ..
        } => {
            if req.is_empty() {
                return Err(protocol_error("publish requires non-empty req"));
            }
            if event_type.is_empty() {
                return Err(protocol_error("publish requires non-empty event_type"));
            }
            if idempotency_key.as_deref() == Some("") {
                return Err(protocol_error(
                    "publish idempotency_key must be non-empty when present",
                ));
            }
        }
        AdapterMessage::HttpResponse {
            req,
            status,
            body,
            body_b64,
            ..
        } => {
            if req.is_empty() {
                return Err(protocol_error("http_response requires non-empty req"));
            }
            if !(100..=599).contains(status) {
                return Err(protocol_error(format!(
                    "http_response status {status} must be in 100..=599"
                )));
            }
            if body.is_some() && body_b64.is_some() {
                return Err(protocol_error(
                    "http_response cannot set both body and body_b64",
                ));
            }
            if let Some(encoded) = body_b64 {
                BASE64
                    .decode(encoded)
                    .map_err(|error| protocol_error(format!("invalid body_b64: {error}")))?;
            }
        }
        AdapterMessage::Heartbeat { effect_key } => {
            if effect_key.is_empty() {
                return Err(protocol_error("heartbeat requires non-empty effect_key"));
            }
        }
        AdapterMessage::Result {
            effect_key,
            status,
            error,
            ..
        } => {
            if effect_key.is_empty() {
                return Err(protocol_error("result requires non-empty effect_key"));
            }
            if *status == DeliveryResultStatus::Failed
                && error.as_deref().unwrap_or_default().is_empty()
            {
                return Err(protocol_error(
                    "failed result requires a non-empty error string",
                ));
            }
        }
    }
    Ok(())
}

fn validate_host_message(message: &HostMessage) -> Result<(), AdapterError> {
    match message {
        HostMessage::Ack { req, event_id, .. } => {
            if req.is_empty() || event_id.is_empty() {
                return Err(protocol_error("ack requires non-empty req and event_id"));
            }
        }
        HostMessage::Error { req, error } => {
            if req.is_empty() || error.is_empty() {
                return Err(protocol_error("error requires non-empty req and error"));
            }
        }
        HostMessage::Http {
            req,
            method,
            path,
            body_b64,
            ..
        } => {
            if req.is_empty() || method.is_empty() || !path.starts_with('/') {
                return Err(protocol_error(
                    "http requires non-empty req, method, and leading-slash path",
                ));
            }
            BASE64
                .decode(body_b64)
                .map_err(|error| protocol_error(format!("invalid body_b64: {error}")))?;
        }
        HostMessage::Deliver {
            effect_key,
            operation,
            idempotency_key,
            ..
        } => {
            if effect_key.is_empty() || operation.is_empty() || idempotency_key.is_empty() {
                return Err(protocol_error(
                    "deliver requires non-empty effect_key, operation, and idempotency_key",
                ));
            }
        }
        HostMessage::Shutdown => {}
    }
    Ok(())
}

fn protocol_error(detail: impl Into<String>) -> AdapterError {
    AdapterError::new(AdapterErrorKind::Protocol, detail)
}
