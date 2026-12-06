//! Translates Anthropic Messages requests and streamed response events.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

#[cfg(test)]
use super::DecodedModelStream;
use super::sse::{decode_stream_event, format_stream_error};
use super::{DecodedModelTurn, ModelInput, NormalizedUsage, Observation, StreamFrameError};
use crate::error::AgentError;

/// Private replay key carrying signed Anthropic thinking blocks across turns.
pub(crate) const ANTHROPIC_THINKING_FIELD: &str = "_anthropic_thinking";

const THINKING_LOW_BUDGET: u64 = 2_048;
const THINKING_MEDIUM_BUDGET: u64 = 8_192;
const THINKING_HIGH_BUDGET: u64 = 16_384;
const THINKING_OUTPUT_HEADROOM: u64 = 1_024;
const ADAPTIVE_THINKING_MIN_MAX_TOKENS: u64 = 128_000;

enum ThinkingConfig {
    Omit,
    Disabled,
    EnabledBudget(u64),
    AdaptiveEffort(String),
}

/// Builds one streaming Anthropic Messages request.
///
/// Attaches ephemeral prompt-cache breakpoints on tools, system instructions,
/// and up to two conversation turn boundaries (staying within Anthropic's four
/// breakpoint limit), and replays preserved signed thinking blocks ahead of
/// assistant text and tool calls.
///
/// # Errors
///
/// Returns [`AgentError`] when the model input has no resolved model name or
/// carries an unsupported thinking budget value.
pub fn anthropic_request(input: &ModelInput) -> Result<Map<String, Value>, AgentError> {
    let Some(model) = &input.selected_model else {
        return Err(AgentError::model(
            "model request failed: an anthropic-messages profile must name its model",
        ));
    };
    let thinking = resolve_thinking_config(model, input.thinking.as_deref())?;
    let max_tokens = match &thinking {
        ThinkingConfig::EnabledBudget(budget) if input.max_tokens <= *budget => {
            budget.saturating_add(THINKING_OUTPUT_HEADROOM)
        }
        ThinkingConfig::AdaptiveEffort(_) => input.max_tokens.max(ADAPTIVE_THINKING_MIN_MAX_TOKENS),
        _ => input.max_tokens,
    };

    let mut messages = translate_messages(&input.messages);
    apply_message_cache_breakpoints(&mut messages);

    let mut body = Map::from_iter([
        ("model".to_owned(), Value::String(model.clone())),
        ("max_tokens".to_owned(), json!(max_tokens)),
        ("stream".to_owned(), Value::Bool(true)),
        (
            "messages".to_owned(),
            Value::Array(messages.into_iter().map(Value::Object).collect()),
        ),
    ]);
    let system = extract_system_prompt(&input.messages);
    if !system.is_empty() {
        body.insert(
            "system".to_owned(),
            json!([{"type": "text", "text": system, "cache_control": ephemeral_cache_control()}]),
        );
    }
    match thinking {
        ThinkingConfig::EnabledBudget(budget) => {
            if let Some(temperature) = input.temperature
                && (temperature - 1.0).abs() > f64::EPSILON
            {
                return Err(AgentError::model(
                    "model request failed: anthropic-messages requires temperature 1.0 (or omitted) when thinking is enabled",
                ));
            }
            body.insert(
                "thinking".to_owned(),
                json!({"type": "enabled", "budget_tokens": budget}),
            );
        }
        ThinkingConfig::AdaptiveEffort(effort) => {
            if let Some(temperature) = input.temperature
                && (temperature - 1.0).abs() > f64::EPSILON
            {
                return Err(AgentError::model(
                    "model request failed: anthropic-messages requires temperature 1.0 (or omitted) when thinking is enabled",
                ));
            }
            body.insert("thinking".to_owned(), json!({"type": "adaptive"}));
            body.insert("output_config".to_owned(), json!({"effort": effort}));
        }
        ThinkingConfig::Disabled => {
            body.insert("thinking".to_owned(), json!({"type": "disabled"}));
            if let Some(temperature) = input.temperature {
                body.insert("temperature".to_owned(), json!(temperature));
            }
        }
        ThinkingConfig::Omit => {
            if let Some(temperature) = input.temperature {
                body.insert("temperature".to_owned(), json!(temperature));
            }
        }
    }
    if !input.tools.is_empty() {
        let mut tools: Vec<Value> = input.tools.iter().map(translate_tool).collect();
        if let Some(Value::Object(last_tool)) = tools.last_mut() {
            last_tool.insert("cache_control".to_owned(), ephemeral_cache_control());
        }
        body.insert("tools".to_owned(), Value::Array(tools));
        body.insert(
            "tool_choice".to_owned(),
            translate_tool_choice(&input.tool_choice),
        );
    }
    Ok(body)
}

