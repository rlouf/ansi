//! Translates Anthropic Messages requests and streamed response events.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::sse::{decode_stream_event, format_stream_error};
use super::{DecodedModelStream, ModelInput, Observation};
use crate::error::AgentError;

const THINKING_LOW_BUDGET: u64 = 2_048;
const THINKING_MEDIUM_BUDGET: u64 = 8_192;
const THINKING_HIGH_BUDGET: u64 = 16_384;
const THINKING_OUTPUT_HEADROOM: u64 = 1_024;

/// Builds one streaming Anthropic Messages request.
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
    let thinking_budget = resolve_thinking_budget(input.thinking.as_deref())?;
    let max_tokens = match thinking_budget {
        Some(budget) if input.max_tokens <= budget => {
            budget.saturating_add(THINKING_OUTPUT_HEADROOM)
        }
        _ => input.max_tokens,
    };

    let mut body = Map::from_iter([
        ("model".to_owned(), Value::String(model.clone())),
        ("max_tokens".to_owned(), json!(max_tokens)),
        ("stream".to_owned(), Value::Bool(true)),
        (
            "messages".to_owned(),
            Value::Array(translate_messages(&input.messages)),
        ),
    ]);
    let system = extract_system_prompt(&input.messages);
    if !system.is_empty() {
        body.insert("system".to_owned(), Value::String(system));
    }
    if let Some(budget) = thinking_budget {
        body.insert(
            "thinking".to_owned(),
            json!({"type": "enabled", "budget_tokens": budget}),
        );
    }
    if !input.tools.is_empty() {
        let tools = input.tools.iter().map(translate_tool).collect();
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
/// error, `message_stop` is missing, or `stop_reason` is not `end_turn` or
/// `tool_use`.
#[cfg(test)]
pub fn decode_anthropic_stream(frames: &[String]) -> Result<DecodedModelStream, AgentError> {
    let mut decoder = AnthropicStreamDecoder::default();
    for frame in frames {
        decoder.push_frame(frame)?;
    }
    decoder.finish()
}

#[derive(Default)]
pub(super) struct AnthropicStreamDecoder {
    id: Option<String>,
    model: Option<String>,
    role: Option<String>,
    content: Vec<String>,
    reasoning: Vec<String>,
    tool_calls: BTreeMap<u64, ToolUseBlock>,
    stop_reason: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    observations: Vec<Observation>,
    stopped: bool,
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
    pub(super) fn push_frame(&mut self, frame: &str) -> Result<Vec<Observation>, AgentError> {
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

    pub(super) fn finish(self) -> Result<DecodedModelStream, AgentError> {
        if !self.stopped {
            return Err(AgentError::model(
                "model stream failed: stream ended before message_stop",
            ));
        }
        self.response()
    }

    fn add_event(&mut self, event: &Map<String, Value>) -> Result<bool, AgentError> {
        match str_field(event, "type") {
            "error" => {
                let err = event
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(event.clone()));
                return Err(AgentError::model(format!(
                    "model request failed: {}",
                    format_stream_error(&err)
                )));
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
            "thinking" => self.push_delta(true, str_field(block, "thinking")),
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
            "thinking_delta" => self.push_delta(true, str_field(delta, "thinking")),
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

    fn merge_usage(&mut self, usage: &Map<String, Value>) {
        let get = |k| usage.get(k).and_then(Value::as_u64);
        let (base, create, read) = (
            get("input_tokens"),
            get("cache_creation_input_tokens"),
            get("cache_read_input_tokens"),
        );
        if base.is_some() || create.is_some() || read.is_some() {
            self.input_tokens = Some(
                base.unwrap_or(0)
                    .saturating_add(create.unwrap_or(0))
                    .saturating_add(read.unwrap_or(0)),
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

    fn response(self) -> Result<DecodedModelStream, AgentError> {
        let Some(stop_reason) = self.stop_reason else {
            return Err(AgentError::model(
                "model stream failed: completion stop_reason is missing",
            ));
        };
        let finish_reason = match stop_reason.as_str() {
            "end_turn" => "stop",
            "tool_use" => "tool_calls",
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
        if !self.tool_calls.is_empty() {
            let calls = self
                .tool_calls
                .into_iter()
                .map(|(i, b)| b.into_value(i))
                .collect();
            message.insert("tool_calls".to_owned(), Value::Array(calls));
        }
        let mut response = Map::from_iter([
            ("stop_reason".to_owned(), Value::String(stop_reason)),
            (
                "choices".to_owned(),
                json!([{"index": 0, "message": message, "finish_reason": finish_reason}]),
            ),
        ]);
        if let Some(id) = self.id {
            response.insert("id".to_owned(), Value::String(id));
        }
        if let Some(model) = self.model {
            response.insert("model".to_owned(), Value::String(model));
        }
        if self.input_tokens.is_some() || self.output_tokens.is_some() {
            let prompt = self.input_tokens.unwrap_or(0);
            let completion = self.output_tokens.unwrap_or(0);
            response.insert(
                "usage".to_owned(),
                json!({"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt.saturating_add(completion)}),
            );
        }
        Ok(DecodedModelStream {
            response,
            observations: self.observations,
        })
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

fn resolve_thinking_budget(thinking: Option<&str>) -> Result<Option<u64>, AgentError> {
    let Some(raw) = thinking.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    match raw {
        "none" => Ok(None),
        "low" => Ok(Some(THINKING_LOW_BUDGET)),
        "medium" => Ok(Some(THINKING_MEDIUM_BUDGET)),
        "high" => Ok(Some(THINKING_HIGH_BUDGET)),
        other => match other.parse::<u64>() {
            Ok(0) => Ok(None),
            Ok(budget) => Ok(Some(budget)),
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

fn translate_messages(messages: &[Map<String, Value>]) -> Vec<Value> {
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
    out.into_iter().map(Value::Object).collect()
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
    match choice {
        Value::String(m) if m == "none" => json!({"type": "none"}),
        Value::String(m) if m == "required" => json!({"type": "any"}),
        Value::Object(map) => match str_field(map, "type") {
            "function" => map
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .map_or_else(|| json!({"type": "auto"}), tool),
            k @ ("auto" | "any" | "none") => json!({"type": k}),
            "tool" => map
                .get("name")
                .and_then(Value::as_str)
                .map_or_else(|| json!({"type": "auto"}), tool),
            _ => json!({"type": "auto"}),
        },
        _ => json!({"type": "auto"}),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Map, Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::{anthropic_request, decode_anthropic_stream};
    use crate::model::{
        AbortReason, AbortSignal, AgentObserver, HttpModelGateway, HttpModelGatewayConfig,
        ModelGateway, ModelHttpEndpoint, ModelInput, ModelRequest, ModelTransportTimeouts,
        Observation,
    };

    fn val(raw: &str) -> Value {
        serde_json::from_str(raw).expect("json")
    }
    fn msg(raw: &str) -> Map<String, Value> {
        val(raw).as_object().expect("object").clone()
    }
    fn frames(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }
    fn base_input() -> ModelInput {
        ModelInput {
            messages: vec![
                msg(r#"{"role":"system","content":"You are terse."}"#),
                msg(r#"{"role":"user","content":"Hello"}"#),
            ],
            tools: Vec::new(),
            tool_choice: json!("auto"),
            max_tokens: 4096,
            selected_model: Some("claude-sonnet-4-5".to_owned()),
            session_id: Some("session-1".to_owned()),
            thinking: None,
        }
    }

    #[test]
    fn translates_messages_tools_tool_choice_and_merges_tool_results() {
        let mut input = base_input();
        input.messages.extend([
            msg(r#"{"role":"assistant","content":"Checking files.","tool_calls":[{"id":"toolu_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}},{"id":"toolu_2","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]}"#),
            msg(r#"{"role":"tool","tool_call_id":"toolu_1","content":"/workspace"}"#),
            msg(r#"{"role":"tool","tool_call_id":"toolu_2","content":"Cargo.toml"}"#),
        ]);
        input.tools = vec![val(
            r#"{"type":"function","function":{"name":"bash","description":"Run a shell command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}"#,
        )];
        input.tool_choice = json!("required");
        let body = anthropic_request(&input).expect("request");
        assert_eq!(body["model"], "claude-sonnet-4-5");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"], "You are terse.");
        assert!(body.get("thinking").is_none());
        assert_eq!(body["tool_choice"], json!({"type": "any"}));
        assert_eq!(
            body["tools"],
            val(
                r#"[{"name":"bash","description":"Run a shell command","input_schema":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}]"#
            )
        );
        assert_eq!(
            body["messages"],
            val(
                r#"[{"role":"user","content":"Hello"},{"role":"assistant","content":[{"type":"text","text":"Checking files."},{"type":"tool_use","id":"toolu_1","name":"bash","input":{"command":"pwd"}},{"type":"tool_use","id":"toolu_2","name":"bash","input":{"command":"ls"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"/workspace"},{"type":"tool_result","tool_use_id":"toolu_2","content":"Cargo.toml"}]}]"#
            )
        );
    }

    #[test]
    fn translates_tool_choice_variants_and_thinking_budgets() {
        let mut input = base_input();
        input.tools = vec![val(
            r#"{"type":"function","function":{"name":"bash","description":"Shell","parameters":{"type":"object"}}}"#,
        )];
        input.tool_choice = val(r#"{"type":"function","function":{"name":"bash"}}"#);
        input.thinking = Some("none".to_owned());
        let body = anthropic_request(&input).expect("none");
        assert_eq!(body["tool_choice"], json!({"type": "tool", "name": "bash"}));
        assert!(body.get("thinking").is_none());

        input.tool_choice = json!("none");
        input.thinking = Some("4096".to_owned());
        let body = anthropic_request(&input).expect("numeric");
        assert_eq!(body["tool_choice"], json!({"type": "none"}));
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 4096})
        );
        assert!(body["max_tokens"].as_u64().unwrap() > 4096);

        for (level, budget) in [("low", 2048), ("medium", 8192), ("high", 16384)] {
            input.thinking = Some(level.to_owned());
            input.max_tokens = 8192;
            let body = anthropic_request(&input).expect(level);
            assert_eq!(body["thinking"]["budget_tokens"], budget);
            assert!(body["max_tokens"].as_u64().unwrap() > budget);
        }
    }

    #[test]
    fn decodes_streaming_thinking_text_and_tool_calls() {
        let decoded = decode_anthropic_stream(&frames(&[
            r#"{"type":"message_start","message":{"id":"msg_123","role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":40,"output_tokens":1}}}"#,
            r#"{"type":"ping"}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Inspecting "}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"files."}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Running "}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"pwd."}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_abc","name":"bash","input":{}}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"pwd\"}"}}"#,
            r#"{"type":"content_block_stop","index":2}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":18}}"#,
            r#"{"type":"message_stop"}"#,
        ]))
        .expect("decoded stream");
        let choice = &decoded.response["choices"][0];
        assert_eq!(choice["finish_reason"], "tool_calls");
        assert_eq!(
            choice["message"],
            val(
                r#"{"role":"assistant","content":"Running pwd.","reasoning_content":"Inspecting files.","tool_calls":[{"id":"toolu_abc","type":"function","function":{"name":"bash","arguments":"{\"command\":\"pwd\"}"}}]}"#
            )
        );
        assert_eq!(decoded.response["id"], "msg_123");
        assert_eq!(decoded.response["model"], "claude-sonnet-4-5");
        assert_eq!(decoded.response["stop_reason"], "tool_use");
        assert_eq!(
            decoded.response["usage"],
            json!({"prompt_tokens": 40, "completion_tokens": 18, "total_tokens": 58})
        );
        let think = |s: &str| Observation::ReasoningDelta { text: s.into() };
        let text = |s: &str| Observation::TextDelta { text: s.into() };
        assert_eq!(
            decoded.observations,
            vec![
                think("Inspecting "),
                think("files."),
                text("Running "),
                text("pwd.")
            ]
        );
    }

    #[test]
    fn fails_on_max_tokens_refusal_missing_stop_and_error_frame() {
        let start = r#"{"type":"message_start","message":{"id":"m1","role":"assistant"}}"#;
        let stop = r#"{"type":"message_stop"}"#;
        let check = |items: &[&str], expected: &str| {
            let err = decode_anthropic_stream(&frames(items)).unwrap_err();
            assert_eq!(err.to_string(), expected);
        };
        for bad in ["max_tokens", "refusal"] {
            let delta = format!(r#"{{"type":"message_delta","delta":{{"stop_reason":"{bad}"}}}}"#);
            check(
                &[start, &delta, stop],
                &format!("model stream failed: completion ended with {bad}"),
            );
        }
        check(
            &[
                start,
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            ],
            "model stream failed: stream ended before message_stop",
        );
        check(
            &[r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#],
            "model request failed: Overloaded",
        );
    }

    #[tokio::test]
    async fn http_gateway_streams_anthropic_messages_and_populates_telemetry() {
        struct Obs(Vec<Observation>);
        impl AgentObserver for Obs {
            fn observe(&mut self, o: Observation) {
                self.0.push(o);
            }
        }
        struct NoAbort;
        impl AbortSignal for NoAbort {
            fn reason(&self) -> Option<AbortReason> {
                None
            }
        }
        let sse = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_live\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ready\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 4096];
            let n = sock.read(&mut buf).await.expect("read");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
            String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase()
        });
        let ep = ModelHttpEndpoint::new(format!("http://{addr}/v1/messages"))
            .with_header("x-api-key", "sk-ant-test")
            .with_header("anthropic-version", "2023-06-01");
        let t = Duration::from_secs(2);
        let mut gw = HttpModelGateway::new(
            HttpModelGatewayConfig::new(None, None)
                .with_anthropic(ep)
                .with_timeouts(ModelTransportTimeouts::new(t, t, t)),
        )
        .expect("gateway");
        let mut obs = Obs(Vec::new());
        let req = ModelRequest {
            api: Some("anthropic-messages".into()),
            model: Some("claude-sonnet-4-5".into()),
            url: None,
            thinking: None,
            session_id: None,
        };
        let out = gw
            .generate(&base_input(), &req, &mut obs, &NoAbort)
            .await
            .expect("output");
        assert_eq!(out.message["content"], "ready");
        assert!(out.streamed_content);
        assert_eq!(
            out.telemetry,
            msg(
                r#"{"id":"msg_live","model":"claude-sonnet-4-5","stop_reason":"end_turn","usage":{"prompt_tokens":12,"completion_tokens":4,"total_tokens":16}}"#
            )
        );
        assert_eq!(
            obs.0,
            vec![Observation::TextDelta {
                text: "ready".into()
            }]
        );
        let raw = server.await.expect("server");
        assert!(
            raw.contains("x-api-key: sk-ant-test")
                && raw.contains("anthropic-version: 2023-06-01")
                && !raw.contains("authorization:")
        );
    }
}
