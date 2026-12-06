//! Translates chat-completions requests and streamed response events.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

#[cfg(test)]
use super::DecodedModelStream;
use super::sse::{decode_stream_event, format_stream_error};
use super::{DecodedModelTurn, ModelInput, NormalizedUsage, Observation, StreamFrameError};
use crate::error::AgentError;

const METADATA_FIELDS: [&str; 5] = ["id", "object", "created", "model", "system_fingerprint"];
const RESPONSE_FORMAT_NAME: &str = "agent_output";

/// Formats an authored JSON Schema as an OpenAI-compatible `response_format`
/// payload for chat-completions endpoints (including local vLLM, llama.cpp,
/// SGLang, Ollama, and MLX servers).
pub(crate) fn chat_response_format(schema: &Map<String, Value>) -> Value {
    json!({
        "type": "json_schema",
        "json_schema": {
            "name": RESPONSE_FORMAT_NAME,
            "schema": Value::Object(schema.clone()),
        },
    })
}

/// Builds one OpenAI-compatible chat-completions request.
///
/// # Errors
///
/// Returns [`AgentError`] when the model input has no resolved model name.
pub fn chat_completions_request(input: &ModelInput) -> Result<Map<String, Value>, AgentError> {
    let Some(model) = &input.selected_model else {
        return Err(AgentError::model(
            "model request failed: a chat-completions profile must name its model",
        ));
    };
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(model.clone()));
    let mut messages = Vec::new();
    for message in &input.messages {
        let filtered: Map<String, Value> = message
            .iter()
            .filter(|(key, _)| !key.starts_with('_'))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        messages.push(Value::Object(filtered));
    }
    body.insert("messages".to_owned(), Value::Array(messages));
    body.insert(
        "temperature".to_owned(),
        json!(input.temperature.unwrap_or(0.2)),
    );
    body.insert("max_tokens".to_owned(), json!(input.max_tokens));
    body.insert("stream_options".to_owned(), json!({"include_usage": true}));
    if input.thinking.as_deref() == Some("none") {
        body.insert(
            "chat_template_kwargs".to_owned(),
            json!({"enable_thinking": false}),
        );
    } else if let Some(thinking) = &input.thinking {
        body.insert(
            "reasoning_effort".to_owned(),
            Value::String(thinking.clone()),
        );
    }
    let constrain_output =
        input.output_schema.is_some() && (input.tools.is_empty() || input.force_output_schema);
    if !constrain_output && !input.tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(input.tools.clone()));
        body.insert("tool_choice".to_owned(), input.tool_choice.clone());
    }
    if constrain_output && let Some(schema) = &input.output_schema {
        body.insert("response_format".to_owned(), chat_response_format(schema));
    }
    Ok(body)
}

/// Reconstructs a chat-completions response from decoded SSE data frames.
///
/// # Examples
///
/// ```
/// let frames = vec![
///     r#"{"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}"#.to_owned(),
///     "[DONE]".to_owned(),
/// ];
/// let decoded = ansi_agent::decode_chat_completions_stream(&frames).unwrap();
/// assert_eq!(decoded.response["choices"][0]["message"]["content"], "done");
/// ```
///
/// # Errors
///
/// Returns [`AgentError`] when a frame is invalid, the provider reports an
/// error, the completion contains invalid protocol values, or `[DONE]` is
/// missing.
#[cfg(test)]
pub fn decode_chat_completions_stream(frames: &[String]) -> Result<DecodedModelStream, AgentError> {
    let mut decoder = ChatStreamDecoder::default();
    for frame in frames {
        decoder.push_frame(frame).map_err(|failure| failure.error)?;
    }
    decoder.finish().map(DecodedModelTurn::into_legacy_stream)
}

/// Formats one HTTP status failure with a bounded provider detail.
pub fn http_error_detail(status: u16, url: &str, body: &Value) -> String {
    let category = if (400..500).contains(&status) {
        "Client error"
    } else if (500..600).contains(&status) {
        "Server error"
    } else if (300..400).contains(&status) {
        "Redirect response"
    } else {
        "Invalid status code"
    };
    let reason = status_reason(status);
    let detail = body
        .get("error")
        .map(format_stream_error)
        .unwrap_or_else(|| format_stream_error(body));
    format!(
        "{category} '{status} {reason}' for url '{url}'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{status}: {detail}"
    )
}

