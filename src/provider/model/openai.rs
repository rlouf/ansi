//! Implements the OpenAI-compatible Chat Completions adapter.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::capability::CancellationToken;
use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationMessage, ToolCall,
};
use crate::provider::model::{
    BearerToken, ConversationModel, ModelConfigError, ModelError, ModelEvent, ModelEventSink,
    ModelOutput, ModelRequest, ModelRequestMetadata, ModelRequestMode, ModelToolDefinition,
    ModelUsage, Prompt, ProviderResponseArtifact, ReasoningEffort,
};
use crate::provider::transport;

const PROVIDER_ID: &str = "openai-chat-completions";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_RESPONSE_LIMIT: u64 = 1_048_576;

/// Configures one synchronous OpenAI-compatible Chat Completions adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiChatCompletionsConfig {
    endpoint: String,
    model: String,
    bearer_token: Option<BearerToken>,
    reasoning_effort: Option<ReasoningEffort>,
    timeout: Duration,
    response_body_limit: u64,
}

impl OpenAiChatCompletionsConfig {
    /// Creates configuration from an API base URL and model identifier.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the URL is not HTTP(S) or the model is empty.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, ModelConfigError> {
        let base_url = base_url.into();
        let model = model.into();
        if model.trim().is_empty() {
            return Err(ModelConfigError::EmptyModel);
        }
        let endpoint = transport::endpoint(&base_url, "/chat/completions")?;
        Ok(Self {
            endpoint,
            model,
            bearer_token: None,
            reasoning_effort: None,
            timeout: DEFAULT_TIMEOUT,
            response_body_limit: DEFAULT_RESPONSE_LIMIT,
        })
    }

    /// Adds bearer authentication for servers that require it.
    #[must_use]
    pub fn with_bearer_token(mut self, token: BearerToken) -> Self {
        self.bearer_token = Some(token);
        self
    }

    /// Requests an explicit reasoning effort from compatible models.
    #[must_use]
    pub const fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }

    /// Replaces the deadline for name resolution, connection, upload, the wait
    /// for response headers, and each pause between response-body reads. A
    /// generation may run longer than this in total as long as the server
    /// keeps sending.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Replaces the maximum accepted response body size in bytes.
    #[must_use]
    pub const fn with_response_body_limit(mut self, limit: u64) -> Self {
        self.response_body_limit = limit;
        self
    }

    /// Returns the concrete Chat Completions endpoint.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the exact model identifier sent to the provider.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the explicit reasoning effort, if one was selected.
    #[must_use]
    pub const fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }
}

/// Calls an OpenAI-compatible Chat Completions endpoint synchronously.
pub struct OpenAiChatCompletionsModel {
    config: OpenAiChatCompletionsConfig,
    agent: ureq::Agent,
}

impl OpenAiChatCompletionsModel {
    /// Creates a reusable HTTP client from validated configuration.
    #[must_use]
    pub fn new(config: OpenAiChatCompletionsConfig) -> Self {
        let agent = transport::http_agent(config.timeout);
        Self { config, agent }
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
        let mut messages = Vec::with_capacity(conversation.messages().len() + 1);
        if !system_prompt.is_empty() {
            messages.push(serde_json::json!({
                "role": "system",
                "content": system_prompt,
            }));
        }
        for message in conversation.messages() {
            messages.push(openai_conversation_message(message));
        }
        let mut request = serde_json::json!({
            "model": self.config.model,
            "messages": messages,
            "tools": openai_tools(tools),
            "tool_choice": "auto",
            "n": 1,
            "stream": streaming_flag(mode),
        });
        if let Some(effort) = self.config.reasoning_effort {
            request
                .as_object_mut()
                .expect("the request root must remain an object")
                .insert(
                    "reasoning_effort".to_owned(),
                    serde_json::Value::String(openai_reasoning_effort(effort).to_owned()),
                );
        }
        Ok(request)
    }

    fn post(
        &self,
        request: &ModelRequest,
        accept: &str,
    ) -> Result<transport::HttpResponse, ModelError> {
        let bearer = self
            .config
            .bearer_token
            .as_ref()
            .map(|token| format!("Bearer {}", token.as_str()));
        let mut headers = vec![("accept", accept)];
        if let Some(bearer) = &bearer {
            headers.push(("authorization", bearer));
        }
        transport::post_json(
            &self.agent,
            &self.config.endpoint,
            &headers,
            request.payload(),
            self.config.response_body_limit,
        )
    }

    fn send(&self, request: &ModelRequest) -> Result<ModelOutput, ModelError> {
        let started = Instant::now();
        let response = self.post(request, "application/json")?;
        let request_id = response.request_id().map(str::to_owned);
        let document = response.read_json()?;
        let response: OpenAiChatResponse =
            serde_json::from_value(document.clone()).map_err(|error| {
                ModelError::MalformedResponse {
                    message: error.to_string(),
                }
            })?;
        let (message, usage) = one_openai_message(response)?;
        Ok(ModelOutput {
            message,
            usage,
            timing: Some(transport::timing_since(started)),
            provider_response: Some(ProviderResponseArtifact::new(
                PROVIDER_ID,
                document,
                request_id,
            )),
        })
    }

