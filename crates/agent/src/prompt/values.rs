//! Stable JSON rendering and small event readers shared by prompt projection.

use serde_json::{Map, Value};

use crate::error::AgentError;

pub(super) fn runtime_json_object(value: &Map<String, Value>) -> Result<String, AgentError> {
    let priorities = ["ok", "content", "metadata", "error", "handle", "stop"];
    let mut keys = Vec::new();
    for priority in priorities {
        if value.contains_key(priority) {
            keys.push(priority.to_owned());
        }
    }
    for key in value.keys() {
        if !contains_string(&keys, key) {
            keys.push(key.clone());
        }
    }
    let mut output = String::from("{");
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push_str(
            &serde_json::to_string(key).map_err(|error| AgentError::prompt(error.to_string()))?,
        );
        output.push(':');
        output.push_str(&compact_json(&value[key])?);
    }
    output.push('}');
    Ok(output)
}

pub(super) fn compact_json(value: &Value) -> Result<String, AgentError> {
    serde_json::to_string(value).map_err(|error| AgentError::prompt(error.to_string()))
}

pub(super) fn event_text<'a>(event: &'a Map<String, Value>, key: &str) -> &'a str {
    event.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(super) fn nonempty_event_text(event: &Map<String, Value>, key: &str) -> Option<String> {
    let value = event_text(event, key);
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

pub(super) fn contains_string(values: &[String], expected: &str) -> bool {
    for value in values {
        if value == expected {
            return true;
        }
    }
    false
}

pub(super) fn object(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .expect("internal prompt JSON value is an object")
        .clone()
}