#[derive(Default)]
struct ChatAccumulator {
    metadata: Map<String, Value>,
    role: Option<String>,
    content: Vec<String>,
    reasoning: Vec<String>,
    tool_calls: BTreeMap<u64, ToolCall>,
    finish_reason: Option<String>,
    usage: Option<NormalizedUsage>,
    seen_choice: bool,
    observations: Vec<Observation>,
}

#[derive(Default)]
pub(super) struct ChatStreamDecoder {
    accumulator: ChatAccumulator,
    done: bool,
}

impl ChatStreamDecoder {
    pub(super) fn push_frame(&mut self, frame: &str) -> Result<Vec<Observation>, StreamFrameError> {
        if self.done {
            return Ok(Vec::new());
        }
        let Some(chunk) = decode_stream_event(frame)? else {
            self.done = true;
            return Ok(Vec::new());
        };
        if let Some(error) = chunk.get("error") {
            return Err(StreamFrameError::provider(
                AgentError::model(format!(
                    "model request failed: {}",
                    format_stream_error(error)
                )),
                error.as_object(),
                &chunk,
            ));
        }
        let observation_count = self.accumulator.observations.len();
        self.accumulator.add_chunk(&chunk)?;
        Ok(self.accumulator.observations[observation_count..].to_vec())
    }

    pub(super) fn has_partial_output(&self) -> bool {
        !self.accumulator.observations.is_empty()
            || !self.accumulator.content.is_empty()
            || !self.accumulator.reasoning.is_empty()
            || !self.accumulator.tool_calls.is_empty()
    }

    pub(super) fn finish(self) -> Result<DecodedModelTurn, AgentError> {
        if !self.done {
            return Err(AgentError::model(
                "model stream failed: stream ended before [DONE]",
            ));
        }
        self.accumulator.response()
    }
}

impl ChatAccumulator {
    fn add_chunk(&mut self, chunk: &Map<String, Value>) -> Result<(), AgentError> {
        for key in METADATA_FIELDS {
            if self.metadata.contains_key(key) {
                continue;
            }
            if let Some(value) = chunk.get(key).filter(|value| !value.is_null()) {
                self.metadata.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(usage) = chunk
            .get("usage")
            .and_then(Value::as_object)
            .and_then(NormalizedUsage::from_json)
        {
            self.usage = Some(usage);
        }
        let Some(choices) = chunk.get("choices") else {
            if self.usage.is_some() {
                return Ok(());
            }
            return Err(AgentError::model(
                "model stream failed: event choices were invalid",
            ));
        };
        let Some(choices) = choices.as_array() else {
            return Err(AgentError::model(
                "model stream failed: event choices were invalid",
            ));
        };
        for choice in choices {
            let Some(choice) = choice.as_object() else {
                return Err(AgentError::model(
                    "model stream failed: event choice was invalid",
                ));
            };
            if choice.get("index").and_then(Value::as_u64).unwrap_or(0) != 0 {
                continue;
            }
            self.seen_choice = true;
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(reason.to_owned());
            }
            let delta = choice.get("delta").cloned().unwrap_or_else(|| json!({}));
            let Some(delta) = delta.as_object() else {
                return Err(AgentError::model(
                    "model stream failed: event delta was invalid",
                ));
            };
            self.add_delta(delta)?;
        }
        Ok(())
    }

    fn add_delta(&mut self, delta: &Map<String, Value>) -> Result<(), AgentError> {
        if let Some(role) = delta.get("role").and_then(Value::as_str) {
            self.role = Some(role.to_owned());
        }
        if let Some(content) = delta.get("content").and_then(Value::as_str)
            && !content.is_empty()
        {
            self.content.push(content.to_owned());
            self.observations.push(Observation::TextDelta {
                text: content.to_owned(),
            });
        }
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            self.reasoning.push(reasoning.to_owned());
            self.observations.push(Observation::ReasoningDelta {
                text: reasoning.to_owned(),
            });
        }
        if let Some(tool_calls) = delta.get("tool_calls") {
            self.add_tool_calls(tool_calls)?;
        }
        Ok(())
    }

