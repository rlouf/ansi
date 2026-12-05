//! Journal drafts, trace rows, and effect records a run writes.
//! Every durable fact the runner produces is shaped here.

use std::collections::HashMap;

use ansi_journal::DraftEvent;
use ansi_substrate::{Derivation, Domain, Object, canonical_json, derive};
use serde_json::{Map, Value, json};

use crate::capability::{Capability, DeliverySemantics, IdSource};
use crate::error::AgentError;
use crate::invocation::AgentInvocation;
use crate::trace::TraceBatch;

use super::TraceProjection;
use super::tool_calls::ParsedToolCall;
use super::values::{object, text_value};

pub(super) struct EffectCompletionContext {
    pub(super) identity: EffectIdentity,
    pub(super) capability: Capability,
    pub(super) params: Map<String, Value>,
}

pub(super) struct EffectIdentity {
    pub(super) key: String,
    pub(super) scope: String,
    pub(super) semantics: DeliverySemantics,
}

pub(super) struct EffectRecord<'a> {
    pub(super) status: &'a str,
    pub(super) identity: &'a EffectIdentity,
    pub(super) capability: &'a Capability,
    pub(super) caused_by: &'a str,
    pub(super) params: &'a Map<String, Value>,
    pub(super) result: Option<Map<String, Value>>,
}

pub(super) fn next_event_id(source: &mut dyn IdSource) -> Result<String, AgentError> {
    let id = source.next_id()?;
    if id.is_empty() {
        return Err(AgentError::identity("event id must not be empty"));
    }
    Ok(id)
}

pub(super) fn model_payload(
    message: &Map<String, Value>,
    prompt_object_id: &str,
) -> Map<String, Value> {
    let mut payload = Map::new();
    if let Some(reasoning) = message.get("reasoning_content").and_then(Value::as_str)
        && !reasoning.is_empty()
    {
        payload.insert("reasoning".to_owned(), Value::String(reasoning.to_owned()));
    }
    if let Some(thinking_blocks) = message.get("_anthropic_thinking").and_then(Value::as_array)
        && !thinking_blocks.is_empty()
    {
        payload.insert(
            "_anthropic_thinking".to_owned(),
            Value::Array(thinking_blocks.clone()),
        );
    }
    if let Some(content) = message.get("content").and_then(Value::as_str)
        && !content.is_empty()
    {
        payload.insert("content".to_owned(), Value::String(content.to_owned()));
    }
    let tool_calls = assistant_tool_calls(message);
    if !tool_calls.is_empty() {
        payload.insert("tool_calls".to_owned(), Value::Array(tool_calls));
    }
    payload.insert(
        "prompt_object_id".to_owned(),
        Value::String(prompt_object_id.to_owned()),
    );
    payload.insert(
        "_timeline_type".to_owned(),
        Value::String("model".to_owned()),
    );
    payload
}

pub(super) fn assistant_tool_calls(message: &Map<String, Value>) -> Vec<Value> {
    let mut calls = Vec::new();
    let Some(values) = message.get("tool_calls").and_then(Value::as_array) else {
        return calls;
    };
    for value in values {
        if value.is_object() {
            calls.push(value.clone());
        }
    }
    calls
}

pub(super) fn model_draft(
    invocation: &AgentInvocation,
    payload: Map<String, Value>,
    event_id: &str,
    caused_by: Option<String>,
) -> DraftEvent {
    draft_with_invocation_context(
        invocation,
        "ansi.model_call.completed".to_owned(),
        invocation.event_source.clone(),
        payload,
        Some(format!("ansi.model_call.completed:{event_id}")),
        caused_by,
    )
}

pub(super) fn tool_draft(
    invocation: &AgentInvocation,
    event_type: &str,
    payload: Map<String, Value>,
    event_id: &str,
    caused_by: Option<&str>,
) -> DraftEvent {
    draft_with_invocation_context(
        invocation,
        event_type.to_owned(),
        invocation.event_source.clone(),
        payload,
        Some(format!("{event_type}:{event_id}")),
        caused_by.map(str::to_owned),
    )
}

pub(super) fn draft_with_invocation_context(
    invocation: &AgentInvocation,
    event_type: String,
    source: String,
    payload: Map<String, Value>,
    idempotency_key: Option<String>,
    caused_by: Option<String>,
) -> DraftEvent {
    DraftEvent {
        event_type,
        source,
        payload,
        idempotency_key,
        caused_by,
        session_id: invocation.session_id.clone(),
        run_id: invocation.run_id.clone(),
        turn_id: invocation.turn_id.clone(),
    }
}

