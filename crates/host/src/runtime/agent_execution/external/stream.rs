//! Parses JSONL streams from headless Claude Code (`--output-format stream-json`)
//! and Codex (`codex exec --json`) into session bindings, final answers, usage
//! telemetry, and ANSI-compatible projected tool/text steps.

use std::collections::BTreeMap;

use ansi_agent::CapabilityId;
use serde_json::{Map, Value, json};

#[derive(Debug, Default)]
pub(super) struct ParsedStream {
    pub(super) external_session_id: Option<String>,
    pub(super) final_answer: String,
    pub(super) usage: Option<Map<String, Value>>,
    pub(super) error: Option<String>,
    pub(super) steps: Vec<ProjectedStep>,
}

#[derive(Debug, PartialEq)]
pub(super) enum ProjectedStep {
    TextDelta(String),
    ReasoningDelta(String),
    ToolStarted {
        name: String,
        capability_id: Option<CapabilityId>,
        input: Map<String, Value>,
    },
    ToolFinished {
        name: String,
        capability_id: Option<CapabilityId>,
        ok: bool,
        result: Map<String, Value>,
    },
}

fn claude_capability_id(tool_name: &str) -> Option<CapabilityId> {
    let canonical = match tool_name {
        "Bash" | "bash" => "ansi.bash",
        "Read" | "read" => "ansi.read",
        "Write" | "write" => "ansi.write",
        "Edit" | "MultiEdit" | "edit" => "ansi.edit",
        "Glob" | "LS" | "ls" => "ansi.ls",
        "Grep" | "grep" => "ansi.grep",
        _ => return None,
    };
    canonical.parse().ok()
}

fn normalize_tool_input(
    capability_id: Option<&CapabilityId>,
    raw: &Map<String, Value>,
) -> Map<String, Value> {
    let mut input = raw.clone();
    if let Some(cap) = capability_id {
        match cap.as_str() {
            "ansi.read" | "ansi.write" | "ansi.edit" => {
                if !input.contains_key("path")
                    && let Some(file_path) = input.get("file_path").cloned()
                {
                    input.insert("path".to_owned(), file_path);
                }
            }
            "ansi.ls" => {
                if !input.contains_key("path")
                    && let Some(pattern) = input.get("pattern").cloned()
                {
                    input.insert("path".to_owned(), pattern);
                }
            }
            _ => {}
        }
    }
    input
}

fn build_tool_result_map(
    capability_id: Option<&CapabilityId>,
    input: &Map<String, Value>,
    ok: bool,
    output_text: &str,
    exit_code: Option<i64>,
) -> Map<String, Value> {
    let mut result = Map::new();
    result.insert("ok".to_owned(), Value::Bool(ok));
    result.insert(
        "content".to_owned(),
        Value::Array(vec![json!({"type": "text", "text": output_text})]),
    );
    let mut metadata = Map::new();
    if let Some(cap) = capability_id {
        match cap.as_str() {
            "ansi.bash" => {
                let command = input
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                metadata.insert("command".to_owned(), Value::String(command.to_owned()));
                metadata.insert(
                    "status".to_owned(),
                    Value::from(exit_code.unwrap_or(if ok { 0 } else { 1 })),
                );
                metadata.insert("timed_out".to_owned(), Value::Bool(false));
                metadata.insert("duration_ms".to_owned(), Value::from(0));
            }
            "ansi.write" | "ansi.edit" => {
                if let Some(path) = input.get("path").and_then(Value::as_str) {
                    metadata.insert("path".to_owned(), Value::String(path.to_owned()));
                }
            }
            _ => {}
        }
    }
    result.insert("metadata".to_owned(), Value::Object(metadata));
    if !ok {
        result.insert("error".to_owned(), json!({"message": output_text}));
    }
    result
}

