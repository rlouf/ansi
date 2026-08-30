//! Implements the OpenAI-compatible Chat Completions transport.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader};
use std::time::Instant;

use serde::Deserialize;

use crate::provider::conversation::{Conversation, ConversationMessage, ToolCall};

use super::*;

/// Calls an OpenAI-compatible Chat Completions endpoint synchronously.
pub struct OpenAiChatCompletionsModel {
    config: OpenAiChatCompletionsConfig,
    agent: ureq::Agent,
}

impl OpenAiChatCompletionsModel {
    /// Creates a reusable HTTP client from validated configuration.
    #[must_use]
    pub fn new(config: OpenAiChatCompletionsConfig) -> Self {
        let http_config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_resolve(Some(config.timeout))
            .timeout_connect(Some(config.timeout))
            .timeout_send_request(Some(config.timeout))
            .timeout_send_body(Some(config.timeout))
            .timeout_recv_body(Some(config.timeout))
            .build();
        Self {
            config,
            agent: ureq::Agent::new_with_config(http_config),
        }
    }

    /// Returns the immutable request configuration.
    #[must_use]
    pub const fn config(&self) -> &OpenAiChatCompletionsConfig {
        &self.config
    }

    fn request(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
        mode: ModelRequestMode,
    ) -> Result<serde_json::Value, ModelError> {
        if !conversation.is_ready_for_model() {
            return Err(ModelError::InvalidResponse {
                message: String::from(
                    "conversation has unresolved tool calls and cannot be sent to the model",
                ),
            });
        }
        let mut messages = Vec::new();
        if !system_prompt.is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": system_prompt,
            }));
        }
        messages.extend(
            conversation
                .messages()
                .iter()
                .map(openai_conversation_message),
        );
        let tools = tools
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": tool.name(),
                        "description": tool.description(),
                        "parameters": tool.parameters(),
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut request = serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
            "n": 1,
            "stream": match mode {
                ModelRequestMode::Complete => false,
                ModelRequestMode::Streaming => true,
            },
        });
        if let Some(effort) = self.config.reasoning_effort {
            request
                .as_object_mut()
                .expect("the request root must remain an object")
                .insert(
                    "reasoning_effort".to_owned(),
                    serde_json::Value::String(effort.as_str().to_owned()),
                );
        }
        Ok(request)
    }

    fn send(&self, model_request: &ModelRequest) -> Result<ModelOutput, ModelError> {
        let started = Instant::now();
        let mut request = self
            .agent
            .post(&self.config.endpoint)
            .header("accept", "application/json");
        if let Some(token) = &self.config.bearer_token {
            request = request.header("authorization", format!("Bearer {}", token.as_str()));
        }
        let mut response = request
            .send_json(model_request.payload())
            .map_err(|error| ModelError::Transport {
                message: error.to_string(),
            })?;
        let status = response.status().as_u16();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let response_body = response
            .body_mut()
            .with_config()
            .limit(self.config.response_body_limit)
            .read_to_string()
            .map_err(|error| match error {
                ureq::Error::BodyExceedsLimit(_limit) => ModelError::ResponseTooLarge {
                    limit: self.config.response_body_limit,
                },
                other => ModelError::Transport {
                    message: other.to_string(),
                },
            })?;
        if !(200..300).contains(&status) {
            return Err(ModelError::HttpStatus {
                status,
                request_id,
                message: openai_error_message(&response_body),
            });
        }
        let document: serde_json::Value =
            serde_json::from_str(&response_body).map_err(|error| {
                ModelError::MalformedResponse {
                    message: error.to_string(),
                }
            })?;
        let response: OpenAiChatResponse =
            serde_json::from_value(document.clone()).map_err(|error| {
                ModelError::MalformedResponse {
                    message: error.to_string(),
                }
            })?;
        let (message, usage) = one_openai_message(response)?;
        let millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        Ok(ModelOutput {
            message,
            usage,
            timing: Some(ModelTiming {
                wall_time_millis: millis,
            }),
            provider_response: Some(ProviderResponseArtifact::new(
                "openai-chat-completions",
                document,
                request_id,
            )),
        })
    }

    fn send_streaming(
        &self,
        model_request: &ModelRequest,
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        let started = Instant::now();
        let mut request = self
            .agent
            .post(&self.config.endpoint)
            .header("accept", "text/event-stream");
        if let Some(token) = &self.config.bearer_token {
            request = request.header("authorization", format!("Bearer {}", token.as_str()));
        }
        let mut response = request
            .send_json(model_request.payload())
            .map_err(|error| ModelError::Transport {
                message: error.to_string(),
            })?;
        let status = response.status().as_u16();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if !(200..300).contains(&status) {
            let response_body = response
                .body_mut()
                .with_config()
                .limit(self.config.response_body_limit)
                .read_to_string()
                .map_err(|error| match error {
                    ureq::Error::BodyExceedsLimit(_limit) => ModelError::ResponseTooLarge {
                        limit: self.config.response_body_limit,
                    },
                    other => ModelError::Transport {
                        message: other.to_string(),
                    },
                })?;
            return Err(ModelError::HttpStatus {
                status,
                request_id,
                message: openai_error_message(&response_body),
            });
        }
        let reader = response
            .body_mut()
            .with_config()
            .limit(self.config.response_body_limit)
            .reader();
        let mut output = read_openai_stream(BufReader::new(reader), sink, cancellation)?;
        if let Some(artifact) = &mut output.provider_response {
            artifact.set_request_id(request_id);
        }
        let millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        output.timing = Some(ModelTiming {
            wall_time_millis: millis,
        });
        Ok(output)
    }
}