pub(super) fn record_model_trace(
    trace: &mut TraceBatch,
    prompt_object_id: &str,
    payload: &Map<String, Value>,
) -> Result<String, AgentError> {
    let mut message = Map::new();
    if let Some(content) = payload.get("content") {
        message.insert("content".to_owned(), content.clone());
    }
    if let Some(reasoning) = payload.get("reasoning") {
        message.insert("reasoning_content".to_owned(), reasoning.clone());
    }
    if let Some(thinking_blocks) = payload.get("_anthropic_thinking") {
        message.insert("_anthropic_thinking".to_owned(), thinking_blocks.clone());
    }
    if let Some(tool_calls) = payload.get("tool_calls") {
        message.insert("tool_calls".to_owned(), tool_calls.clone());
    }
    let assistant_id = trace.insert_object(Object {
        kind: "assistant_message".to_owned(),
        schema: "ansi.model_output.v1".to_owned(),
        data: object(json!({
            "message": message,
            "model_output": {"message": message},
        })),
        links: vec![prompt_object_id.to_owned()],
    })?;
    trace.insert_derivation(Derivation {
        producer: "ModelResponse".to_owned(),
        output_id: assistant_id.clone(),
        input_ids: vec![prompt_object_id.to_owned()],
        params: Map::new(),
    })?;
    Ok(assistant_id)
}

pub(super) fn record_tool_call_trace(
    trace: &mut TraceBatch,
    payload: &Map<String, Value>,
    assistant_object_id: Option<&str>,
) -> Result<String, AgentError> {
    let Some(assistant_object_id) = assistant_object_id else {
        return Err(AgentError::trace(
            "tool call trace is missing its assistant source",
        ));
    };
    let call_id = text_value(payload, "tool_call_id");
    let name = text_value(payload, "name");
    let input = payload
        .get("input")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut data = object(json!({
        "tool_call_id": call_id,
        "name": name,
        "input": input,
    }));
    if let Some(arguments) = payload.get("arguments").and_then(Value::as_str) {
        data.insert("arguments".to_owned(), Value::String(arguments.to_owned()));
    }
    let call_object_id = trace.insert_object(Object {
        kind: "tool_call".to_owned(),
        schema: "ansi.tool_call.v1".to_owned(),
        data,
        links: vec![assistant_object_id.to_owned()],
    })?;
    trace.insert_derivation(Derivation {
        producer: "ToolCallProjection".to_owned(),
        output_id: call_object_id.clone(),
        input_ids: vec![assistant_object_id.to_owned()],
        params: object(json!({"tool_call_id": call_id, "name": name})),
    })?;
    Ok(call_object_id)
}

pub(super) fn record_tool_result_trace(
    trace: &mut TraceBatch,
    payload: &Map<String, Value>,
    call_object_id: &str,
) -> Result<String, AgentError> {
    let call_id = text_value(payload, "tool_call_id");
    let name = text_value(payload, "name");
    let mut data = object(json!({"tool_call_id": call_id, "name": name}));
    if let Some(tool_result) = payload.get("result") {
        data.insert("result".to_owned(), tool_result.clone());
    }
    if let Some(telemetry) = payload.get("model_telemetry") {
        data.insert("model_telemetry".to_owned(), telemetry.clone());
    }
    let result_object_id = trace.insert_object(Object {
        kind: "tool_result".to_owned(),
        schema: "ansi.tool_result.v1".to_owned(),
        data,
        links: vec![call_object_id.to_owned()],
    })?;
    trace.insert_derivation(Derivation {
        producer: "ToolExecution".to_owned(),
        output_id: result_object_id.clone(),
        input_ids: vec![call_object_id.to_owned()],
        params: object(json!({"tool_call_id": call_id, "name": name})),
    })?;
    Ok(result_object_id)
}

pub(super) fn current_event_views(
    drafts: &[DraftEvent],
    projection: &TraceProjection,
) -> Vec<Map<String, Value>> {
    let mut views = Vec::new();
    for draft in drafts {
        let timeline_type = draft
            .payload
            .get("_timeline_type")
            .and_then(Value::as_str)
            .unwrap_or(draft.event_type.as_str());
        let mut view = Map::new();
        view.insert("type".to_owned(), Value::String(timeline_type.to_owned()));
        let event_id = draft_event_id(draft);
        if let Some(event_id) = &event_id {
            view.insert("id".to_owned(), Value::String(event_id.clone()));
        }
        if let Some(caused_by) = &draft.caused_by {
            view.insert("caused_by".to_owned(), Value::String(caused_by.clone()));
        }
        for (key, value) in &draft.payload {
            if key != "_timeline_type" {
                view.insert(key.clone(), value.clone());
            }
        }
        if let Some(event_id) = event_id {
            if timeline_type == "model" {
                if let Some((prompt_id, assistant_id)) = projection.models.get(&event_id) {
                    view.insert(
                        "prompt_trace".to_owned(),
                        json!({
                            "prompt_object_id": prompt_id,
                            "assistant_message_object_id": assistant_id,
                        }),
                    );
                }
            } else if timeline_type == "tool_call" {
                if let Some(call_id) = projection.tool_calls.get(&event_id) {
                    view.insert(
                        "tool_call_object_id".to_owned(),
                        Value::String(call_id.clone()),
                    );
                }
            } else if timeline_type == "tool_result" {
                let call_id = view
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(call_object_id) = projection.tool_calls.get(call_id) {
                    view.insert(
                        "tool_call_object_id".to_owned(),
                        Value::String(call_object_id.clone()),
                    );
                }
                if let Some(result_object_id) = projection.tool_results.get(&event_id) {
                    view.insert(
                        "tool_result_object_id".to_owned(),
                        Value::String(result_object_id.clone()),
                    );
                }
            }
        }
        views.push(view);
    }
    views
}

