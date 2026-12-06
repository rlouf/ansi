//! Projects journal events into chat messages, repairing unanswered tool calls
//! so the model never sees a conversation the provider would reject.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::error::AgentError;

use super::PromptComponent;
use super::values::{compact_json, event_text, nonempty_event_text, object, runtime_json_object};

#[derive(Clone)]
struct MessageEntry {
    event: Map<String, Value>,
    message: Map<String, Value>,
}

pub(super) fn from_message_boundary(events: &[Map<String, Value>]) -> Vec<Map<String, Value>> {
    let mut start = 0;
    while start < events.len() && event_text(&events[start], "type") == "tool_result" {
        start += 1;
    }
    events[start..].to_vec()
}

pub(super) fn project_timeline(
    events: &[Map<String, Value>],
    historical: bool,
) -> Result<Vec<PromptComponent>, AgentError> {
    let entries = message_entries(events)?;
    let entries = answered_entries(entries);
    let mut components = Vec::new();
    let mut tool_names: HashMap<String, String> = HashMap::new();
    for entry in entries {
        let role = event_text(&entry.message, "role");
        let kind = if role == "tool" {
            "tool_result"
        } else if role == "assistant" {
            "assistant_message"
        } else {
            "user_message"
        };
        let tool_call_id = event_text(&entry.event, "tool_call_id");
        let tool_name = tool_names.get(tool_call_id).cloned().unwrap_or_default();
        let data = timeline_component_data(&entry, &tool_name);
        record_tool_names(&entry.message, &mut tool_names);
        components.push(PromptComponent {
            kind: kind.to_owned(),
            data,
            message: Some(entry.message),
            representation: "full".to_owned(),
            source_object_id: None,
            links: Vec::new(),
            object_id: None,
            historical,
        });
    }
    Ok(components)
}

fn message_entries(events: &[Map<String, Value>]) -> Result<Vec<MessageEntry>, AgentError> {
    let mut entries = Vec::new();
    let mut tool_call_ids = HashSet::new();
    for (index, event) in events.iter().enumerate() {
        let message = project_message(event, index, &tool_call_ids)?;
        let Some(message) = message else { continue };
        record_call_ids(&message, &mut tool_call_ids);
        entries.push(MessageEntry {
            event: event.clone(),
            message,
        });
    }
    Ok(entries)
}

fn project_message(
    event: &Map<String, Value>,
    index: usize,
    tool_call_ids: &HashSet<String>,
) -> Result<Option<Map<String, Value>>, AgentError> {
    let mut role = event_text(event, "role");
    let event_type = event_text(event, "type");
    if role != "user" && role != "assistant" {
        if event_type == "user_message" {
            role = "user";
        } else if event_type == "model" || event_type == "turn_aborted" {
            role = "assistant";
        } else {
            role = "";
        }
    }
    if !role.is_empty() {
        let content = event_text(event, "content");
        let anthropic_thinking = (role == "assistant")
            .then(|| {
                event
                    .get("_anthropic_thinking")
                    .and_then(Value::as_array)
                    .filter(|blocks| !blocks.is_empty())
            })
            .flatten();
        if role == "assistant"
            && let Some(tool_calls) = event.get("tool_calls").and_then(Value::as_array)
        {
            let content = if content.is_empty() {
                Value::Null
            } else {
                Value::String(content.to_owned())
            };
            let mut message = object(json!({
                "role": "assistant",
                "content": content,
                "tool_calls": repair_tool_calls(tool_calls),
            }));
            if let Some(thinking_blocks) = anthropic_thinking {
                message.insert(
                    "_anthropic_thinking".to_owned(),
                    Value::Array(thinking_blocks.clone()),
                );
            }
            return Ok(Some(message));
        }
        if content.is_empty() && anthropic_thinking.is_none() {
            return Ok(None);
        }
        let mut message = object(json!({
            "role": role,
            "content": content,
        }));
        if let Some(thinking_blocks) = anthropic_thinking {
            message.insert(
                "_anthropic_thinking".to_owned(),
                Value::Array(thinking_blocks.clone()),
            );
        }
        return Ok(Some(message));
    }
    if event_type == "tool_call" {
        let call_id = nonempty_event_text(event, "id")
            .or_else(|| nonempty_event_text(event, "tool_call_id"))
            .unwrap_or_else(|| format!("call-{index}"));
        if tool_call_ids.contains(&call_id) {
            return Ok(None);
        }
        let input = event
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        return Ok(Some(object(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": call_id,
                "type": "function",
                "function": {
                    "name": event_text(event, "name"),
                    "arguments": compact_json(&Value::Object(input))?,
                },
            }],
        }))));
    }
    if event_type == "tool_result" {
        let call_id = event_text(event, "tool_call_id");
        if !call_id.is_empty() && tool_call_ids.contains(call_id) {
            let mut result = event
                .get("result")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let content = match render_plain_tool_result(&result) {
                Some(plain) => plain,
                None => {
                    if let Some(metadata) =
                        result.get_mut("metadata").and_then(Value::as_object_mut)
                        && let Some(command) = metadata.get("command").and_then(Value::as_str)
                    {
                        let preview = crate::executor::command_preview(command);
                        if preview != command {
                            metadata.insert("command".to_owned(), Value::String(preview));
                        }
                    }
                    runtime_json_object(&result)?
                }
            };
            return Ok(Some(object(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": content,
            }))));
        }
        let mut rendered = event.clone();
        for private_field in [
            "prompt_trace",
            "tool_call_object_id",
            "tool_result_object_id",
            "prompt_component_object_id",
            "source_object_id",
            "model_telemetry",
        ] {
            rendered.remove(private_field);
        }
        return Ok(Some(object(json!({
            "role": "user",
            "content": format!("Tool result JSON:\n{}", compact_json(&Value::Object(rendered))?),
        }))));
    }
    Ok(None)
}