/// Reconstructs an Anthropic Messages result from decoded SSE data frames.
///
/// # Errors
///
/// Returns [`AgentError`] when a frame is invalid, the provider reports an
/// error, `message_stop` is missing, or `stop_reason` is not `end_turn`,
/// `tool_use`, or `max_tokens`.
#[cfg(test)]
pub fn decode_anthropic_stream(frames: &[String]) -> Result<DecodedModelStream, AgentError> {
    let mut decoder = AnthropicStreamDecoder::default();
    for frame in frames {
        decoder.push_frame(frame).map_err(|failure| failure.error)?;
    }
    decoder.finish().map(DecodedModelTurn::into_legacy_stream)
}

#[derive(Default)]
pub(super) struct AnthropicStreamDecoder {
    id: Option<String>,
    model: Option<String>,
    role: Option<String>,
    content: Vec<String>,
    reasoning: Vec<String>,
    thinking_blocks: BTreeMap<u64, ThinkingBlock>,
    tool_calls: BTreeMap<u64, ToolUseBlock>,
    stop_reason: Option<String>,
    base_input_tokens: Option<u64>,
    input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    observations: Vec<Observation>,
    stopped: bool,
}

enum ThinkingBlock {
    Thinking { thinking: String, signature: String },
    Redacted { data: String },
}

impl ThinkingBlock {
    fn into_replay_value(self) -> Option<Value> {
        match self {
            ThinkingBlock::Thinking {
                thinking,
                signature,
            } if !signature.is_empty() => Some(json!({
                "type": "thinking",
                "thinking": thinking,
                "signature": signature,
            })),
            ThinkingBlock::Redacted { data } if !data.is_empty() => Some(json!({
                "type": "redacted_thinking",
                "data": data,
            })),
            _ => None,
        }
    }
}

#[derive(Default)]
struct ToolUseBlock {
    id: String,
    name: String,
    initial_input: Option<Map<String, Value>>,
    input_json: String,
}

impl ToolUseBlock {
    fn into_value(self, index: u64) -> Value {
        let id = if self.id.is_empty() {
            format!("toolu-{index}")
        } else {
            self.id
        };
        let args = if !self.input_json.is_empty() {
            self.input_json
        } else {
            self.initial_input
                .and_then(|m| serde_json::to_string(&Value::Object(m)).ok())
                .unwrap_or_else(|| "{}".to_owned())
        };
        json!({"id": id, "type": "function", "function": {"name": self.name, "arguments": args}})
    }
}

impl AnthropicStreamDecoder {
    pub(super) fn push_frame(&mut self, frame: &str) -> Result<Vec<Observation>, StreamFrameError> {
        if self.stopped {
            return Ok(Vec::new());
        }
        let Some(event) = decode_stream_event(frame)? else {
            return Ok(Vec::new());
        };
        let count = self.observations.len();
        if self.add_event(&event)? {
            self.stopped = true;
        }
        Ok(self.observations[count..].to_vec())
    }

    pub(super) fn has_partial_output(&self) -> bool {
        !self.observations.is_empty()
            || !self.content.is_empty()
            || !self.reasoning.is_empty()
            || !self.tool_calls.is_empty()
            || !self.thinking_blocks.is_empty()
    }

    pub(super) fn finish(self) -> Result<DecodedModelTurn, AgentError> {
        if !self.stopped {
            return Err(AgentError::model(
                "model stream failed: stream ended before message_stop",
            ));
        }
        self.response()
    }