fn draft_event_id(draft: &DraftEvent) -> Option<String> {
    let key = draft.idempotency_key.as_deref()?;
    let prefix = format!("{}:", draft.event_type);
    let id = key.strip_prefix(&prefix)?.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_owned())
    }
}

pub(super) fn terminal_tool_result<'a>(
    drafts: &'a [DraftEvent],
    call_id: &str,
) -> Option<&'a DraftEvent> {
    for draft in drafts.iter().rev() {
        if draft.payload.get("_timeline_type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        if draft.payload.get("tool_call_id").and_then(Value::as_str) != Some(call_id) {
            continue;
        }
        let status = draft
            .payload
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("");
        if status == "completed"
            || status == "failed"
            || status == "refused"
            || status == "cancelled"
            || status == "timed_out"
        {
            return Some(draft);
        }
    }
    None
}

pub(super) fn effect_identity(
    invocation: &AgentInvocation,
    capability: &Capability,
    parsed: &ParsedToolCall,
    params: &Map<String, Value>,
    effect_occurrences: &mut HashMap<String, usize>,
) -> Result<Option<EffectIdentity>, AgentError> {
    let Some(semantics) = capability.delivery_semantics else {
        return Ok(None);
    };
    let scope = invocation
        .effect_scope
        .as_deref()
        .or(invocation.source_queue_item_id.as_deref())
        .unwrap_or(parsed.call_id.as_str());
    let base_value = json!({
        "scope": scope,
        "operation": capability.id.as_str(),
        "params": params,
    });
    let base_bytes =
        canonical_json(&base_value).map_err(|error| AgentError::identity(error.to_string()))?;
    let base_key = format!("effect:{}", derive(Domain::Chain, &base_bytes));
    let occurrence = {
        let count = effect_occurrences.entry(base_key.clone()).or_insert(0);
        let current = *count;
        *count = count.saturating_add(1);
        current
    };
    let key = if occurrence == 0 {
        base_key
    } else {
        let value = json!({
            "scope": scope,
            "operation": capability.id.as_str(),
            "params": params,
            "occurrence": occurrence,
        });
        let bytes =
            canonical_json(&value).map_err(|error| AgentError::identity(error.to_string()))?;
        format!("effect:{}", derive(Domain::Chain, &bytes))
    };
    Ok(Some(EffectIdentity {
        key,
        scope: scope.to_owned(),
        semantics,
    }))
}

pub(super) fn effect_terminal_status(
    semantics: DeliverySemantics,
    result: &Map<String, Value>,
) -> &'static str {
    if result.get("ok") == Some(&Value::Bool(true)) {
        return "completed";
    }
    if semantics == DeliverySemantics::UnsafeToRetry {
        // A shell command that exited cleanly with an observed non-zero status
        // (e.g. `grep` exit 1 or a failing test) has a known outcome; only
        // timeouts, crashes, aborts, or missing exit status are ambiguous.
        let observed_exit = result
            .get("metadata")
            .and_then(Value::as_object)
            .is_some_and(|meta| {
                meta.get("status")
                    .and_then(Value::as_i64)
                    .is_some_and(|status| status >= 0)
                    && meta.get("timed_out") == Some(&Value::Bool(false))
            });
        if observed_exit {
            "completed"
        } else {
            "ambiguous"
        }
    } else {
        "failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_nonzero_bash_exit_records_completed_not_ambiguous() {
        let clean_nonzero = json!({
            "ok": false,
            "metadata": { "status": 1, "timed_out": false }
        });
        assert_eq!(
            effect_terminal_status(
                DeliverySemantics::UnsafeToRetry,
                clean_nonzero.as_object().unwrap()
            ),
            "completed"
        );

        let timed_out = json!({
            "ok": false,
            "metadata": { "status": 124, "timed_out": true }
        });
        assert_eq!(
            effect_terminal_status(
                DeliverySemantics::UnsafeToRetry,
                timed_out.as_object().unwrap()
            ),
            "ambiguous"
        );

        let crashed_without_status = json!({
            "ok": false,
            "error": { "code": "execution_failed" }
        });
        assert_eq!(
            effect_terminal_status(
                DeliverySemantics::UnsafeToRetry,
                crashed_without_status.as_object().unwrap()
            ),
            "ambiguous"
        );

        let killed_shell = json!({
            "ok": false,
            "metadata": { "status": -1, "timed_out": false }
        });
        assert_eq!(
            effect_terminal_status(
                DeliverySemantics::UnsafeToRetry,
                killed_shell.as_object().unwrap()
            ),
            "ambiguous"
        );
    }
}
