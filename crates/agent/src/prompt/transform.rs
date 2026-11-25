//! Prompt transforms: structural trimming and dropping the oldest history
//! so a long conversation still fits the model's window.

use std::collections::HashSet;

use ansi_substrate::{canonical_json, hash_bytes};
use serde_json::{Map, Value, json};

use crate::error::AgentError;

use super::values::{compact_json, event_text, object};
use super::{PromptComponent, PromptTransform};

pub(super) fn transform_producer(transform: &PromptTransform) -> Option<&'static str> {
    match transform {
        PromptTransform::None | PromptTransform::DropOldest { .. } => None,
        PromptTransform::StructuralTrim { .. } => Some("PromptStructuralTrim:v1"),
    }
}

pub(super) fn apply_transform(
    components: Vec<PromptComponent>,
    transform: &PromptTransform,
) -> Result<Vec<PromptComponent>, AgentError> {
    match transform {
        PromptTransform::None => Ok(components),
        PromptTransform::StructuralTrim { max_content_chars } => {
            apply_structural_trim(components, *max_content_chars)
        }
        PromptTransform::DropOldest { max_tokens } => apply_drop_oldest(components, *max_tokens),
    }
}

fn apply_structural_trim(
    components: Vec<PromptComponent>,
    max_content_chars: usize,
) -> Result<Vec<PromptComponent>, AgentError> {
    let mut transformed = Vec::with_capacity(components.len());
    for component in components {
        if should_structurally_trim(&component, max_content_chars) {
            transformed.push(trimmed_component(component)?);
        } else {
            transformed.push(component);
        }
    }
    Ok(transformed)
}

fn should_structurally_trim(component: &PromptComponent, max_content_chars: usize) -> bool {
    if component.data.get("historical") != Some(&Value::Bool(true)) {
        return false;
    }
    if component.kind != "tool_result" {
        return false;
    }
    let name = event_text(&component.data, "source_tool_name");
    if name != "read" && name != "grep" && name != "bash" {
        return false;
    }
    component_message_content(component).chars().count() > max_content_chars
}

fn trimmed_component(component: PromptComponent) -> Result<PromptComponent, AgentError> {
    let Some(source_object_id) = component.object_id.clone() else {
        return Err(AgentError::trace(
            "prompt compaction source is missing its object id",
        ));
    };
    let content = component_message_content(&component);
    let call_id = event_text(&component.data, "source_tool_call_id");
    let stub = render_stub(&component, &source_object_id)?;
    let message = if component
        .message
        .as_ref()
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        == Some("tool")
    {
        object(json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": stub,
        }))
    } else {
        object(json!({"role": "user", "content": stub}))
    };
    let mut trim = object(json!({
        "trimmed": true,
        "trim_method": "structural",
        "raw_content_address": hash_bytes(content.as_bytes()).to_string(),
        "raw_content_chars": content.chars().count(),
        "raw_content_bytes": content.len(),
        "source_object_id": source_object_id,
    }));
    if !call_id.is_empty() {
        trim.insert("tool_call_id".to_owned(), Value::String(call_id.to_owned()));
    }
    if let Some(result) = component
        .data
        .get("source_tool_result")
        .and_then(Value::as_object)
    {
        trim.insert(
            "tool_result".to_owned(),
            Value::Object(trimmed_tool_result(result)),
        );
    }
    Ok(PromptComponent {
        kind: "compacted_context".to_owned(),
        data: object(json!({
            "method": "structural_trim",
            "source_kind": component.kind,
            "trim": trim,
            "message": message,
            "source_object_id": source_object_id,
        })),
        message: Some(message),
        representation: "stub".to_owned(),
        source_object_id: Some(source_object_id.clone()),
        links: vec![source_object_id],
        object_id: None,
    })
}