impl fmt::Debug for OpenAiChatCompletionsModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiChatCompletionsModel")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl ConversationModel for OpenAiChatCompletionsModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata = ModelRequestMetadata::new(
            "openai-chat-completions",
            &self.config.model,
            serde_json::json!({
                "n": 1,
                "reasoning_effort": self.config.reasoning_effort,
                "stream": match mode {
                    ModelRequestMode::Complete => false,
                    ModelRequestMode::Streaming => true,
                },
                "tool_choice": "auto",
            }),
        );
        let payload = self.request(
            prompt.system_prompt(),
            prompt.conversation(),
            prompt.tools(),
            mode,
        )?;
        Ok(ModelRequest::new(metadata, mode, prompt, payload))
    }

    fn generate<'a>(
        &'a mut self,
        request: &'a ModelRequest,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let output = match request.mode() {
                ModelRequestMode::Complete => self.send(request),
                ModelRequestMode::Streaming => self.send_streaming(request, events, &cancellation),
            }?;
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            Ok(output)
        })
    }
}

#[derive(Debug, Deserialize)]
struct OpenAiChatResponse {
    choices: Vec<OpenAiChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    index: u64,
    message: OpenAiMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    role: Option<String>,
    content: Option<serde_json::Value>,
    refusal: Option<String>,
    tool_calls: Option<Vec<OpenAiToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCall {
    id: Option<String>,
    #[serde(rename = "type")]
    kind: String,
    function: OpenAiFunctionCall,
}

#[derive(Debug, Deserialize)]
struct OpenAiFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct OpenAiChatChunk {
    choices: Vec<OpenAiChunkChoice>,
    usage: Option<OpenAiUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChunkChoice {
    index: u64,
    delta: OpenAiMessageDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessageDelta {
    role: Option<String>,
    content: Option<serde_json::Value>,
    refusal: Option<String>,
    tool_calls: Option<Vec<OpenAiToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct OpenAiToolCallDelta {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<OpenAiFunctionCallDelta>,
}

#[derive(Debug, Deserialize)]
struct OpenAiFunctionCallDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct OpenAiStreamAccumulator {
    role: Option<String>,
    content: String,
    refusal: String,
    calls: Vec<OpenAiToolCallAccumulator>,
    finish_reason: Option<String>,
    usage: Option<OpenAiUsage>,
    documents: Vec<serde_json::Value>,
}

#[derive(Default)]
struct OpenAiToolCallAccumulator {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
struct OpenAiErrorEnvelope {
    error: OpenAiRemoteError,
}

#[derive(Debug, Deserialize)]
struct OpenAiRemoteError {
    message: String,
}

fn read_openai_stream(
    mut reader: impl BufRead,
    sink: &mut dyn ModelEventSink,
    cancellation: &CancellationToken,
) -> Result<ModelOutput, ModelError> {
    let mut accumulator = OpenAiStreamAccumulator::default();
    let mut data = String::new();
    let mut line = String::new();
    loop {
        if cancellation.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        line.clear();
        let count = reader.read_line(&mut line).map_err(stream_read_error)?;
        if count == 0 {
            if !data.is_empty() {
                apply_openai_stream_event(&data, &mut accumulator, sink)?;
            }
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data.is_empty() {
                apply_openai_stream_event(&data, &mut accumulator, sink)?;
                data.clear();
            }
            continue;
        }
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        if !data.is_empty() {
            data.push('\n');
        }
        data.push_str(value);
    }
    finish_openai_stream(accumulator)
}

fn stream_read_error(error: io::Error) -> ModelError {
    if let Some(source) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<ureq::Error>())
        && let ureq::Error::BodyExceedsLimit(limit) = source
    {
        return ModelError::ResponseTooLarge { limit: *limit };
    }
    ModelError::Transport {
        message: error.to_string(),
    }
}

fn apply_openai_stream_event(
    data: &str,
    accumulator: &mut OpenAiStreamAccumulator,
    sink: &mut dyn ModelEventSink,
) -> Result<(), ModelError> {
    if data == "[DONE]" {
        return Ok(());
    }
    let document: serde_json::Value =
        serde_json::from_str(data).map_err(|error| ModelError::MalformedResponse {
            message: error.to_string(),
        })?;
    let chunk: OpenAiChatChunk = serde_json::from_value(document.clone()).map_err(|error| {
        ModelError::MalformedResponse {
            message: error.to_string(),
        }
    })?;
    accumulator.documents.push(document);
    if let Some(usage) = chunk.usage {
        accumulator.usage = Some(usage);
    }
    if chunk.choices.is_empty() {
        return Ok(());
    }
    let [choice] = chunk.choices.as_slice() else {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "expected at most one streamed choice, received {}",
                chunk.choices.len()
            ),
        });
    };
    if choice.index != 0 {
        return Err(ModelError::InvalidResponse {
            message: format!("expected choice index 0, received {}", choice.index),
        });
    }
    if let Some(role) = &choice.delta.role {
        match &accumulator.role {
            Some(existing) if existing != role => {
                return Err(ModelError::InvalidResponse {
                    message: format!("assistant stream changed role from {existing} to {role}"),
                });
            }
            Some(_existing) => {}
            None => accumulator.role = Some(role.clone()),
        }
    }
    let content = openai_assistant_text(choice.delta.content.as_ref())?;
    if !content.is_empty() {
        accumulator.content.push_str(&content);
        sink.emit(ModelEvent::AssistantTextDelta(content));
    }
    if let Some(refusal) = &choice.delta.refusal {
        accumulator.refusal.push_str(refusal);
    }
    let calls = choice.delta.tool_calls.as_deref().unwrap_or_default();
    for call in calls {
        while accumulator.calls.len() <= call.index {
            accumulator.calls.push(OpenAiToolCallAccumulator::default());
        }
        let target = &mut accumulator.calls[call.index];
        if let Some(id) = &call.id {
            target.id.push_str(id);
        }
        if let Some(kind) = &call.kind {
            target.kind.push_str(kind);
        }
        if let Some(function) = &call.function {
            if let Some(name) = &function.name {
                target.name.push_str(name);
            }
            if let Some(arguments) = &function.arguments {
                target.arguments.push_str(arguments);
            }
        }
    }
    if let Some(reason) = &choice.finish_reason {
        match &accumulator.finish_reason {
            Some(existing) if existing != reason => {
                return Err(ModelError::InvalidResponse {
                    message: format!(
                        "assistant stream changed finish reason from {existing} to {reason}"
                    ),
                });
            }
            Some(_existing) => {}
            None => accumulator.finish_reason = Some(reason.clone()),
        }
    }
    Ok(())
}

fn finish_openai_stream(accumulator: OpenAiStreamAccumulator) -> Result<ModelOutput, ModelError> {
    let mut calls = Vec::with_capacity(accumulator.calls.len());
    for call in accumulator.calls {
        calls.push(OpenAiToolCall {
            id: Some(call.id),
            kind: call.kind,
            function: OpenAiFunctionCall {
                name: call.name,
                arguments: call.arguments,
            },
        });
    }
    let refusal = if accumulator.refusal.is_empty() {
        None
    } else {
        Some(accumulator.refusal)
    };
    let content = if accumulator.content.is_empty() {
        None
    } else {
        Some(serde_json::Value::String(accumulator.content))
    };
    let response = OpenAiChatResponse {
        choices: vec![OpenAiChoice {
            index: 0,
            message: OpenAiMessage {
                role: accumulator.role.or_else(|| Some("assistant".to_owned())),
                content,
                refusal,
                tool_calls: if calls.is_empty() { None } else { Some(calls) },
            },
            finish_reason: accumulator.finish_reason,
        }],
        usage: accumulator.usage,
    };
    let (message, usage) = one_openai_message(response)?;
    Ok(ModelOutput {
        message,
        usage,
        timing: None,
        provider_response: Some(ProviderResponseArtifact::new(
            "openai-chat-completions",
            serde_json::Value::Array(accumulator.documents),
            None,
        )),
    })
}

fn one_openai_message(
    response: OpenAiChatResponse,
) -> Result<(AssistantMessage, Option<ModelUsage>), ModelError> {
    let [choice] = response.choices.as_slice() else {
        return Err(ModelError::InvalidResponse {
            message: format!("expected one choice, received {}", response.choices.len()),
        });
    };
    if choice.index != 0 {
        return Err(ModelError::InvalidResponse {
            message: format!("expected choice index 0, received {}", choice.index),
        });
    }
    if choice.message.role.as_deref() != Some("assistant") {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "expected assistant response role, received {:?}",
                choice.message.role
            ),
        });
    }
    let mut content = openai_assistant_text(choice.message.content.as_ref())?;
    if let Some(refusal) = choice
        .message
        .refusal
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        if !content.trim().is_empty() {
            return Err(ModelError::InvalidResponse {
                message: String::from("assistant response contained both text and a refusal"),
            });
        }
        content = refusal.to_owned();
    }

    let provider_calls = choice.message.tool_calls.as_deref().unwrap_or_default();
    let mut calls = Vec::with_capacity(provider_calls.len());
    let mut call_ids = BTreeSet::new();
    for call in provider_calls {
        if call.kind != "function" {
            return Err(ModelError::InvalidResponse {
                message: format!("unsupported tool call type: {}", call.kind),
            });
        }
        let Some(id) = call.id.as_deref().filter(|id| !id.trim().is_empty()) else {
            return Err(ModelError::InvalidResponse {
                message: String::from("assistant tool call is missing a nonempty id"),
            });
        };
        if !call_ids.insert(id) {
            return Err(ModelError::InvalidResponse {
                message: format!("assistant repeated tool call id {id}"),
            });
        }
        if call.function.name.trim().is_empty() {
            return Err(ModelError::InvalidResponse {
                message: String::from("assistant tool call is missing a nonempty function name"),
            });
        }
        calls.push(ToolCall::new(
            id,
            &call.function.name,
            &call.function.arguments,
        ));
    }

    let expected_finish_reason = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    if choice.finish_reason.as_deref() != Some(expected_finish_reason) {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "expected finish_reason {expected_finish_reason}, received {:?}",
                choice.finish_reason
            ),
        });
    }
    if calls.is_empty() && content.trim().is_empty() {
        return Err(ModelError::InvalidResponse {
            message: String::from("terminal assistant response did not contain text"),
        });
    }
    let usage = response.usage.map(|usage| ModelUsage {
        input_tokens: usage.prompt_tokens,
        output_tokens: usage.completion_tokens,
    });
    Ok((AssistantMessage::new(content, calls), usage))
}