    fn add_event(&mut self, event: &Map<String, Value>) -> Result<bool, StreamFrameError> {
        match str_field(event, "type") {
            "error" => {
                let err_obj = event
                    .get("error")
                    .and_then(Value::as_object)
                    .unwrap_or(event);
                let err_val = event
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(event.clone()));
                return Err(StreamFrameError::provider(
                    AgentError::model(format!(
                        "model request failed: {}",
                        format_stream_error(&err_val)
                    )),
                    Some(err_obj),
                    event,
                ));
            }
            "message_start" => {
                if let Some(msg) = event.get("message").and_then(Value::as_object) {
                    set_nonempty(&mut self.id, msg, "id");
                    set_nonempty(&mut self.model, msg, "model");
                    set_nonempty(&mut self.role, msg, "role");
                    set_nonempty(&mut self.stop_reason, msg, "stop_reason");
                    if let Some(u) = msg.get("usage").and_then(Value::as_object) {
                        self.merge_usage(u);
                    }
                }
            }
            "content_block_start" => self.add_content_block_start(event)?,
            "content_block_delta" => self.add_content_block_delta(event)?,
            "message_delta" => {
                if let Some(d) = event.get("delta").and_then(Value::as_object) {
                    set_nonempty(&mut self.stop_reason, d, "stop_reason");
                }
                if let Some(u) = event.get("usage").and_then(Value::as_object) {
                    self.merge_usage(u);
                }
            }
            "message_stop" => return Ok(true),
            _ => {}
        }
        Ok(false)
    }

    fn add_content_block_start(&mut self, event: &Map<String, Value>) -> Result<(), AgentError> {
        let Some(block) = event.get("content_block").and_then(Value::as_object) else {
            return Err(AgentError::model(
                "model stream failed: content_block_start was invalid",
            ));
        };
        match str_field(block, "type") {
            "text" => self.push_delta(false, str_field(block, "text")),
            "thinking" => {
                let text = str_field(block, "thinking");
                let signature = str_field(block, "signature");
                self.push_delta(true, text);
                if let Some(index) = event.get("index").and_then(Value::as_u64) {
                    self.thinking_blocks.insert(
                        index,
                        ThinkingBlock::Thinking {
                            thinking: text.to_owned(),
                            signature: signature.to_owned(),
                        },
                    );
                }
            }
            "redacted_thinking" => {
                let data = str_field(block, "data");
                if let Some(index) = event.get("index").and_then(Value::as_u64) {
                    self.thinking_blocks.insert(
                        index,
                        ThinkingBlock::Redacted {
                            data: data.to_owned(),
                        },
                    );
                }
            }
            "tool_use" => {
                let Some(index) = event.get("index").and_then(Value::as_u64) else {
                    return Err(AgentError::model(
                        "model stream failed: tool_use block index was invalid",
                    ));
                };
                self.tool_calls.insert(
                    index,
                    ToolUseBlock {
                        id: str_field(block, "id").to_owned(),
                        name: str_field(block, "name").to_owned(),
                        initial_input: block
                            .get("input")
                            .and_then(Value::as_object)
                            .filter(|m| !m.is_empty())
                            .cloned(),
                        input_json: String::new(),
                    },
                );
            }
            _ => {}
        }
        Ok(())
    }

    fn add_content_block_delta(&mut self, event: &Map<String, Value>) -> Result<(), AgentError> {
        let Some(delta) = event.get("delta").and_then(Value::as_object) else {
            return Err(AgentError::model(
                "model stream failed: content_block_delta was invalid",
            ));
        };
        match str_field(delta, "type") {
            "text_delta" => self.push_delta(false, str_field(delta, "text")),
            "thinking_delta" => {
                let text = str_field(delta, "thinking");
                self.push_delta(true, text);
                if let Some(index) = event.get("index").and_then(Value::as_u64) {
                    self.append_thinking_text(index, text);
                }
            }
            "signature_delta" => {
                let signature = str_field(delta, "signature");
                if let Some(index) = event.get("index").and_then(Value::as_u64) {
                    self.append_thinking_signature(index, signature);
                }
            }
            "input_json_delta" => {
                let Some(index) = event.get("index").and_then(Value::as_u64) else {
                    return Err(AgentError::model(
                        "model stream failed: input_json_delta index was invalid",
                    ));
                };
                if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                    self.tool_calls
                        .entry(index)
                        .or_default()
                        .input_json
                        .push_str(partial);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn append_thinking_text(&mut self, index: u64, text: &str) {
        if text.is_empty() {
            return;
        }
        match self.thinking_blocks.entry(index) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if let ThinkingBlock::Thinking { thinking, .. } = entry.get_mut() {
                    thinking.push_str(text);
                }
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(ThinkingBlock::Thinking {
                    thinking: text.to_owned(),
                    signature: String::new(),
                });
            }
        }
    }

    fn append_thinking_signature(&mut self, index: u64, fragment: &str) {
        if fragment.is_empty() {
            return;
        }
        match self.thinking_blocks.entry(index) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if let ThinkingBlock::Thinking { signature, .. } = entry.get_mut() {
                    signature.push_str(fragment);
                }
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(ThinkingBlock::Thinking {
                    thinking: String::new(),
                    signature: fragment.to_owned(),
                });
            }
        }
    }

    fn merge_usage(&mut self, usage: &Map<String, Value>) {
        let get = |k| usage.get(k).and_then(Value::as_u64);
        let (base, create, read) = (
            get("input_tokens"),
            get("cache_creation_input_tokens"),
            get("cache_read_input_tokens"),
        );
        if let Some(base) = base {
            self.base_input_tokens = Some(base);
        }
        if let Some(create) = create {
            self.cache_creation_input_tokens = Some(create);
        }
        if let Some(read) = read {
            self.cache_read_input_tokens = Some(read);
        }
        if base.is_some() || create.is_some() || read.is_some() {
            self.input_tokens = Some(
                self.base_input_tokens
                    .unwrap_or(0)
                    .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
                    .saturating_add(self.cache_read_input_tokens.unwrap_or(0)),
            );
        }
        if let Some(out) = get("output_tokens") {
            self.output_tokens = Some(out);
        }
    }

    fn push_delta(&mut self, reasoning: bool, text: &str) {
        if text.is_empty() {
            return;
        }
        if reasoning {
            self.reasoning.push(text.to_owned());
            self.observations.push(Observation::ReasoningDelta {
                text: text.to_owned(),
            });
        } else {
            self.content.push(text.to_owned());
            self.observations.push(Observation::TextDelta {
                text: text.to_owned(),
            });
        }
    }

    fn response(self) -> Result<DecodedModelTurn, AgentError> {
        let Some(stop_reason) = self.stop_reason else {
            return Err(AgentError::model(
                "model stream failed: completion stop_reason is missing",
            ));
        };
        let finish_reason = match stop_reason.as_str() {
            "end_turn" => "stop",
            "tool_use" => "tool_calls",
            "max_tokens" => "length",
            other => {
                return Err(AgentError::model(format!(
                    "model stream failed: completion ended with {other}"
                )));
            }
        };
        let mut message = Map::from_iter([
            (
                "role".to_owned(),
                Value::String(self.role.unwrap_or_else(|| "assistant".to_owned())),
            ),
            ("content".to_owned(), Value::String(self.content.concat())),
        ]);
        if !self.reasoning.is_empty() {
            message.insert(
                "reasoning_content".to_owned(),
                Value::String(self.reasoning.concat()),
            );
        }
        let replay_thinking: Vec<Value> = self
            .thinking_blocks
            .into_values()
            .filter_map(ThinkingBlock::into_replay_value)
            .collect();
        if !replay_thinking.is_empty() {
            message.insert(
                ANTHROPIC_THINKING_FIELD.to_owned(),
                Value::Array(replay_thinking),
            );
        }
        if !self.tool_calls.is_empty() {
            let calls = self
                .tool_calls
                .into_iter()
                .map(|(i, b)| b.into_value(i))
                .collect();
            message.insert("tool_calls".to_owned(), Value::Array(calls));
        }
        let usage = if self.input_tokens.is_some() || self.output_tokens.is_some() {
            let input_tokens = self.input_tokens.unwrap_or(0);
            let output_tokens = self.output_tokens.unwrap_or(0);
            Some(NormalizedUsage {
                input_tokens,
                output_tokens,
                total_tokens: input_tokens.saturating_add(output_tokens),
                cached_input_tokens: self.cache_read_input_tokens.unwrap_or(0),
                cache_creation_input_tokens: self.cache_creation_input_tokens.unwrap_or(0),
                reasoning_tokens: 0,
            })
        } else {
            None
        };
        Ok(DecodedModelTurn {
            message,
            finish_reason: Some(finish_reason.to_owned()),
            usage,
            stop_reason: Some(stop_reason),
            model: self.model,
            id: self.id,
            extra_metadata: Map::new(),
            include_choice_index: true,
            observations: self.observations,
        })
    }
}

