//! Classifies and normalizes capability results before the model sees them.

use serde_json::{Map, Value, json};

use crate::capability::Capability;

use super::values::object;

pub(super) fn tool_result_status(result: &Map<String, Value>) -> &'static str {
    if result.get("ok") == Some(&Value::Bool(true)) {
        return "completed";
    }
    let code = result
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if is_refused_code(code) {
        "refused"
    } else {
        "failed"
    }
}

fn is_refused_code(code: &str) -> bool {
    code == "direct-execution-disallowed"
        || code == "disallowed-tool"
        || code == "invalid-json-args"
        || code == "invalid-tool-call"
        || code == "schema-mismatch"
        || code == "staging-unsupported"
        || code == "unknown-tool"
}

pub(super) fn validated_tool_result(
    mut result: Map<String, Value>,
    capability: &Capability,
) -> Map<String, Value> {
    if result.get("ok").and_then(Value::as_bool).is_some() {
        if result.get("ok") == Some(&Value::Bool(false))
            && result.get("error").and_then(Value::as_object).is_none()
        {
            result.insert(
                "error".to_owned(),
                json!({
                    "code": "invalid-capability-result",
                    "message": format!("capability {} returned an invalid result", capability.id),
                }),
            );
        }
        return result;
    }
    result.insert("ok".to_owned(), Value::Bool(false));
    result.insert(
        "error".to_owned(),
        json!({
            "code": "invalid-capability-result",
            "message": format!("capability {} returned an invalid result", capability.id),
        }),
    );
    result
}

pub(super) fn tool_error(code: &str, message: &str) -> Map<String, Value> {
    object(json!({"ok": false, "error": {"code": code, "message": message}}))
}