fn openai_assistant_text(content: Option<&serde_json::Value>) -> Result<String, ModelError> {
    match content {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(value)) => Ok(value.clone()),
        Some(other) => Err(ModelError::InvalidResponse {
            message: format!("unsupported assistant content shape: {other}"),
        }),
    }
}

fn openai_conversation_message(message: &ConversationMessage) -> serde_json::Value {
    match message {
        ConversationMessage::User(message) => serde_json::json!({
            "role": "user",
            "content": message.content(),
        }),
        ConversationMessage::Assistant(message) => {
            let mut value = serde_json::Map::new();
            value.insert(
                String::from("role"),
                serde_json::Value::String(String::from("assistant")),
            );
            value.insert(
                String::from("content"),
                if message.content().is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::String(message.content().to_owned())
                },
            );
            if message.has_tool_calls() {
                value.insert(
                    String::from("tool_calls"),
                    serde_json::Value::Array(
                        message
                            .tool_calls()
                            .iter()
                            .map(|call| {
                                serde_json::json!({
                                    "id": call.id(),
                                    "type": "function",
                                    "function": {
                                        "name": call.name(),
                                        "arguments": call.arguments_json(),
                                    }
                                })
                            })
                            .collect(),
                    ),
                );
            }
            serde_json::Value::Object(value)
        }
        ConversationMessage::ToolResult(message) => {
            let content =
                if message.is_error() && !message.content().trim_start().starts_with("Error") {
                    format!("Error: {}", message.content())
                } else {
                    message.content().to_owned()
                };
            serde_json::json!({
                "role": "tool",
                "tool_call_id": message.tool_call_id(),
                "name": message.tool_name(),
                "content": content,
            })
        }
    }
}