fn trimmed_tool_result(result: &Map<String, Value>) -> Map<String, Value> {
    let mut trimmed = Map::new();
    for key in ["ok", "metadata", "error"] {
        if let Some(value) = result.get(key)
            && !value.is_null()
        {
            trimmed.insert(key.to_owned(), value.clone());
        }
    }
    let mut content = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            let Some(item) = item.as_object() else {
                continue;
            };
            let item_type = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                content.push(json!({
                    "type": if item_type.is_empty() { "text" } else { item_type },
                    "text_address": hash_bytes(text.as_bytes()).to_string(),
                    "text_chars": text.chars().count(),
                    "text_lines": line_count(text),
                }));
            } else {
                content.push(json!({
                    "type": if item_type.is_empty() { "unknown" } else { item_type },
                }));
            }
        }
    }
    if !content.is_empty() {
        trimmed.insert("content".to_owned(), Value::Array(content));
    }
    trimmed
}

fn line_count(value: &str) -> usize {
    if value.is_empty() {
        return 0;
    }
    let trailing = usize::from(!value.ends_with('\n'));
    value.matches('\n').count() + trailing
}

fn render_stub(component: &PromptComponent, source_object_id: &str) -> Result<String, AgentError> {
    let tokens = estimated_component_tokens(component)?;
    Ok(format!(
        "[elided {} {tokens}~tok id={source_object_id} — re-run the original tool call to recover this content]",
        component.kind,
    ))
}

fn apply_drop_oldest(
    mut components: Vec<PromptComponent>,
    max_tokens: usize,
) -> Result<Vec<PromptComponent>, AgentError> {
    while estimated_prompt_tokens(&components)? > max_tokens {
        let Some(index) = oldest_historical_message(&components) else {
            break;
        };
        let call_ids = component_tool_call_ids(&components[index]);
        let mut remaining = Vec::with_capacity(components.len() - 1);
        for (candidate_index, component) in components.into_iter().enumerate() {
            if candidate_index == index {
                continue;
            }
            if candidate_index > index && is_result_for_calls(&component, &call_ids) {
                continue;
            }
            remaining.push(component);
        }
        components = remaining;
    }
    Ok(components)
}

fn estimated_prompt_tokens(components: &[PromptComponent]) -> Result<usize, AgentError> {
    let mut total = 0;
    for component in components {
        total += estimated_component_tokens(component)?;
    }
    Ok(total)
}

fn estimated_component_tokens(component: &PromptComponent) -> Result<usize, AgentError> {
    let text = if let Some(message) = &component.message {
        match message.get("content").and_then(Value::as_str) {
            Some(content) => content.to_owned(),
            None => compact_json(&Value::Object(message.clone()))?,
        }
    } else {
        let bytes = canonical_json(&Value::Object(component.data.clone()))
            .map_err(|error| AgentError::prompt(error.to_string()))?;
        String::from_utf8(bytes).map_err(|error| AgentError::prompt(error.to_string()))?
    };
    if text.is_empty() {
        return Ok(0);
    }
    Ok(text.chars().count().div_ceil(4).max(1))
}

fn component_message_content(component: &PromptComponent) -> &str {
    component
        .message
        .as_ref()
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn oldest_historical_message(components: &[PromptComponent]) -> Option<usize> {
    for (index, component) in components.iter().enumerate() {
        if component.data.get("historical") == Some(&Value::Bool(true))
            && component.message.is_some()
        {
            return Some(index);
        }
    }
    None
}

fn component_tool_call_ids(component: &PromptComponent) -> HashSet<String> {
    let mut call_ids = HashSet::new();
    let Some(calls) = component
        .message
        .as_ref()
        .and_then(|message| message.get("tool_calls"))
        .and_then(Value::as_array)
    else {
        return call_ids;
    };
    for call in calls {
        let Some(id) = call.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !id.is_empty() {
            call_ids.insert(id.to_owned());
        }
    }
    call_ids
}

fn is_result_for_calls(component: &PromptComponent, call_ids: &HashSet<String>) -> bool {
    if call_ids.is_empty() {
        return false;
    }
    let Some(message) = &component.message else {
        return false;
    };
    if message.get("role").and_then(Value::as_str) != Some("tool") {
        return false;
    }
    let call_id = message
        .get("tool_call_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    call_ids.contains(call_id)
}