    fn add_tool_calls(&mut self, tool_calls: &Value) -> Result<(), AgentError> {
        let Some(tool_calls) = tool_calls.as_array() else {
            return Err(AgentError::model(
                "model stream failed: tool call delta was invalid",
            ));
        };
        for tool_call in tool_calls {
            let Some(tool_call) = tool_call.as_object() else {
                return Err(AgentError::model(
                    "model stream failed: tool call was invalid",
                ));
            };
            let Some(index) = tool_call.get("index").and_then(Value::as_u64) else {
                return Err(AgentError::model(
                    "model stream failed: tool call index was invalid",
                ));
            };
            let call = self.tool_calls.entry(index).or_default();
            if let Some(id) = tool_call.get("id").and_then(Value::as_str) {
                call.id = Some(id.to_owned());
            }
            if let Some(kind) = tool_call.get("type").and_then(Value::as_str) {
                call.kind = Some(kind.to_owned());
            }
            let Some(function) = tool_call.get("function") else {
                continue;
            };
            let Some(function) = function.as_object() else {
                return Err(AgentError::model(
                    "model stream failed: tool function was invalid",
                ));
            };
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                call.name.push_str(name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                call.arguments.push_str(arguments);
            }
        }
        Ok(())
    }

    fn response(mut self) -> Result<DecodedModelTurn, AgentError> {
        if !self.seen_choice {
            return Err(AgentError::model(
                "model stream failed: no completion choices received",
            ));
        }
        let mut message = Map::new();
        message.insert(
            "role".to_owned(),
            Value::String(self.role.unwrap_or_else(|| "assistant".to_owned())),
        );
        message.insert("content".to_owned(), Value::String(self.content.concat()));
        if !self.reasoning.is_empty() {
            message.insert(
                "reasoning_content".to_owned(),
                Value::String(self.reasoning.concat()),
            );
        }
        if !self.tool_calls.is_empty() {
            let mut tool_calls = Vec::new();
            for (index, call) in self.tool_calls {
                tool_calls.push(call.into_value(index));
            }
            message.insert("tool_calls".to_owned(), Value::Array(tool_calls));
        }
        let id = self
            .metadata
            .remove("id")
            .and_then(|value| value.as_str().map(str::to_owned));
        let model = self
            .metadata
            .remove("model")
            .and_then(|value| value.as_str().map(str::to_owned));
        Ok(DecodedModelTurn {
            message,
            finish_reason: self.finish_reason,
            usage: self.usage,
            stop_reason: None,
            model,
            id,
            extra_metadata: self.metadata,
            include_choice_index: true,
            observations: self.observations,
        })
    }
}

#[derive(Default)]
struct ToolCall {
    id: Option<String>,
    kind: Option<String>,
    name: String,
    arguments: String,
}

impl ToolCall {
    fn into_value(self, index: u64) -> Value {
        json!({
            "id": self.id.unwrap_or_else(|| format!("call-{index}")),
            "type": self.kind.unwrap_or_else(|| "function".to_owned()),
            "function": {
                "name": self.name,
                "arguments": self.arguments,
            },
        })
    }
}

fn status_reason(status: u16) -> &'static str {
    if status == 400 {
        return "Bad Request";
    }
    if status == 401 {
        return "Unauthorized";
    }
    if status == 403 {
        return "Forbidden";
    }
    if status == 404 {
        return "Not Found";
    }
    if status == 408 {
        return "Request Timeout";
    }
    if status == 409 {
        return "Conflict";
    }
    if status == 422 {
        return "Unprocessable Entity";
    }
    if status == 429 {
        return "Too Many Requests";
    }
    if status == 500 {
        return "Internal Server Error";
    }
    if status == 502 {
        return "Bad Gateway";
    }
    if status == 503 {
        return "Service Unavailable";
    }
    if status == 504 {
        return "Gateway Timeout";
    }
    if status == 529 {
        return "Overloaded";
    }
    "Unknown Status"
}