    fn send_streaming(
        &self,
        request: &ModelRequest,
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        let started = Instant::now();
        let mut response = self.post(request, "text/event-stream")?;
        let request_id = response.request_id().map(str::to_owned);
        let mut accumulator = OpenAiStreamAccumulator::default();
        response.for_each_sse_event(cancellation, |data| {
            apply_openai_stream_event(data, &mut accumulator, sink)
        })?;
        let mut output = finish_openai_stream(accumulator)?;
        if let Some(artifact) = &mut output.provider_response {
            artifact.set_request_id(request_id);
        }
        output.timing = Some(transport::timing_since(started));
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
            PROVIDER_ID,
            &self.config.model,
            serde_json::json!({
                "n": 1,
                "reasoning_effort": self.config.reasoning_effort.map(openai_reasoning_effort),
                "stream": streaming_flag(mode),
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

    fn generate(
        &mut self,
        request: &ModelRequest,
        events: &mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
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
    }
}

/// Maps ansi's reasoning scale onto the `reasoning_effort` request field.
///
/// Chat Completions accepts the same six levels, so the mapping is one to one;
/// it still lives here so this adapter, not the neutral enum, owns the wire
/// vocabulary.
const fn openai_reasoning_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
    }
}

const fn streaming_flag(mode: ModelRequestMode) -> bool {
    match mode {
        ModelRequestMode::Complete => false,
        ModelRequestMode::Streaming => true,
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
    apply_chunk_choice(choice, accumulator, sink)
}

fn apply_chunk_choice(
    choice: &OpenAiChunkChoice,
    accumulator: &mut OpenAiStreamAccumulator,
    sink: &mut dyn ModelEventSink,
) -> Result<(), ModelError> {
    if let Some(role) = &choice.delta.role {
        settle_stream_field(&mut accumulator.role, role, "role")?;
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
        apply_tool_call_delta(call, &mut accumulator.calls);
    }
    if let Some(reason) = &choice.finish_reason {
        settle_stream_field(&mut accumulator.finish_reason, reason, "finish reason")?;
    }
    Ok(())
}

/// Records a once-only stream field, rejecting a later chunk that changes it.
fn settle_stream_field(
    slot: &mut Option<String>,
    value: &str,
    field: &str,
) -> Result<(), ModelError> {
    match slot {
        Some(existing) if existing != value => Err(ModelError::InvalidResponse {
            message: format!("assistant stream changed {field} from {existing} to {value}"),
        }),
        Some(_existing) => Ok(()),
        None => {
            *slot = Some(value.to_owned());
            Ok(())
        }
    }
}

fn apply_tool_call_delta(call: &OpenAiToolCallDelta, calls: &mut Vec<OpenAiToolCallAccumulator>) {
    while calls.len() <= call.index {
        calls.push(OpenAiToolCallAccumulator::default());
    }
    let target = &mut calls[call.index];
    if let Some(id) = &call.id {
        target.id.push_str(id);
    }
    if let Some(kind) = &call.kind {
        target.kind.push_str(kind);
    }
    let Some(function) = &call.function else {
        return;
    };
    if let Some(name) = &function.name {
        target.name.push_str(name);
    }
    if let Some(arguments) = &function.arguments {
        target.arguments.push_str(arguments);
    }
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
            PROVIDER_ID,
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
    let content = assistant_content(&choice.message)?;
    let calls = assistant_tool_calls(choice.message.tool_calls.as_deref().unwrap_or_default())?;
    check_finish_reason(choice.finish_reason.as_deref(), &calls)?;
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

/// Returns the assistant text, letting a refusal stand in for absent content.
fn assistant_content(message: &OpenAiMessage) -> Result<String, ModelError> {
    let content = openai_assistant_text(message.content.as_ref())?;
    let Some(refusal) = message
        .refusal
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(content);
    };
    if !content.trim().is_empty() {
        return Err(ModelError::InvalidResponse {
            message: String::from("assistant response contained both text and a refusal"),
        });
    }
    Ok(refusal.to_owned())
}

fn assistant_tool_calls(provider_calls: &[OpenAiToolCall]) -> Result<Vec<ToolCall>, ModelError> {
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
    Ok(calls)
}

fn check_finish_reason(finish_reason: Option<&str>, calls: &[ToolCall]) -> Result<(), ModelError> {
    let expected = if calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    if finish_reason != Some(expected) {
        return Err(ModelError::InvalidResponse {
            message: format!("expected finish_reason {expected}, received {finish_reason:?}"),
        });
    }
    Ok(())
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

fn openai_tools(tools: &[ModelToolDefinition]) -> Vec<serde_json::Value> {
    let mut values = Vec::with_capacity(tools.len());
    for tool in tools {
        values.push(serde_json::json!({
            "type": "function",
            "function": {
                "name": tool.name(),
                "description": tool.description(),
                "parameters": tool.parameters(),
            }
        }));
    }
    values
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
                let mut calls = Vec::with_capacity(message.tool_calls().len());
                for call in message.tool_calls() {
                    calls.push(serde_json::json!({
                        "id": call.id(),
                        "type": "function",
                        "function": {
                            "name": call.name(),
                            "arguments": call.arguments_json(),
                        }
                    }));
                }
                value.insert(String::from("tool_calls"), serde_json::Value::Array(calls));
            }
            serde_json::Value::Object(value)
        }
        ConversationMessage::ToolResult(message) => serde_json::json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id(),
            "name": message.tool_name(),
            "content": transport::tool_result_text(message),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use crate::provider::conversation::ToolResultMessage;
    use crate::provider::transport::testing::read_http_request;

    #[derive(Default)]
    struct RecordingModelEvents {
        events: Vec<ModelEvent>,
    }

    impl ModelEventSink for RecordingModelEvents {
        fn emit(&mut self, event: ModelEvent) {
            self.events.push(event);
        }
    }

    fn read_openai_stream(
        stream: &[u8],
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        let mut accumulator = OpenAiStreamAccumulator::default();
        transport::for_each_sse_event(stream, cancellation, |data| {
            apply_openai_stream_event(data, &mut accumulator, sink)
        })?;
        finish_openai_stream(accumulator)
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
        assert_eq!(
            request["messages"][3]["content"],
            "Error: file does not exist"
        );
    }

    #[test]
    fn request_maps_every_reasoning_effort_level() {
        let levels = [
            (ReasoningEffort::None, "none"),
            (ReasoningEffort::Minimal, "minimal"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::Xhigh, "xhigh"),
        ];
        for (effort, wire) in levels {
            let config = OpenAiChatCompletionsConfig::new("http://localhost:8080/v1", "test-model")
                .unwrap()
                .with_reasoning_effort(effort);
            assert_eq!(config.reasoning_effort(), Some(effort));
            let model = OpenAiChatCompletionsModel::new(config);
            let conversation = Conversation::new("inspect").unwrap();

            let request = model
                .request("", &conversation, &[], ModelRequestMode::Complete)
                .unwrap();

            assert_eq!(request["reasoning_effort"], wire);
        }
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
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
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
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let _request = read_http_request(&mut stream);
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
            .generate(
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
    fn error_statuses_carry_the_provider_message_and_request_id() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let _request = read_http_request(&mut stream);
            let body = r#"{"error":{"message":"quota exceeded","type":"insufficient_quota"}}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nX-Request-Id: request-openai-2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

        let error = model
            .generate(
                &request,
                &mut RecordingModelEvents::default(),
                CancellationToken::new(),
            )
            .unwrap_err();

        server.join().unwrap();
        assert_eq!(
            error,
            ModelError::HttpStatus {
                status: 429,
                request_id: Some("request-openai-2".to_owned()),
                message: "quota exceeded".to_owned(),
            }
        );
        assert!(error.is_retryable());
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
    fn stream_rejects_a_changed_role_or_finish_reason() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"user\"},\"finish_reason\":\"stop\"}]}\n\n",
        );
        let mut events = RecordingModelEvents::default();

        let error = read_openai_stream(stream.as_bytes(), &mut events, &CancellationToken::new())
            .unwrap_err();

        assert_eq!(
            error,
            ModelError::InvalidResponse {
                message: "assistant stream changed role from assistant to user".to_owned(),
            }
        );
    }

    #[test]
    fn streamed_bodies_are_not_bounded_by_the_phase_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let _request = read_http_request(&mut stream);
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
                thread::sleep(Duration::from_millis(150));
                let next = serde_json::json!({
                    "choices": [{"index": 0, "delta": {"content": piece}, "finish_reason": null}]
                });
                stream
                    .write_all(format!("data: {next}\n\n").as_bytes())
                    .unwrap();
                stream.flush().unwrap();
            }
            thread::sleep(Duration::from_millis(150));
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
            .generate(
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
        use std::io::Read as _;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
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
            thread::sleep(Duration::from_millis(700));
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
            .generate(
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
        assert_eq!(
            OpenAiChatCompletionsConfig::new("file:///tmp/socket", "model"),
            Err(ModelConfigError::InvalidBaseUrl {
                value: "file:///tmp/socket".to_owned(),
            })
        );
        assert_eq!(
            OpenAiChatCompletionsConfig::new("http://localhost:8080/v1", ""),
            Err(ModelConfigError::EmptyModel)
        );
        let token = BearerToken::new("do-not-print-me").unwrap();
        assert!(!format!("{token:?}").contains("do-not-print-me"));
    }
}
