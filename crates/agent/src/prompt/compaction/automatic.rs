//! Deterministic fallback prompt transforms (`StructuralTrim` and `DropOldest`)
//! that bound prompt size while respecting harness and agent pins and tool-pair
//! integrity.

use std::collections::HashSet;

use ansi_substrate::hash_bytes;
use serde_json::{Map, Value, json};

use crate::error::AgentError;

use super::super::PromptComponent;
use super::super::values::{event_text, object};
use super::{
    PromptTransform, assistant_call_ids, estimated_component_tokens, estimated_prompt_tokens,
    is_pinned, is_result_for_calls,
};

pub(super) fn transform_producer(transform: &PromptTransform) -> Option<&'static str> {
    match transform {
        PromptTransform::None | PromptTransform::DropOldest { .. } => None,
        PromptTransform::StructuralTrim { .. } => Some("PromptStructuralTrim:v1"),
    }
}

pub(super) fn apply_automatic_transform(
    components: Vec<PromptComponent>,
    transform: &PromptTransform,
    pinned_ids: &HashSet<String>,
) -> Result<Vec<PromptComponent>, AgentError> {
    match transform {
        PromptTransform::None => Ok(components),
        PromptTransform::StructuralTrim { max_content_chars } => {
            apply_structural_trim(components, *max_content_chars, pinned_ids)
        }
        PromptTransform::DropOldest { max_tokens } => {
            apply_drop_oldest(components, *max_tokens, pinned_ids)
        }
    }
}

fn apply_structural_trim(
    components: Vec<PromptComponent>,
    max_content_chars: usize,
    pinned_ids: &HashSet<String>,
) -> Result<Vec<PromptComponent>, AgentError> {
    let mut transformed = Vec::with_capacity(components.len());
    for component in components {
        if should_structurally_trim(&component, max_content_chars, pinned_ids) {
            transformed.push(trimmed_component(component)?);
        } else {
            transformed.push(component);
        }
    }
    Ok(transformed)
}

fn should_structurally_trim(
    component: &PromptComponent,
    max_content_chars: usize,
    pinned_ids: &HashSet<String>,
) -> bool {
    if is_pinned(component, pinned_ids) {
        return false;
    }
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
    pinned_ids: &HashSet<String>,
) -> Result<Vec<PromptComponent>, AgentError> {
    while estimated_prompt_tokens(&components)? > max_tokens {
        let Some(index) = oldest_droppable_historical_message(&components, pinned_ids) else {
            break;
        };
        let call_ids: HashSet<String> = assistant_call_ids(&components[index])
            .into_iter()
            .map(str::to_owned)
            .collect();
        let call_id_refs: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
        let mut remaining = Vec::with_capacity(components.len() - 1);
        for (candidate_index, component) in components.into_iter().enumerate() {
            if candidate_index == index {
                continue;
            }
            if candidate_index > index && is_result_for_calls(&component, &call_id_refs) {
                continue;
            }
            remaining.push(component);
        }
        components = remaining;
    }
    Ok(components)
}

fn component_message_content(component: &PromptComponent) -> &str {
    component
        .message
        .as_ref()
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn oldest_droppable_historical_message(
    components: &[PromptComponent],
    pinned_ids: &HashSet<String>,
) -> Option<usize> {
    let mut active_call_ids: HashSet<&str> = HashSet::new();
    for component in components {
        active_call_ids.extend(assistant_call_ids(component));
    }
    for (index, component) in components.iter().enumerate() {
        if component.data.get("historical") != Some(&Value::Bool(true))
            || component.message.is_none()
            || is_pinned(component, pinned_ids)
        {
            continue;
        }
        // Never drop a tool result independently while its parent assistant call remains.
        if is_result_for_calls(component, &active_call_ids) {
            continue;
        }
        // Never drop an assistant tool-call message if any matching tool result is pinned.
        let call_ids: HashSet<&str> = assistant_call_ids(component).into_iter().collect();
        if !call_ids.is_empty()
            && components[index + 1..].iter().any(|candidate| {
                is_result_for_calls(candidate, &call_ids) && is_pinned(candidate, pinned_ids)
            })
        {
            continue;
        }
        return Some(index);
    }
    None
}