fn render_plain_tool_result(result: &Map<String, Value>) -> Option<String> {
    const ALLOWED_TOP_KEYS: &[&str] = &["ok", "content", "metadata", "error", "stop"];
    const SHELL_META_KEYS: &[&str] = &[
        "command",
        "status",
        "duration_ms",
        "timed_out",
        "stdout_truncated",
        "stderr_truncated",
        "stdout_output_path",
        "stderr_output_path",
    ];
    if result
        .keys()
        .any(|key| !ALLOWED_TOP_KEYS.contains(&key.as_str()))
    {
        return None;
    }
    if let Some(meta) = result.get("metadata")
        && !meta.is_null()
    {
        let meta_obj = meta.as_object()?;
        if meta_obj
            .keys()
            .any(|key| !SHELL_META_KEYS.contains(&key.as_str()))
        {
            return None;
        }
    }
    let items = result.get("content")?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
        let obj = item.as_object()?;
        if obj.len() != 2 || obj.get("type").and_then(Value::as_str) != Some("text") {
            return None;
        }
        parts.push(obj.get("text")?.as_str()?);
    }
    let mut error_line: Option<String> = None;
    if result.get("ok") == Some(&Value::Bool(false))
        && let Some(err) = result.get("error").and_then(Value::as_object)
    {
        let code = err.get("code").and_then(Value::as_str).unwrap_or("");
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("");
        // `bash-failed` and `bash-timeout` derive `error.message` directly from the
        // rendered text content (sometimes flattening all of stdout/stderr onto one
        // line), so appending it would duplicate output already shown in `parts`.
        if !matches!(code, "bash-failed" | "bash-timeout")
            && !msg.is_empty()
            && !parts.iter().any(|part| part.contains(msg))
        {
            error_line = Some(if code.is_empty() {
                format!("error: {msg}")
            } else {
                format!("error ({code}): {msg}")
            });
        }
    }
    let mut rendered = String::new();
    let last_is_meter = parts
        .last()
        .is_some_and(|part| part.starts_with("[meter] "));
    let body_len = if error_line.is_some() && last_is_meter {
        parts.len().saturating_sub(1)
    } else {
        parts.len()
    };
    for part in &parts[..body_len] {
        append_plain_part(&mut rendered, part);
    }
    if let Some(err_line) = &error_line {
        append_plain_part(&mut rendered, err_line);
        if last_is_meter && let Some(meter) = parts.last() {
            append_plain_part(&mut rendered, meter);
        }
    }
    Some(rendered)
}

fn append_plain_part(rendered: &mut String, part: &str) {
    if part.is_empty() {
        return;
    }
    if !rendered.is_empty() && !rendered.ends_with('\n') && !part.starts_with('\n') {
        rendered.push('\n');
    }
    rendered.push_str(part);
}