fn ephemeral_cache_control() -> Value {
    json!({"type": "ephemeral"})
}

fn apply_message_cache_breakpoints(messages: &mut [Map<String, Value>]) {
    if messages.is_empty() {
        return;
    }
    let last_index = messages.len() - 1;
    let previous_user_index = messages[..last_index]
        .iter()
        .rposition(|message| str_field(message, "role") == "user" && has_cacheable_block(message));
    if let Some(index) = previous_user_index {
        mark_message_cached(&mut messages[index]);
    }
    if !mark_message_cached(&mut messages[last_index]) {
        for index in (0..last_index).rev() {
            if Some(index) == previous_user_index {
                continue;
            }
            if mark_message_cached(&mut messages[index]) {
                break;
            }
        }
    }
}

fn has_cacheable_block(message: &Map<String, Value>) -> bool {
    match message.get("content") {
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(blocks)) => blocks.iter().rev().any(is_cacheable_block),
        _ => false,
    }
}

fn is_cacheable_block(block: &Value) -> bool {
    let Some(map) = block.as_object() else {
        return false;
    };
    match str_field(map, "type") {
        "thinking" | "redacted_thinking" => false,
        "text" => !str_field(map, "text").is_empty(),
        other => !other.is_empty(),
    }
}

fn mark_message_cached(message: &mut Map<String, Value>) -> bool {
    match message.get_mut("content") {
        Some(Value::String(text)) if !text.is_empty() => {
            let text = std::mem::take(text);
            message.insert(
                "content".to_owned(),
                json!([{"type": "text", "text": text, "cache_control": ephemeral_cache_control()}]),
            );
            true
        }
        Some(Value::Array(blocks)) => {
            for block in blocks.iter_mut().rev() {
                if is_cacheable_block(block)
                    && let Some(map) = block.as_object_mut()
                {
                    map.insert("cache_control".to_owned(), ephemeral_cache_control());
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn set_nonempty(slot: &mut Option<String>, map: &Map<String, Value>, key: &str) {
    if let Some(value) = map
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    {
        *slot = Some(value.to_owned());
    }
}

fn str_field<'a>(map: &'a Map<String, Value>, key: &str) -> &'a str {
    map.get(key).and_then(Value::as_str).unwrap_or("")
}

fn uses_adaptive_thinking(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let name = lower
        .find("claude-")
        .map_or(lower.as_str(), |i| &lower[i..]);
    if !name.starts_with("claude-") {
        return false;
    }
    const LEGACY_PREFIXES: &[&str] = &[
        "claude-3",
        "claude-2",
        "claude-instant",
        "claude-sonnet-4-0",
        "claude-opus-4-0",
        "claude-opus-4-1",
        "claude-haiku-4-5",
        "claude-sonnet-4-5",
        "claude-opus-4-5",
    ];
    !LEGACY_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn resolve_thinking_config(
    model: &str,
    thinking: Option<&str>,
) -> Result<ThinkingConfig, AgentError> {
    let Some(raw) = thinking.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(ThinkingConfig::Omit);
    };
    if uses_adaptive_thinking(model) {
        return match raw {
            "none" | "off" | "0" => Ok(ThinkingConfig::Disabled),
            "low" | "medium" | "high" | "xhigh" | "max" => {
                Ok(ThinkingConfig::AdaptiveEffort(raw.to_owned()))
            }
            other => Err(AgentError::model(format!(
                "model request failed: unsupported anthropic thinking value {other:?}"
            ))),
        };
    }
    match raw {
        "none" => Ok(ThinkingConfig::Omit),
        "low" => Ok(ThinkingConfig::EnabledBudget(THINKING_LOW_BUDGET)),
        "medium" => Ok(ThinkingConfig::EnabledBudget(THINKING_MEDIUM_BUDGET)),
        "high" => Ok(ThinkingConfig::EnabledBudget(THINKING_HIGH_BUDGET)),
        other => match other.parse::<u64>() {
            Ok(0) => Ok(ThinkingConfig::Omit),
            Ok(budget) => Ok(ThinkingConfig::EnabledBudget(budget)),
            Err(_) => Err(AgentError::model(format!(
                "model request failed: unsupported anthropic thinking value {other:?}"
            ))),
        },
    }
}

fn extract_system_prompt(messages: &[Map<String, Value>]) -> String {
    let parts: Vec<String> = messages
        .iter()
        .filter(|m| str_field(m, "role") == "system")
        .map(|m| message_text(m.get("content")))
        .filter(|t| !t.is_empty())
        .collect();
    parts.join("\n\n")
}

fn translate_messages(messages: &[Map<String, Value>]) -> Vec<Map<String, Value>> {
    let mut out: Vec<Map<String, Value>> = Vec::new();
    for msg in messages {
        match str_field(msg, "role") {
            "system" => {}
            "tool" => push_content(
                &mut out,
                "user",
                json!({"type": "tool_result", "tool_use_id": str_field(msg, "tool_call_id"), "content": message_text(msg.get("content"))}),
                true,
            ),
            "assistant" => {
                for block in assistant_content_blocks(msg) {
                    push_content(&mut out, "assistant", block, true);
                }
            }
            _ => push_content(
                &mut out,
                "user",
                Value::String(message_text(msg.get("content"))),
                false,
            ),
        }
    }
    out
}

fn push_content(out: &mut Vec<Map<String, Value>>, role: &str, item: Value, is_block: bool) {
    if let Some(last) = out.last_mut()
        && str_field(last, "role") == role
    {
        let block = if is_block {
            item
        } else {
            json!({"type": "text", "text": item})
        };
        match last.get_mut("content") {
            Some(Value::Array(blocks)) => blocks.push(block),
            Some(Value::String(existing)) => {
                let prev = std::mem::take(existing);
                let mut blocks = if prev.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({"type": "text", "text": prev})]
                };
                blocks.push(block);
                last.insert("content".to_owned(), Value::Array(blocks));
            }
            _ => {
                last.insert("content".to_owned(), Value::Array(vec![block]));
            }
        }
        return;
    }
    let content = if is_block {
        Value::Array(vec![item])
    } else {
        item
    };
    out.push(Map::from_iter([
        ("role".to_owned(), Value::String(role.to_owned())),
        ("content".to_owned(), content),
    ]));
}

fn assistant_content_blocks(message: &Map<String, Value>) -> Vec<Value> {
    let mut blocks = Vec::new();
    if let Some(thinking_blocks) = message
        .get(ANTHROPIC_THINKING_FIELD)
        .and_then(Value::as_array)
    {
        for block in thinking_blocks {
            if let Some(valid) = valid_thinking_block(block) {
                blocks.push(valid);
            }
        }
    }
    let text = message_text(message.get("content"));
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls.iter().filter_map(Value::as_object) {
            let func = call.get("function").and_then(Value::as_object);
            let input = parse_tool_arguments(func.and_then(|f| f.get("arguments")));
            blocks.push(json!({"type": "tool_use", "id": str_field(call, "id"), "name": func.map(|f| str_field(f, "name")).unwrap_or(""), "input": input}));
        }
    }
    blocks
}

