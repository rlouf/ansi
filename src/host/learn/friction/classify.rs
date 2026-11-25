//! Per-event friction classification for `ansi learn`.

use std::collections::BTreeMap;

use ansi_dispatch::event_types as dispatch_events;
use ansi_journal::Event;
use serde_json::Value;

use crate::host::event_types;

use super::{FrictionItem, FrictionKind, MAX_SNIPPET_CHARS};

pub(super) struct CommandOccurrence {
    pub(super) session_id: String,
    pub(super) event_id: String,
    pub(super) cursor: u64,
    pub(super) timestamp_ms: i64,
    pub(super) command: String,
}

pub(super) type CommandCounts = BTreeMap<String, Vec<CommandOccurrence>>;

pub(super) fn extract_session_friction(
    session_id: &str,
    events: &[&Event],
    items: &mut Vec<FrictionItem>,
    command_counts: &mut CommandCounts,
) {
    let mut user_turns = 0_usize;
    let mut saw_model_reply = false;

    for event in events {
        match event.event_type.as_str() {
            dispatch_events::SESSION_MESSAGE_REQUESTED => {
                user_turns += 1;
                if user_turns >= 2
                    && saw_model_reply
                    && let Some(msg) = event.payload.get("message").and_then(Value::as_str)
                {
                    let trimmed = msg.trim();
                    if !trimmed.is_empty() && !is_acknowledgement(trimmed) {
                        items.push(item(
                            FrictionKind::UserCorrection,
                            session_id,
                            event,
                            format!(
                                "follow-up user turn #{user_turns}: {}",
                                truncate_snippet(trimmed, 120)
                            ),
                            Some(truncate_snippet(trimmed, MAX_SNIPPET_CHARS)),
                        ));
                    }
                }
            }
            event_types::MODEL_CALL_COMPLETED => {
                saw_model_reply = true;
            }
            event_types::TURN_FAILED => {
                let reason = event
                    .payload
                    .get("reason")
                    .or_else(|| event.payload.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed");
                items.push(item(
                    FrictionKind::MechanicalFailure,
                    session_id,
                    event,
                    format!("turn failed/aborted: {}", truncate_snippet(reason, 120)),
                    Some(truncate_snippet(reason, MAX_SNIPPET_CHARS)),
                ));
            }
            ansi_agent::PRE_FINISH_REJECTED_EVENT => {
                let attempt = event
                    .payload
                    .get("attempt")
                    .and_then(Value::as_u64)
                    .unwrap_or(1);
                let feedback = event
                    .payload
                    .get("feedback")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                items.push(item(
                    FrictionKind::MechanicalFailure,
                    session_id,
                    event,
                    format!("pre-finish hook rejected answer (attempt {attempt})"),
                    (!feedback.is_empty()).then(|| truncate_snippet(feedback, MAX_SNIPPET_CHARS)),
                ));
            }
            dispatch_events::ATTEMPT_FAILED => {
                let detail = event
                    .payload
                    .get("error")
                    .or_else(|| event.payload.get("detail"))
                    .and_then(Value::as_str)
                    .unwrap_or("attempt failed");
                items.push(item(
                    FrictionKind::MechanicalFailure,
                    session_id,
                    event,
                    format!("runtime attempt failed: {}", truncate_snippet(detail, 120)),
                    Some(truncate_snippet(detail, MAX_SNIPPET_CHARS)),
                ));
            }
            dispatch_events::DELIVERY_CONFLICTED => {
                classify_delivery_conflict(session_id, event, items);
            }
            dispatch_events::DELIVERY_ABORTED => {
                let reason = event
                    .payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("delivery aborted");
                items.push(item(
                    FrictionKind::DeliveryFailure,
                    session_id,
                    event,
                    format!("delivery aborted: {}", truncate_snippet(reason, 120)),
                    Some(truncate_snippet(reason, MAX_SNIPPET_CHARS)),
                ));
            }
            event_types::TOOL_CALL_FAILED | event_types::TOOL_CALL_COMPLETED => {
                classify_tool_call(session_id, event, items, command_counts);
            }
            event_types::SHELL_COMMAND => {
                classify_shell_command(session_id, event, items);
            }
            _ => {}
        }
    }
}

fn item(
    kind: FrictionKind,
    session_id: &str,
    event: &Event,
    summary: String,
    detail: Option<String>,
) -> FrictionItem {
    FrictionItem {
        kind,
        session_id: session_id.to_owned(),
        event_id: event.id.clone(),
        cursor: event.cursor.unwrap_or(0),
        timestamp_ms: event.timestamp_ms,
        summary,
        detail,
    }
}

fn is_acknowledgement(message: &str) -> bool {
    let lower = message
        .trim_end_matches(['.', '!', '?'])
        .trim()
        .to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ok" | "okay" | "thanks" | "thank you" | "lgtm" | "looks good" | "great" | "nice" | "done"
    )
}

