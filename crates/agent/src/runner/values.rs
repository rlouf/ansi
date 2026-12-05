//! Small JSON value helpers shared across the runner modules.

use serde_json::{Map, Value};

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
