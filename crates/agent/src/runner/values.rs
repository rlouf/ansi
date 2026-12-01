//! Readers for tool-call parameters, control times, and handles.
//! One place decides how loosely typed JSON becomes runner values.

use ansi_substrate::{Domain, derive};
use jiff::Timestamp;
use jiff::fmt::temporal::DateTimePrinter;
use jiff::tz::Offset;
use serde_json::{Map, Value};

use super::tool_results::tool_error;

pub(super) fn control_handle(prefix: &str, queue_item_id: &str, position: usize) -> String {
    let identity = format!("{queue_item_id}:{position}");
    format!("{prefix}{}", derive(Domain::Chain, identity.as_bytes()))
}

pub(super) fn text_param(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

pub(super) fn optional_text_param(params: &Map<String, Value>, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub(super) fn normalize_control_time(
    value: Option<String>,
    field: &str,
    code: &str,
) -> Result<Option<String>, Map<String, Value>> {
    let Some(value) = value else {
        return Ok(None);
    };
    if !has_utc_offset(&value) {
        if looks_like_offset_free_datetime(&value) {
            return Err(tool_error(
                code,
                &format!("{field} must include a UTC offset"),
            ));
        }
        return Err(tool_error(
            code,
            &format!("{field} must be an ISO 8601 date-time with a UTC offset"),
        ));
    }
    let parsed = match value.parse::<Timestamp>() {
        Ok(parsed) => parsed,
        Err(_error) => {
            return Err(tool_error(
                code,
                &format!("{field} must be an ISO 8601 date-time with a UTC offset"),
            ));
        }
    };
    let nanos = parsed.subsec_nanosecond();
    let precision = if nanos == 0 {
        0
    } else if nanos % 1_000_000 == 0 {
        3
    } else if nanos % 1_000 == 0 {
        6
    } else {
        9
    };
    let formatted = DateTimePrinter::new()
        .precision(Some(precision))
        .timestamp_with_offset_to_string(&parsed, Offset::UTC);
    Ok(Some(formatted))
}

fn has_utc_offset(value: &str) -> bool {
    if value.ends_with('Z') || value.ends_with('z') {
        return true;
    }
    let Some(time_index) = value.find('T').or_else(|| value.find('t')) else {
        return false;
    };
    let time = &value[time_index + 1..];
    for character in time.chars() {
        if character == '+' || character == '-' {
            return true;
        }
    }
    false
}

fn looks_like_offset_free_datetime(value: &str) -> bool {
    if value.len() < 19 {
        return false;
    }
    let bytes = value.as_bytes();
    bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && (bytes.get(10) == Some(&b'T') || bytes.get(10) == Some(&b't'))
        && bytes.get(13) == Some(&b':')
        && bytes.get(16) == Some(&b':')
}

pub(super) fn text_value(value: &Map<String, Value>, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

pub(super) fn object(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("internal runner JSON value is an object")
        .clone()
}