fn openai_error_message(body: &str) -> String {
    let message = match serde_json::from_str::<OpenAiErrorEnvelope>(body) {
        Ok(envelope) => envelope.error.message,
        Err(_error) => body.trim().to_owned(),
    };
    bounded_text(&message, 1_024)
}

fn bounded_text(value: &str, maximum_chars: usize) -> String {
    value.chars().take(maximum_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::conversation::ToolResultMessage;

    #[derive(Default)]
    struct RecordingModelEvents {
        events: Vec<ModelEvent>,
    }

    impl ModelEventSink for RecordingModelEvents {
        fn emit(&mut self, event: ModelEvent) {
            self.events.push(event);
        }
    }

    #[test]
    fn prepared_requests_distinguish_streaming_and_reasoning_options() {
        let config = OpenAiChatCompletionsConfig::new("http://localhost/v1", "model")
            .unwrap()
            .with_reasoning_effort(ReasoningEffort::High);
        let model = OpenAiChatCompletionsModel::new(config);
        let conversation = Conversation::new("hello").unwrap();
        let prompt = Arc::new(Prompt::new("", conversation, Vec::new()));
        let complete = model
            .prepare_request(Arc::clone(&prompt), ModelRequestMode::Complete)
            .unwrap();
        let streaming = model
            .prepare_request(Arc::clone(&prompt), ModelRequestMode::Streaming)
            .unwrap();
        assert!(std::ptr::eq(prompt.as_ref(), complete.prompt()));
        assert!(std::ptr::eq(prompt.as_ref(), streaming.prompt()));
        assert_eq!(complete.mode(), ModelRequestMode::Complete);
        assert_eq!(streaming.mode(), ModelRequestMode::Streaming);
        assert_eq!(complete.payload()["stream"], false);
        assert_eq!(streaming.payload()["stream"], true);
        let mut expected_streaming = complete.payload().clone();
        expected_streaming
            .as_object_mut()
            .unwrap()
            .insert("stream".to_owned(), serde_json::Value::Bool(true));
        assert_eq!(streaming.payload(), &expected_streaming);
        let complete = complete.metadata();
        let streaming = streaming.metadata();

        assert_eq!(complete.provider(), "openai-chat-completions");
        assert_eq!(complete.model(), "model");
        assert_eq!(complete.options()["stream"], false);
        assert_eq!(streaming.options()["stream"], true);
        assert_eq!(streaming.options()["reasoning_effort"], "high");
        assert_ne!(complete, streaming);
    }

    #[test]
    fn request_preserves_native_roles_and_auto_tool_choice() {
        let config =
            OpenAiChatCompletionsConfig::new("http://localhost:8080/v1", "test-model").unwrap();
        let model = OpenAiChatCompletionsModel::new(config);
        let mut conversation = Conversation::new("inspect").unwrap();
        conversation
            .push_assistant(AssistantMessage::new(
                "Looking.",
                vec![ToolCall::new("call_1", "Read", r#"{"file_path":"a.rs"}"#)],
            ))
            .unwrap();
        conversation
            .push_tool_result(ToolResultMessage::error(
                "call_1",
                "Read",
                "file does not exist",
            ))
            .unwrap();
        let tools = vec![ModelToolDefinition::new(
            "Read",
            "Read a file.",
            serde_json::json!({"type": "object"}),
        )];

        let request = model
            .request(
                "You are a coding agent.",
                &conversation,
                &tools,
                ModelRequestMode::Complete,
            )
            .unwrap();

        assert_eq!(request["tool_choice"], "auto");
        assert!(request.get("reasoning_effort").is_none());
        assert!(request.get("parallel_tool_calls").is_none());
        assert_eq!(request["messages"][0]["role"], "system");
        assert_eq!(request["messages"][1]["role"], "user");
        assert_eq!(request["messages"][2]["role"], "assistant");
        assert_eq!(request["messages"][3]["role"], "tool");
        assert_eq!(request["messages"][3]["tool_call_id"], "call_1");
    }

    #[test]
    fn request_includes_explicit_reasoning_effort() {
        let config = OpenAiChatCompletionsConfig::new("http://localhost:8080/v1", "test-model")
            .unwrap()
            .with_reasoning_effort(ReasoningEffort::High);
        assert_eq!(config.reasoning_effort(), Some(ReasoningEffort::High));
        let model = OpenAiChatCompletionsModel::new(config);
        let conversation = Conversation::new("inspect").unwrap();

        let request = model
            .request("", &conversation, &[], ModelRequestMode::Complete)
            .unwrap();

        assert_eq!(request["reasoning_effort"], "high");
    }

    #[test]
    fn response_accepts_text_with_multiple_calls_and_terminal_text() {
        let calls: OpenAiChatResponse = serde_json::from_value(serde_json::json!({
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Inspecting.",
                    "tool_calls": [
                        {"id": "a", "type": "function", "function": {"name": "Read", "arguments": "{bad json}"}},
                        {"id": "b", "type": "function", "function": {"name": "Grep", "arguments": "{}"}}
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        }))
        .unwrap();
        let (message, _usage) = one_openai_message(calls).unwrap();
        assert_eq!(message.tool_calls().len(), 2);
        assert_eq!(message.tool_calls()[0].arguments_json(), "{bad json}");

        let terminal: OpenAiChatResponse = serde_json::from_value(serde_json::json!({
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Done."},
                "finish_reason": "stop"
            }]
        }))
        .unwrap();
        assert_eq!(
            one_openai_message(terminal).unwrap().0,
            AssistantMessage::text("Done.")
        );
    }

    #[test]
    fn complete_response_preserves_the_provider_document_and_request_id() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let document = serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "Done."},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2}
        });
        let expected = document.clone();
        let server = std::thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4_096];
            loop {
                let count = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..count]);
                let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let header = std::str::from_utf8(&request[..header_end]).unwrap();
                let content_length = header
                    .split("\r\n")
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if !name.eq_ignore_ascii_case("content-length") {
                            return None;
                        }
                        value.trim().parse::<usize>().ok()
                    })
                    .unwrap();
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let body = document.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Request-Id: request-openai-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        let config = OpenAiChatCompletionsConfig::new(endpoint, "model").unwrap();
        let mut model = OpenAiChatCompletionsModel::new(config);
        let prompt = Arc::new(Prompt::new(
            "",
            Conversation::new("hello").unwrap(),
            Vec::new(),
        ));
        let request = model
            .prepare_request(prompt, ModelRequestMode::Complete)
            .unwrap();

        let output = model
            .generate_blocking(
                &request,
                &mut RecordingModelEvents::default(),
                CancellationToken::new(),
            )
            .unwrap();

        server.join().unwrap();
        let artifact = output
            .provider_response
            .expect("provider response should be retained");
        assert_eq!(artifact.provider(), "openai-chat-completions");
        assert_eq!(artifact.request_id(), Some("request-openai-1"));
        assert_eq!(artifact.document(), &expected);
    }

    #[test]
    fn stream_emits_text_deltas_and_reconstructs_the_message() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut events = RecordingModelEvents::default();

        let output =
            read_openai_stream(stream.as_bytes(), &mut events, &CancellationToken::new()).unwrap();

        assert_eq!(output.message, AssistantMessage::text("Hello"));
        let artifact = output
            .provider_response
            .as_ref()
            .expect("stream documents should be retained");
        assert_eq!(artifact.provider(), "openai-chat-completions");
        assert_eq!(artifact.request_id(), None);
        let events_document = artifact.document().as_array().unwrap();
        assert_eq!(events_document.len(), 2);
        assert_eq!(events_document[0]["choices"][0]["delta"]["content"], "Hel");
        assert_eq!(events_document[1]["choices"][0]["delta"]["content"], "lo");
        assert_eq!(
            events.events,
            vec![
                ModelEvent::AssistantTextDelta("Hel".to_owned()),
                ModelEvent::AssistantTextDelta("lo".to_owned()),
            ]
        );
    }

    #[test]
    fn stream_reassembles_fragmented_tool_calls() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_\",\"type\":\"function\",\"function\":{\"name\":\"Ba\",\"arguments\":\"{\\\"com\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"1\",\"function\":{\"name\":\"sh\",\"arguments\":\"mand\\\":\\\"pwd\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut events = RecordingModelEvents::default();

        let output =
            read_openai_stream(stream.as_bytes(), &mut events, &CancellationToken::new()).unwrap();

        assert_eq!(output.message.tool_calls().len(), 1);
        assert_eq!(output.message.tool_calls()[0].id(), "call_1");
        assert_eq!(output.message.tool_calls()[0].name(), "Bash");
        assert_eq!(
            output.message.tool_calls()[0].arguments_json(),
            r#"{"command":"pwd"}"#
        );
        assert!(events.events.is_empty());
    }

    #[test]
    fn streamed_bodies_are_not_bounded_by_the_phase_timeout() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0_u8; 4_096];
            loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0, "client disconnected before sending its request");
                request.extend_from_slice(&chunk[..count]);
                let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let header = std::str::from_utf8(&request[..header_end]).unwrap();
                let content_length = header
                    .split("\r\n")
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let first = serde_json::json!({
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Hel"}, "finish_reason": null}]
            });
            stream
                .write_all(format!("data: {first}\n\n").as_bytes())
                .unwrap();
            stream.flush().unwrap();
            for piece in ["l", "o"] {
                std::thread::sleep(Duration::from_millis(150));
                let next = serde_json::json!({
                    "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": null}]
                });
                stream
                    .write_all(format!("data: {next}\n\n").as_bytes())
                    .unwrap();
                stream.flush().unwrap();
            }
            std::thread::sleep(Duration::from_millis(150));
            let last = serde_json::json!({
                "choices": [{"index": 0, "delta": {"content": "!"}, "finish_reason": "stop"}]
            });
            stream
                .write_all(format!("data: {last}\n\ndata: [DONE]\n\n").as_bytes())
                .unwrap();
        });
        let config = OpenAiChatCompletionsConfig::new(endpoint, "model")
            .unwrap()
            .with_timeout(Duration::from_millis(300));
        let mut model = OpenAiChatCompletionsModel::new(config);
        let prompt = Arc::new(Prompt::new(
            "",
            Conversation::new("hello").unwrap(),
            Vec::new(),
        ));
        let request = model
            .prepare_request(prompt, ModelRequestMode::Streaming)
            .unwrap();

        let output = model
            .generate_blocking(
                &request,
                &mut RecordingModelEvents::default(),
                CancellationToken::new(),
            )
            .unwrap();

        server.join().unwrap();
        assert_eq!(output.message.content(), "Hello!");
    }

    #[test]
    fn stalled_streams_fail_after_the_idle_timeout() {
        use std::io::{Read as _, Write as _};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let mut chunk = [0_u8; 4_096];
            let _count = stream.read(&mut chunk).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let first = serde_json::json!({
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Hel"}, "finish_reason": null}]
            });
            stream
                .write_all(format!("data: {first}\n\n").as_bytes())
                .unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(700));
        });
        let config = OpenAiChatCompletionsConfig::new(endpoint, "model")
            .unwrap()
            .with_timeout(Duration::from_millis(200));
        let mut model = OpenAiChatCompletionsModel::new(config);
        let prompt = Arc::new(Prompt::new(
            "",
            Conversation::new("hello").unwrap(),
            Vec::new(),
        ));
        let request = model
            .prepare_request(prompt, ModelRequestMode::Streaming)
            .unwrap();

        let error = model
            .generate_blocking(
                &request,
                &mut RecordingModelEvents::default(),
                CancellationToken::new(),
            )
            .unwrap_err();

        server.join().unwrap();
        let ModelError::Transport { message } = error else {
            panic!("a stalled stream should be a transport failure: {error:?}");
        };
        assert!(message.contains("timeout"), "{message}");
    }

    #[test]
    fn stream_observes_cancellation_before_reading() {
        let mut events = RecordingModelEvents::default();
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        assert_eq!(
            read_openai_stream("data: [DONE]\n\n".as_bytes(), &mut events, &cancellation),
            Err(ModelError::Cancelled)
        );
    }

    #[test]
    fn configuration_rejects_invalid_values_and_redacts_tokens() {
        assert!(matches!(
            OpenAiChatCompletionsConfig::new("file:///tmp/socket", "model"),
            Err(ModelConfigError::InvalidBaseUrl { .. })
        ));
        assert_eq!(
            OpenAiChatCompletionsConfig::new("http://localhost:8080/v1", ""),
            Err(ModelConfigError::EmptyModel)
        );
        let token = BearerToken::new("do-not-print-me").unwrap();
        assert!(!format!("{token:?}").contains("do-not-print-me"));
    }
}