fn valid_thinking_block(block: &Value) -> Option<Value> {
    let map = block.as_object()?;
    match str_field(map, "type") {
        "thinking" => {
            let thinking = map.get("thinking").and_then(Value::as_str)?;
            let signature = map
                .get("signature")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            Some(json!({
                "type": "thinking",
                "thinking": thinking,
                "signature": signature,
            }))
        }
        "redacted_thinking" => {
            let data = map
                .get("data")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())?;
            Some(json!({
                "type": "redacted_thinking",
                "data": data,
            }))
        }
        _ => None,
    }
}

fn parse_tool_arguments(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw.trim())
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        _ => json!({}),
    }
}

fn message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                b.as_object()
                    .map(|m| str_field(m, "text"))
                    .filter(|t| !t.is_empty())
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn translate_tool(tool: &Value) -> Value {
    let obj = tool.as_object();
    let src = obj
        .and_then(|m| m.get("function"))
        .and_then(Value::as_object)
        .or(obj);
    let schema = src
        .and_then(|m| m.get("parameters").or_else(|| m.get("input_schema")))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    json!({"name": src.map(|m| str_field(m, "name")).unwrap_or(""), "description": src.map(|m| str_field(m, "description")).unwrap_or(""), "input_schema": schema})
}

fn translate_tool_choice(choice: &Value) -> Value {
    let tool = |name: &str| json!({"type": "tool", "name": name});
    let auto = || json!({"type": "auto"});
    match choice {
        Value::String(m) if m == "none" => json!({"type": "none"}),
        Value::String(m) if m == "required" => json!({"type": "any"}),
        Value::Object(map) => match str_field(map, "type") {
            "function" => map
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .map_or_else(auto, tool),
            k @ ("auto" | "any" | "none") => json!({"type": k}),
            "tool" => map
                .get("name")
                .and_then(Value::as_str)
                .map_or_else(auto, tool),
            _ => auto(),
        },
        _ => auto(),
    }
}