fn classify_delivery_conflict(session_id: &str, event: &Event, items: &mut Vec<FrictionItem>) {
    let err = event
        .payload
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("delivery conflicted");
    let paths = event
        .payload
        .get("conflict_paths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let summary = if paths.is_empty() {
        format!("delivery conflicted: {}", truncate_snippet(err, 120))
    } else {
        format!("delivery conflicted on [{paths}]")
    };
    items.push(item(
        FrictionKind::DeliveryFailure,
        session_id,
        event,
        summary,
        Some(truncate_snippet(err, MAX_SNIPPET_CHARS)),
    ));
}

fn classify_tool_call(
    session_id: &str,
    event: &Event,
    items: &mut Vec<FrictionItem>,
    command_counts: &mut CommandCounts,
) {
    let result = event.payload.get("result");
    let ok = result
        .and_then(|r| r.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(event.event_type == event_types::TOOL_CALL_COMPLETED);
    let name = event
        .payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let metadata = result.and_then(|r| r.get("metadata"));
    let command = metadata
        .and_then(|m| m.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !command.is_empty() {
        let sig = normalize_command_signature(command);
        command_counts
            .entry(sig)
            .or_default()
            .push(CommandOccurrence {
                session_id: session_id.to_owned(),
                event_id: event.id.clone(),
                cursor: event.cursor.unwrap_or(0),
                timestamp_ms: event.timestamp_ms,
                command: command.to_owned(),
            });
    }
    if metadata
        .and_then(|m| m.get("timed_out"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        items.push(item(
            FrictionKind::MechanicalFailure,
            session_id,
            event,
            format!("command timed out: {}", truncate_snippet(command, 100)),
            extract_tool_text(result),
        ));
    } else if !ok {
        let err_msg = result
            .and_then(|r| r.get("error"))
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .or_else(|| event.payload.get("error").and_then(Value::as_str))
            .unwrap_or("tool call failed");
        items.push(item(
            FrictionKind::ToolRetry,
            session_id,
            event,
            format!(
                "{name} failed: {}",
                truncate_snippet(if command.is_empty() { err_msg } else { command }, 100)
            ),
            extract_tool_text(result)
                .or_else(|| Some(truncate_snippet(err_msg, MAX_SNIPPET_CHARS))),
        ));
    }
    let stdout_trunc = metadata
        .and_then(|m| m.get("stdout_truncated"))
        .and_then(Value::as_bool)
        == Some(true);
    let stderr_trunc = metadata
        .and_then(|m| m.get("stderr_truncated"))
        .and_then(Value::as_bool)
        == Some(true);
    if stdout_trunc || stderr_trunc {
        items.push(item(
            FrictionKind::OutputTruncation,
            session_id,
            event,
            format!(
                "command output truncated: {}",
                truncate_snippet(command, 100)
            ),
            extract_tool_text(result),
        ));
    }
}

fn classify_shell_command(session_id: &str, event: &Event, items: &mut Vec<FrictionItem>) {
    let outcome = event
        .payload
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("");
    let command = event
        .payload
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("");
    if outcome == "timed_out" {
        items.push(item(
            FrictionKind::MechanicalFailure,
            session_id,
            event,
            format!(
                "shell command timed out: {}",
                truncate_snippet(command, 100)
            ),
            event
                .payload
                .get("output")
                .and_then(|o| o.get("stdout"))
                .and_then(Value::as_str)
                .map(|s| truncate_snippet(s, MAX_SNIPPET_CHARS)),
        ));
    } else if outcome == "completed"
        && let Some(exit_code) = event.payload.get("exit_code").and_then(Value::as_i64)
        && exit_code != 0
    {
        let snippet = event
            .payload
            .get("output")
            .and_then(|o| o.get("stderr").or_else(|| o.get("stdout")))
            .and_then(Value::as_str)
            .map(|s| truncate_snippet(s, MAX_SNIPPET_CHARS));
        items.push(item(
            FrictionKind::ToolRetry,
            session_id,
            event,
            format!(
                "shell command exited {exit_code}: {}",
                truncate_snippet(command, 100)
            ),
            snippet,
        ));
    }
}

fn normalize_command_signature(command: &str) -> String {
    command
        .split_whitespace()
        .take(6)
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_tool_text(result: Option<&Value>) -> Option<String> {
    let text = result?
        .get("content")?
        .as_array()?
        .first()?
        .get("text")?
        .as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_snippet(trimmed, MAX_SNIPPET_CHARS))
    }
}

pub(super) fn truncate_snippet(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}