fn repair_tool_calls(tool_calls: &[Value]) -> Vec<Value> {
    let mut repaired = Vec::new();
    for call in tool_calls {
        let Some(call_map) = call.as_object() else {
            repaired.push(call.clone());
            continue;
        };
        let Some(function) = call_map.get("function").and_then(Value::as_object) else {
            repaired.push(call.clone());
            continue;
        };
        let Some(arguments) = function.get("arguments").and_then(Value::as_str) else {
            repaired.push(call.clone());
            continue;
        };
        if serde_json::from_str::<Value>(arguments).is_ok() {
            repaired.push(call.clone());
            continue;
        }
        let mut function = function.clone();
        let mut truncated_arguments = String::new();
        for (character_count, character) in arguments.chars().enumerate() {
            if character_count == 200 {
                break;
            }
            truncated_arguments.push(character);
        }
        function.insert(
            "arguments".to_owned(),
            Value::String(format!(
                "{{\"truncated_arguments\": {}}}",
                serde_json::to_string(&truncated_arguments)
                    .expect("a JSON string payload always serializes"),
            )),
        );
        let mut call = call_map.clone();
        call.insert("function".to_owned(), Value::Object(function));
        repaired.push(Value::Object(call));
    }
    repaired
}

fn answered_entries(entries: Vec<MessageEntry>) -> Vec<MessageEntry> {
    let mut answered_ids = HashSet::new();
    for entry in &entries {
        if event_text(&entry.message, "role") == "tool" {
            let id = event_text(&entry.message, "tool_call_id");
            answered_ids.insert(id.to_owned());
        }
    }
    let mut kept = Vec::new();
    let mut kept_call_ids = HashSet::new();
    for entry in entries {
        if has_unanswered_call(&entry.message, &answered_ids) {
            continue;
        }
        record_call_ids(&entry.message, &mut kept_call_ids);
        kept.push(entry);
    }
    let mut answered = Vec::new();
    for entry in kept {
        if event_text(&entry.message, "role") != "tool"
            || kept_call_ids.contains(event_text(&entry.message, "tool_call_id"))
        {
            answered.push(entry);
        }
    }
    answered
}

fn has_unanswered_call(message: &Map<String, Value>, answered: &HashSet<String>) -> bool {
    if event_text(message, "role") != "assistant" {
        return false;
    }
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return false;
    };
    for call in calls {
        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
        if !id.is_empty() && !answered.contains(id) {
            return true;
        }
    }
    false
}

fn record_call_ids(message: &Map<String, Value>, ids: &mut HashSet<String>) {
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for call in calls {
        let Some(id) = call.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !id.is_empty() {
            ids.insert(id.to_owned());
        }
    }
}

fn record_tool_names(message: &Map<String, Value>, names: &mut HashMap<String, String>) {
    let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for call in calls {
        let Some(id) = call.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = call
            .get("function")
            .and_then(Value::as_object)
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !id.is_empty() && !name.is_empty() {
            names.insert(id.to_owned(), name.to_owned());
        }
    }
}

fn timeline_component_data(entry: &MessageEntry, tool_name: &str) -> Map<String, Value> {
    let mut data = object(json!({
        "message": entry.message,
        "source_event_type": event_text(&entry.event, "type"),
        "source_event_role": event_text(&entry.event, "role"),
    }));
    if !tool_name.is_empty() {
        data.insert(
            "source_tool_name".to_owned(),
            Value::String(tool_name.to_owned()),
        );
    }
    let event_type = event_text(&entry.event, "type");
    if event_type == "tool_result" {
        data.insert(
            "source_tool_call_id".to_owned(),
            Value::String(event_text(&entry.event, "tool_call_id").to_owned()),
        );
        if let Some(result) = entry.event.get("result").and_then(Value::as_object) {
            data.insert(
                "source_tool_result".to_owned(),
                Value::Object(result.clone()),
            );
        }
    } else if event_type == "tool_call" {
        let call_id = nonempty_event_text(&entry.event, "tool_call_id")
            .or_else(|| nonempty_event_text(&entry.event, "id"))
            .unwrap_or_default();
        data.insert("source_tool_call_id".to_owned(), Value::String(call_id));
        data.insert(
            "source_tool_name".to_owned(),
            Value::String(event_text(&entry.event, "name").to_owned()),
        );
        let input = entry
            .event
            .get("input")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        data.insert("source_tool_input".to_owned(), Value::Object(input));
    } else if event_type == "model"
        && let Some(tool_calls) = entry.event.get("tool_calls").and_then(Value::as_array)
    {
        data.insert(
            "source_model_tool_calls".to_owned(),
            Value::Array(tool_calls.clone()),
        );
    }
    data
}

pub(super) fn component_messages(components: &[PromptComponent]) -> Vec<Map<String, Value>> {
    let mut messages = Vec::new();
    for component in components {
        if let Some(message) = &component.message {
            messages.push(message.clone());
        }
    }
    messages
}
