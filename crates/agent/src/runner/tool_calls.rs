//! The parsed shape of a model tool call and the outcome of running it.

use serde_json::{Map, Value};

use crate::capability::CapabilityId;

use super::records::EffectCompletionContext;
use super::schema::stable_json_error;

pub(super) struct ParsedToolCall {
    pub(super) call_id: String,
    pub(super) name: String,
    pub(super) arguments: String,
    pub(super) params: Map<String, Value>,
    pub(super) parse_error: Option<String>,
    pub(super) parse_error_code: &'static str,
    pub(super) function_present: bool,
}

impl ParsedToolCall {
    pub(super) fn from_value(value: Value, index: usize) -> Self {
        let call_id = value.get("id").and_then(Value::as_str).unwrap_or("");
        let call_id = if call_id.is_empty() {
            format!("call-{index}")
        } else {
            call_id.to_owned()
        };
        let Some(function) = value.get("function").and_then(Value::as_object) else {
            return ParsedToolCall {
                call_id,
                name: String::new(),
                arguments: "{}".to_owned(),
                params: Map::new(),
                parse_error: Some("tool call did not include a function payload".to_owned()),
                parse_error_code: "invalid-tool-call",
                function_present: false,
            };
        };
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let Some(arguments) = function.get("arguments").and_then(Value::as_str) else {
            return ParsedToolCall {
                call_id,
                name,
                arguments: "{}".to_owned(),
                params: Map::new(),
                parse_error: Some("function arguments were not a JSON object string".to_owned()),
                parse_error_code: "invalid-json-args",
                function_present: true,
            };
        };
        let value = serde_json::from_str::<Value>(arguments);
        match value {
            Ok(Value::Object(params)) => ParsedToolCall {
                call_id,
                name,
                arguments: arguments.to_owned(),
                params,
                parse_error: None,
                parse_error_code: "invalid-json-args",
                function_present: true,
            },
            Ok(Value::Null) => invalid_arguments(call_id, name, arguments),
            Ok(Value::Bool(_value)) => invalid_arguments(call_id, name, arguments),
            Ok(Value::Number(_value)) => invalid_arguments(call_id, name, arguments),
            Ok(Value::String(_value)) => invalid_arguments(call_id, name, arguments),
            Ok(Value::Array(_value)) => invalid_arguments(call_id, name, arguments),
            Err(error) => ParsedToolCall {
                call_id,
                name,
                arguments: arguments.to_owned(),
                params: Map::new(),
                parse_error: Some(stable_json_error(arguments, &error)),
                parse_error_code: "invalid-json-args",
                function_present: true,
            },
        }
    }
}

pub(super) struct ToolOutcome {
    pub(super) result_event_id: String,
    pub(super) stop: bool,
}

pub(super) struct ToolExecution {
    pub(super) capability_id: Option<CapabilityId>,
    pub(super) tool_result: Map<String, Value>,
    pub(super) stop: bool,
    pub(super) effect: Option<EffectCompletionContext>,
}

impl ToolExecution {
    pub(super) fn control(
        capability_id: &CapabilityId,
        tool_result: Map<String, Value>,
        stop: bool,
    ) -> Self {
        ToolExecution {
            capability_id: Some(capability_id.clone()),
            tool_result,
            stop,
            effect: None,
        }
    }
}

fn invalid_arguments(call_id: String, name: String, arguments: &str) -> ParsedToolCall {
    ParsedToolCall {
        call_id,
        name,
        arguments: arguments.to_owned(),
        params: Map::new(),
        parse_error: Some("function arguments JSON was not an object".to_owned()),
        parse_error_code: "invalid-json-args",
        function_present: true,
    }
}

pub(super) fn tool_call_id(value: &Value, index: usize) -> String {
    let id = value.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        format!("call-{index}")
    } else {
        id.to_owned()
    }
}