/// Parses Claude Code `claude -p --output-format stream-json --verbose` JSONL stdout.
pub(super) fn parse_claude_stream(stdout: &str) -> ParsedStream {
    struct PendingTool {
        name: String,
        capability_id: Option<CapabilityId>,
        input: Map<String, Value>,
    }

    let mut parsed = ParsedStream::default();
    let mut pending_tools: BTreeMap<String, PendingTool> = BTreeMap::new();
    let mut last_assistant_text = String::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(session_id) = value.get("session_id").and_then(Value::as_str)
            && !session_id.trim().is_empty()
        {
            parsed.external_session_id = Some(session_id.to_owned());
        }
        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(blocks) = value
                    .get("message")
                    .and_then(|msg| msg.get("content"))
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            if let Some(text) = block.get("thinking").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                parsed
                                    .steps
                                    .push(ProjectedStep::ReasoningDelta(text.to_owned()));
                            }
                        }
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str)
                                && !text.is_empty()
                            {
                                last_assistant_text.push_str(text);
                                parsed.steps.push(ProjectedStep::TextDelta(text.to_owned()));
                            }
                        }
                        Some("tool_use") => {
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_owned();
                            let capability_id = claude_capability_id(&name);
                            let raw_input = block
                                .get("input")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default();
                            let input = normalize_tool_input(capability_id.as_ref(), &raw_input);
                            if let Some(id) = block.get("id").and_then(Value::as_str) {
                                pending_tools.insert(
                                    id.to_owned(),
                                    PendingTool {
                                        name: name.clone(),
                                        capability_id: capability_id.clone(),
                                        input: input.clone(),
                                    },
                                );
                            }
                            parsed.steps.push(ProjectedStep::ToolStarted {
                                name,
                                capability_id,
                                input,
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let Some(blocks) = value
                    .get("message")
                    .and_then(|msg| msg.get("content"))
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let tool_use_id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let pending = pending_tools.remove(tool_use_id);
                    let (name, capability_id, input) = match pending {
                        Some(p) => (p.name, p.capability_id, p.input),
                        None => ("tool".to_owned(), None, Map::new()),
                    };
                    let ok = block.get("is_error").and_then(Value::as_bool) != Some(true);
                    let output_text = extract_tool_result_text(block.get("content"));
                    let result = build_tool_result_map(
                        capability_id.as_ref(),
                        &input,
                        ok,
                        &output_text,
                        None,
                    );
                    parsed.steps.push(ProjectedStep::ToolFinished {
                        name,
                        capability_id,
                        ok,
                        result,
                    });
                }
            }
            Some("result") => {
                if let Some(result_text) = value.get("result").and_then(Value::as_str) {
                    if value.get("is_error").and_then(Value::as_bool) == Some(true) {
                        parsed.error = Some(result_text.to_owned());
                    } else {
                        parsed.final_answer = result_text.to_owned();
                    }
                } else if value.get("is_error").and_then(Value::as_bool) == Some(true) {
                    parsed.error = Some("claude reported an error".to_owned());
                }
                if let Some(usage) = value.get("usage").and_then(Value::as_object) {
                    let mut normalized = usage.clone();
                    // Claude CLI emits Anthropic-style uncached `input_tokens`;
                    // sum cache read + creation tokens so downstream NormalizedUsage
                    // reports total prompt input consistently across runners.
                    if !normalized.contains_key("prompt_tokens") {
                        let base = normalized
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let cache_create = normalized
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let cache_read = normalized
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        if cache_create > 0 || cache_read > 0 {
                            let total_input =
                                base.saturating_add(cache_create).saturating_add(cache_read);
                            normalized.insert("input_tokens".to_owned(), Value::from(total_input));
                            if let Some(out) =
                                normalized.get("output_tokens").and_then(Value::as_u64)
                            {
                                normalized.insert(
                                    "total_tokens".to_owned(),
                                    Value::from(total_input.saturating_add(out)),
                                );
                            }
                        }
                    }
                    parsed.usage = Some(normalized);
                }
            }
            _ => {}
        }
    }

    if parsed.final_answer.is_empty() {
        parsed.final_answer = last_assistant_text;
    }
    parsed
}

fn extract_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Parses Codex `codex exec --json` JSONL stdout.
pub(super) fn parse_codex_stream(stdout: &str) -> ParsedStream {
    let mut parsed = ParsedStream::default();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(thread_id) = value.get("thread_id").and_then(Value::as_str)
                    && !thread_id.trim().is_empty()
                {
                    parsed.external_session_id = Some(thread_id.to_owned());
                }
            }
            Some("item.started") => {
                let Some(item) = value.get("item") else {
                    continue;
                };
                if item.get("type").and_then(Value::as_str) == Some("command_execution") {
                    let command = item
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let mut input = Map::new();
                    input.insert("command".to_owned(), Value::String(command.to_owned()));
                    parsed.steps.push(ProjectedStep::ToolStarted {
                        name: "bash".to_owned(),
                        capability_id: "ansi.bash".parse().ok(),
                        input,
                    });
                }
            }
            Some("item.completed") => {
                let Some(item) = value.get("item") else {
                    continue;
                };
                match item.get("type").and_then(Value::as_str) {
                    Some("agent_message" | "message") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            parsed.steps.push(ProjectedStep::TextDelta(text.to_owned()));
                            parsed.final_answer = text.to_owned();
                        }
                    }
                    Some("reasoning") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            parsed
                                .steps
                                .push(ProjectedStep::ReasoningDelta(text.to_owned()));
                        }
                    }
                    Some("command_execution") => {
                        let command = item
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let exit_code = item.get("exit_code").and_then(Value::as_i64);
                        let ok = exit_code.unwrap_or(0) == 0
                            && item.get("status").and_then(Value::as_str) != Some("failed");
                        let output_text = item
                            .get("aggregated_output")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let mut input = Map::new();
                        input.insert("command".to_owned(), Value::String(command.to_owned()));
                        let capability_id: Option<CapabilityId> = "ansi.bash".parse().ok();
                        let result = build_tool_result_map(
                            capability_id.as_ref(),
                            &input,
                            ok,
                            output_text,
                            exit_code,
                        );
                        parsed.steps.push(ProjectedStep::ToolFinished {
                            name: "bash".to_owned(),
                            capability_id,
                            ok,
                            result,
                        });
                    }
                    Some("file_change") => {
                        if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                            for change in changes {
                                let path = change
                                    .get("path")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                let kind = change
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or("update");
                                let cap_str = if kind == "add" {
                                    "ansi.write"
                                } else {
                                    "ansi.edit"
                                };
                                let capability_id: Option<CapabilityId> = cap_str.parse().ok();
                                let mut input = Map::new();
                                input.insert("path".to_owned(), Value::String(path.to_owned()));
                                parsed.steps.push(ProjectedStep::ToolStarted {
                                    name: kind.to_owned(),
                                    capability_id: capability_id.clone(),
                                    input: input.clone(),
                                });
                                let result = build_tool_result_map(
                                    capability_id.as_ref(),
                                    &input,
                                    true,
                                    path,
                                    Some(0),
                                );
                                parsed.steps.push(ProjectedStep::ToolFinished {
                                    name: kind.to_owned(),
                                    capability_id,
                                    ok: true,
                                    result,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some("turn.completed") => {
                if let Some(usage) = value.get("usage").and_then(Value::as_object) {
                    parsed.usage = Some(usage.clone());
                }
            }
            Some("turn.failed") => {
                let message = value
                    .get("error")
                    .and_then(|err| err.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("codex turn failed");
                parsed.error = Some(message.to_owned());
            }
            Some("error") => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error");
                parsed.error = Some(message.to_owned());
            }
            _ => {}
        }
    }

    parsed
}
