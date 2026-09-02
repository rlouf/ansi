//! Implements the Codex Responses adapter backed by a ChatGPT subscription.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::capability::CancellationToken;
use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationMessage, ProviderState, ToolCall,
};
use crate::provider::model::{
    ConversationModel, ModelConfigError, ModelError, ModelEvent, ModelEventSink, ModelOutput,
    ModelRequest, ModelRequestMetadata, ModelRequestMode, ModelToolDefinition, ModelUsage, Prompt,
    ProviderResponseArtifact, ReasoningEffort,
};
use crate::provider::transport;

mod auth;

pub use auth::CodexAuthError;

use auth::{CodexCredentials, CredentialStore};

const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";
const DEFAULT_MODEL: &str = "gpt-5.6-sol";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_RESPONSE_LIMIT: u64 = 4_194_304;
const PROVIDER_ID: &str = "openai-codex-responses";

/// Configures the Responses endpoint available through a ChatGPT subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptCodexConfig {
    endpoint: String,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    auth_path: PathBuf,
    timeout: Duration,
    response_body_limit: u64,
}

impl ChatGptCodexConfig {
    /// Creates the default subscription-backed Codex configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the Codex home directory cannot be determined.
    pub fn default_subscription() -> Result<Self, CodexAuthError> {
        Self::subscription(None, None)
    }

    /// Creates subscription configuration with optional endpoint and model overrides.
    ///
    /// # Errors
    ///
    /// Returns an error when credentials cannot be located or an override is invalid.
    pub fn subscription(
        base_url: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self, CodexAuthError> {
        Self::new(
            base_url.unwrap_or(DEFAULT_BASE_URL),
            model.unwrap_or(DEFAULT_MODEL),
            auth::default_auth_path()?,
        )
        .map_err(CodexAuthError::Configuration)
    }

    /// Creates a configuration with an explicit endpoint, model, and auth file.
    ///
    /// This constructor is useful for self-hosted protocol proxies and tests.
    ///
    /// # Errors
    ///
    /// Returns an error when the base URL or model identifier is invalid.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        auth_path: impl Into<PathBuf>,
    ) -> Result<Self, ModelConfigError> {
        let base_url = base_url.into();
        let model = model.into();
        if model.trim().is_empty() {
            return Err(ModelConfigError::EmptyModel);
        }
        let endpoint = transport::endpoint(&base_url, "/codex/responses")?;
        Ok(Self {
            endpoint,
            model,
            reasoning_effort: None,
            auth_path: auth_path.into(),
            timeout: DEFAULT_TIMEOUT,
            response_body_limit: DEFAULT_RESPONSE_LIMIT,
        })
    }

    /// Requests an explicit reasoning effort from Codex.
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

    /// Replaces the maximum accepted response size.
    #[must_use]
    pub const fn with_response_body_limit(mut self, limit: u64) -> Self {
        self.response_body_limit = limit;
        self
    }

    /// Returns the exact Codex Responses endpoint.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the selected model identifier.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the Codex CLI credential file used by this adapter.
    #[must_use]
    pub fn auth_path(&self) -> &Path {
        &self.auth_path
    }
}

/// Calls the ChatGPT Codex Responses endpoint with Codex CLI credentials.
pub struct ChatGptCodexModel {
    config: ChatGptCodexConfig,
    credentials: CredentialStore,
    agent: ureq::Agent,
    session_id: String,
}

impl ChatGptCodexModel {
    /// Creates a reusable subscription-backed model adapter.
    #[must_use]
    pub fn new(config: ChatGptCodexConfig) -> Self {
        let session_id = format!("ansi-{}-{}", std::process::id(), unix_timestamp_millis());
        Self {
            credentials: CredentialStore::new(config.auth_path.clone()),
            agent: transport::http_agent(config.timeout),
            config,
            session_id,
        }
    }

    /// Returns the immutable request configuration.
    #[must_use]
    pub const fn config(&self) -> &ChatGptCodexConfig {
        &self.config
    }

    fn request(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<serde_json::Value, ModelError> {
        if !conversation.is_ready_for_model() {
            return Err(ModelError::InvalidResponse {
                message: String::from(
                    "conversation has unresolved tool calls and cannot be sent to the model",
                ),
            });
        }
        let mut request = serde_json::json!({
            "model": self.config.model,
            "stream": true,
            "store": false,
            "input": responses_input(conversation),
            "include": ["reasoning.encrypted_content"],
            "parallel_tool_calls": true,
            "prompt_cache_key": self.session_id,
            "tools": responses_tools(tools),
            "tool_choice": "auto",
            "reasoning": self.reasoning_options(),
        });
        if !system_prompt.is_empty() {
            request
                .as_object_mut()
                .expect("the Responses request root must remain an object")
                .insert(
                    String::from("instructions"),
                    serde_json::Value::String(system_prompt.to_owned()),
                );
        }
        Ok(request)
    }

    fn reasoning_options(&self) -> serde_json::Value {
        let mut reasoning = serde_json::Map::new();
        reasoning.insert(
            String::from("summary"),
            serde_json::Value::String(String::from("auto")),
        );
        if let Some(effort) = self.config.reasoning_effort {
            reasoning.insert(
                String::from("effort"),
                serde_json::Value::String(codex_reasoning_effort(effort).to_owned()),
            );
        }
        serde_json::Value::Object(reasoning)
    }

    fn post(
        &self,
        request: &ModelRequest,
        credentials: &CodexCredentials,
    ) -> Result<transport::HttpResponse, ModelError> {
        let bearer = format!("Bearer {}", credentials.access_token.as_str());
        let headers = [
            ("authorization", bearer.as_str()),
            ("chatgpt-account-id", credentials.account_id.as_str()),
            ("originator", "ansi"),
            ("openai-beta", "responses=experimental"),
            ("session-id", self.session_id.as_str()),
            ("accept", "text/event-stream"),
        ];
        transport::post_json(
            &self.agent,
            &self.config.endpoint,
            &headers,
            request.payload(),
            self.config.response_body_limit,
        )
    }

    /// Retries one rejected request with the login re-read from disk.
    ///
    /// Another Codex process may have rotated the token since it was cached;
    /// when the file still holds the rejected token the original rejection
    /// stands so a revoked login surfaces instead of looping.
    fn retry_unauthorized(
        &mut self,
        request: &ModelRequest,
        rejected: &CodexCredentials,
        cancellation: &CancellationToken,
        rejection: ModelError,
    ) -> Result<transport::HttpResponse, ModelError> {
        self.credentials.invalidate();
        let credentials = self
            .credentials
            .credentials(cancellation)
            .map_err(auth_error)?;
        if credentials.access_token == rejected.access_token {
            return Err(rejection);
        }
        self.post(request, &credentials)
    }

    fn send_streaming(
        &mut self,
        request: &ModelRequest,
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        let started = Instant::now();
        let credentials = self
            .credentials
            .credentials(cancellation)
            .map_err(auth_error)?;
        let mut response = match self.post(request, &credentials) {
            Ok(response) => response,
            Err(error) if is_unauthorized(&error) => {
                self.retry_unauthorized(request, &credentials, cancellation, error)?
            }
            Err(error) => return Err(error),
        };
        let request_id = response.request_id().map(str::to_owned);
        let mut accumulator = ResponsesAccumulator::default();
        response.for_each_sse_event(cancellation, |data| {
            apply_responses_event(data, &mut accumulator, sink)
        })?;
        let mut output = finish_responses_stream(accumulator)?;
        if let Some(artifact) = &mut output.provider_response {
            artifact.set_request_id(request_id);
        }
        output.timing = Some(transport::timing_since(started));
        Ok(output)
    }
}

impl fmt::Debug for ChatGptCodexModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatGptCodexModel")
            .field("config", &self.config)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl ConversationModel for ChatGptCodexModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        _preferred_mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata = ModelRequestMetadata::new(
            PROVIDER_ID,
            &self.config.model,
            serde_json::json!({
                "include": ["reasoning.encrypted_content"],
                "parallel_tool_calls": true,
                "prompt_cache_key": self.session_id,
                "reasoning": {
                    "effort": self.config.reasoning_effort.map(codex_reasoning_effort),
                    "summary": "auto",
                },
                "store": false,
                "stream": true,
                "tool_choice": "auto",
            }),
        );
        let payload = self.request(
            prompt.system_prompt(),
            prompt.conversation(),
            prompt.tools(),
        )?;
        Ok(ModelRequest::new(
            metadata,
            ModelRequestMode::Streaming,
            prompt,
            payload,
        ))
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
        self.send_streaming(request, events, &cancellation)
    }
}

/// Maps ansi's reasoning scale onto the Responses `reasoning.effort` field.
///
/// Codex exposes the same six levels; the mapping still lives here so this
/// adapter, not the neutral enum, owns the wire vocabulary.
const fn codex_reasoning_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
    }
}

fn auth_error(error: CodexAuthError) -> ModelError {
    match &error {
        CodexAuthError::Cancelled => ModelError::Cancelled,
        CodexAuthError::Configuration(_)
        | CodexAuthError::MissingHome
        | CodexAuthError::MissingLogin { path: _ }
        | CodexAuthError::InvalidLogin {
            path: _,
            message: _,
        } => ModelError::Configuration {
            message: error.to_string(),
        },
        CodexAuthError::Refresh { message: _ } => ModelError::Transport {
            message: error.to_string(),
        },
    }
}

fn is_unauthorized(error: &ModelError) -> bool {
    match error {
        ModelError::HttpStatus {
            status,
            request_id: _,
            message: _,
        } => *status == 401,
        ModelError::Transport { message: _ }
        | ModelError::ResponseTooLarge { limit: _ }
        | ModelError::MalformedResponse { message: _ }
        | ModelError::InvalidResponse { message: _ }
        | ModelError::Configuration { message: _ }
        | ModelError::Cancelled => false,
    }
}

#[derive(Default)]
struct ResponsesAccumulator {
    output_items: Vec<serde_json::Value>,
    completed_output: Option<Vec<serde_json::Value>>,
    usage: Option<ModelUsage>,
    documents: Vec<serde_json::Value>,
    completed: bool,
}

fn apply_responses_event(
    data: &str,
    accumulator: &mut ResponsesAccumulator,
    sink: &mut dyn ModelEventSink,
) -> Result<(), ModelError> {
    if data == "[DONE]" {
        return Ok(());
    }
    let event: serde_json::Value =
        serde_json::from_str(data).map_err(|error| ModelError::MalformedResponse {
            message: error.to_string(),
        })?;
    accumulator.documents.push(event.clone());
    let kind = event
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    match kind {
        "response.output_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(serde_json::Value::as_str)
                && !delta.is_empty()
            {
                sink.emit(ModelEvent::AssistantTextDelta(delta.to_owned()));
            }
        }
        "response.output_item.done" => {
            let Some(item) = event.get("item") else {
                return Err(ModelError::MalformedResponse {
                    message: String::from("response.output_item.done is missing its item"),
                });
            };
            accumulator.output_items.push(item.clone());
        }
        "response.completed" | "response.done" => {
            let response = event.get("response").unwrap_or(&event);
            if let Some(output) = response.get("output").and_then(serde_json::Value::as_array) {
                accumulator.completed_output = Some(output.clone());
            }
            accumulator.usage = response.get("usage").and_then(responses_usage);
            accumulator.completed = true;
        }
        "response.failed" | "response.incomplete" | "error" => {
            return Err(ModelError::InvalidResponse {
                message: response_event_error(&event),
            });
        }
        _other => {}
    }
    Ok(())
}

fn finish_responses_stream(accumulator: ResponsesAccumulator) -> Result<ModelOutput, ModelError> {
    if !accumulator.completed {
        return Err(ModelError::InvalidResponse {
            message: String::from("Codex Responses stream ended before response.completed"),
        });
    }
    let items = if accumulator.output_items.is_empty() {
        accumulator.completed_output.unwrap_or_default()
    } else {
        accumulator.output_items
    };
    let message = assistant_from_response_items(&items)?;
    Ok(ModelOutput {
        message,
        usage: accumulator.usage,
        timing: None,
        provider_response: Some(ProviderResponseArtifact::new(
            PROVIDER_ID,
            serde_json::Value::Array(accumulator.documents),
            None,
        )),
    })
}

fn assistant_from_response_items(
    items: &[serde_json::Value],
) -> Result<AssistantMessage, ModelError> {
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut call_ids = BTreeSet::new();
    for item in items {
        let kind = item
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        match kind {
            "message" => append_output_text(item, &mut text)?,
            "function_call" => {
                let call_id = required_string(item, "call_id", "function call")?;
                let name = required_string(item, "name", "function call")?;
                let arguments = required_string(item, "arguments", "function call")?;
                if !call_ids.insert(call_id) {
                    return Err(ModelError::InvalidResponse {
                        message: format!("assistant repeated tool call id {call_id}"),
                    });
                }
                calls.push(ToolCall::new(call_id, name, arguments));
            }
            "reasoning" => {}
            _other => {}
        }
    }
    if text.trim().is_empty() && calls.is_empty() {
        return Err(ModelError::InvalidResponse {
            message: String::from("Codex response contained neither assistant text nor tool calls"),
        });
    }
    let state = ProviderState::new(PROVIDER_ID, items.to_vec());
    Ok(AssistantMessage::new(text, calls).with_provider_state(state))
}

fn append_output_text(item: &serde_json::Value, text: &mut String) -> Result<(), ModelError> {
    let role = item
        .get("role")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("assistant");
    if role != "assistant" {
        return Err(ModelError::InvalidResponse {
            message: format!("expected assistant response item, received role {role}"),
        });
    }
    let Some(content) = item.get("content").and_then(serde_json::Value::as_array) else {
        return Ok(());
    };
    for part in content {
        let kind = part
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        match kind {
            "output_text" | "refusal" => {
                if let Some(value) = part.get("text").and_then(serde_json::Value::as_str) {
                    text.push_str(value);
                }
            }
            _other => {}
        }
    }
    Ok(())
}

fn responses_input(conversation: &Conversation) -> Vec<serde_json::Value> {
    let mut input = Vec::new();
    for message in conversation.messages() {
        match message {
            ConversationMessage::User(message) => input.push(serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": message.content()}],
            })),
            ConversationMessage::Assistant(message) => {
                let state = message
                    .provider_state()
                    .filter(|state| state.provider() == PROVIDER_ID);
                if let Some(state) = state {
                    input.extend(state.items().iter().cloned());
                } else {
                    if !message.content().is_empty() {
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": message.content(),
                            }],
                        }));
                    }
                    for call in message.tool_calls() {
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": call.id(),
                            "name": call.name(),
                            "arguments": call.arguments_json(),
                        }));
                    }
                }
            }
            ConversationMessage::ToolResult(message) => {
                input.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id(),
                    "output": transport::tool_result_text(message),
                }));
            }
        }
    }
    input
}

fn responses_tools(tools: &[ModelToolDefinition]) -> Vec<serde_json::Value> {
    let mut values = Vec::with_capacity(tools.len());
    for tool in tools {
        values.push(serde_json::json!({
            "type": "function",
            "name": tool.name(),
            "description": tool.description(),
            "parameters": tool.parameters(),
            "strict": false,
        }));
    }
    values
}

fn responses_usage(value: &serde_json::Value) -> Option<ModelUsage> {
    Some(ModelUsage {
        input_tokens: value.get("input_tokens")?.as_u64()?,
        output_tokens: value.get("output_tokens")?.as_u64()?,
    })
}

fn required_string<'a>(
    value: &'a serde_json::Value,
    field: &str,
    context: &str,
) -> Result<&'a str, ModelError> {
    let Some(value) = value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Err(ModelError::InvalidResponse {
            message: format!("{context} is missing a nonempty {field}"),
        });
    };
    Ok(value)
}

fn response_event_error(event: &serde_json::Value) -> String {
    let message = event
        .pointer("/response/error/message")
        .or_else(|| event.pointer("/error/message"))
        .or_else(|| event.get("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Codex Responses request failed");
    transport::bounded_text(message)
}

fn unix_timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::thread;

    use super::auth::testing::{access_token, write_login};
    use super::auth::unix_timestamp;
    use super::*;
    use crate::provider::conversation::{ToolResultMessage, UserMessage};
    use crate::provider::transport::testing::read_http_request;

    #[derive(Default)]
    struct RecordingEvents(Vec<ModelEvent>);

    impl ModelEventSink for RecordingEvents {
        fn emit(&mut self, event: ModelEvent) {
            self.0.push(event);
        }
    }

    fn read_responses_stream(
        stream: &[u8],
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        let mut accumulator = ResponsesAccumulator::default();
        transport::for_each_sse_event(stream, cancellation, |data| {
            apply_responses_event(data, &mut accumulator, sink)
        })?;
        finish_responses_stream(accumulator)
    }

    fn completed_stream(text: &str) -> String {
        let item = serde_json::json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        });
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {"output": [item]}
        });
        format!("data: {completed}\n\ndata: [DONE]\n\n")
    }

    fn write_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nX-Request-Id: request-codex-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    }

    fn bearer_token(request: &str) -> String {
        let mut token = None;
        for line in request.split("\r\n") {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("authorization") {
                token = value.trim().strip_prefix("Bearer ").map(str::to_owned);
            }
        }
        token.expect("request must carry a bearer token")
    }

    #[test]
    fn response_items_are_decoded_and_replayed_verbatim() {
        let raw_items = vec![
            serde_json::json!({
                "id": "rs_1",
                "type": "reasoning",
                "encrypted_content": "opaque",
                "summary": [],
            }),
            serde_json::json!({
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "read",
                "arguments": "{\"path\":\"src/lib.rs\"}",
                "status": "completed",
            }),
        ];
        let assistant = assistant_from_response_items(&raw_items).unwrap();
        let mut conversation = Conversation::new("inspect").unwrap();
        conversation.push_assistant(assistant).unwrap();
        conversation
            .push_tool_result(ToolResultMessage::error("call_1", "read", "missing"))
            .unwrap();
        conversation
            .push_user(UserMessage::new("continue"))
            .unwrap();

        let input = responses_input(&conversation);

        assert_eq!(&input[1..3], raw_items.as_slice());
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["output"], "Error: missing");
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
            let config = ChatGptCodexConfig::new("http://localhost", "test-model", "auth.json")
                .unwrap()
                .with_reasoning_effort(effort);
            let model = ChatGptCodexModel::new(config);
            let prompt = Arc::new(Prompt::new(
                "",
                Conversation::new("hello").unwrap(),
                Vec::new(),
            ));

            let request = model
                .prepare_request(prompt, ModelRequestMode::Streaming)
                .unwrap();

            assert_eq!(request.payload()["reasoning"]["effort"], wire);
            assert_eq!(request.payload()["reasoning"]["summary"], "auto");
            assert_eq!(request.metadata().options()["reasoning"]["effort"], wire);
        }
    }

    #[test]
    fn completed_stream_emits_text_and_preserves_usage() {
        let reasoning = serde_json::json!({
            "id": "rs_1",
            "type": "reasoning",
            "encrypted_content": "opaque",
            "summary": [],
        });
        let item = serde_json::json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "Hello."}],
        });
        let delta = serde_json::json!({
            "type": "response.output_text.delta",
            "delta": "Hello."
        });
        let reasoning_done = serde_json::json!({
            "type": "response.output_item.done",
            "item": reasoning,
        });
        let message_done = serde_json::json!({
            "type": "response.output_item.done",
            "item": item.clone(),
        });
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {
                "output": [item.clone()],
                "usage": {"input_tokens": 12, "output_tokens": 3}
            }
        });
        let stream = format!(
            "data: {delta}\n\ndata: {reasoning_done}\n\ndata: {message_done}\n\ndata: {completed}\n\ndata: [DONE]\n\n"
        );
        let mut events = RecordingEvents::default();

        let output =
            read_responses_stream(stream.as_bytes(), &mut events, &CancellationToken::new())
                .unwrap();

        assert_eq!(output.message.content(), "Hello.");
        assert_eq!(output.usage.unwrap().input_tokens, 12);
        let artifact = output
            .provider_response
            .as_ref()
            .expect("response events should be retained");
        assert_eq!(artifact.provider(), "openai-codex-responses");
        assert_eq!(artifact.request_id(), None);
        let events_document = artifact.document().as_array().unwrap();
        assert_eq!(events_document.len(), 4);
        assert_eq!(events_document[3], completed);
        assert_eq!(
            events.0,
            vec![ModelEvent::AssistantTextDelta(String::from("Hello."))]
        );
        let state = output.message.provider_state().unwrap();
        assert_eq!(state.items().len(), 2);
        assert_eq!(state.items()[0]["encrypted_content"], "opaque");
        assert_eq!(state.items()[1], item);
    }

    #[test]
    fn model_uses_codex_auth_headers_and_responses_shape() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        write_login(
            &auth_path,
            &access_token(unix_timestamp() + 3_600, "account-123"),
            "refresh-secret",
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            write_response(&mut stream, "200 OK", &completed_stream("Ready."));
            request
        });
        let config = ChatGptCodexConfig::new(base_url, "test-model", auth_path).unwrap();
        let mut model = ChatGptCodexModel::new(config);
        let conversation = Conversation::new("hello").unwrap();
        let tool =
            ModelToolDefinition::new("read", "Read a file", serde_json::json!({"type": "object"}));
        let prompt = Arc::new(Prompt::new("system", conversation, vec![tool]));

        let mut events = RecordingEvents::default();
        let request = model
            .prepare_request(prompt, ModelRequestMode::Complete)
            .unwrap();
        assert_eq!(request.mode(), ModelRequestMode::Streaming);
        let output = model
            .generate(&request, &mut events, CancellationToken::new())
            .unwrap();
        let sent_request = server.join().unwrap();
        let (headers, body) = sent_request.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();

        assert_eq!(output.message.content(), "Ready.");
        let artifact = output
            .provider_response
            .as_ref()
            .expect("provider response should be retained");
        assert_eq!(artifact.request_id(), Some("request-codex-1"));
        assert!(headers.starts_with("POST /codex/responses HTTP/1.1"));
        assert!(headers.to_ascii_lowercase().contains("originator: ansi"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("chatgpt-account-id: account-123")
        );
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["input"][0]["content"][0]["text"], "hello");
        assert_eq!(body["tools"][0]["name"], "read");
    }

    #[test]
    fn cached_login_serves_repeated_generations_without_rereading() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let token = access_token(unix_timestamp() + 3_600, "account-123");
        write_login(&auth_path, &token, "refresh-secret");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let expected = token.clone();
        let server = thread::spawn(move || {
            let mut tokens = Vec::new();
            for _turn in 0..2 {
                let (mut stream, _address) = listener.accept().unwrap();
                let request = read_http_request(&mut stream);
                tokens.push(bearer_token(&request));
                write_response(&mut stream, "200 OK", &completed_stream("Ready."));
            }
            tokens
        });
        let config = ChatGptCodexConfig::new(base_url, "test-model", auth_path.clone()).unwrap();
        let mut model = ChatGptCodexModel::new(config);
        let prompt = Arc::new(Prompt::new(
            "",
            Conversation::new("hello").unwrap(),
            Vec::new(),
        ));
        let request = model
            .prepare_request(prompt, ModelRequestMode::Streaming)
            .unwrap();

        model
            .generate(
                &request,
                &mut RecordingEvents::default(),
                CancellationToken::new(),
            )
            .unwrap();
        std::fs::remove_file(&auth_path).unwrap();
        model
            .generate(
                &request,
                &mut RecordingEvents::default(),
                CancellationToken::new(),
            )
            .unwrap();

        assert_eq!(server.join().unwrap(), vec![expected.clone(), expected]);
    }

    #[test]
    fn unauthorized_response_retries_with_a_login_rotated_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let stale = access_token(unix_timestamp() + 3_600, "account-123");
        let rotated = access_token(unix_timestamp() + 7_200, "account-123");
        write_login(&auth_path, &stale, "refresh-secret");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let rewrite_path = auth_path.clone();
        let rewritten = rotated.clone();
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let first = bearer_token(&read_http_request(&mut stream));
            write_login(&rewrite_path, &rewritten, "refresh-secret");
            write_response(
                &mut stream,
                "401 Unauthorized",
                r#"{"error":{"message":"token expired"}}"#,
            );
            let (mut stream, _address) = listener.accept().unwrap();
            let second = bearer_token(&read_http_request(&mut stream));
            write_response(&mut stream, "200 OK", &completed_stream("Ready."));
            (first, second)
        });
        let config = ChatGptCodexConfig::new(base_url, "test-model", auth_path).unwrap();
        let mut model = ChatGptCodexModel::new(config);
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
                &mut RecordingEvents::default(),
                CancellationToken::new(),
            )
            .unwrap();

        assert_eq!(server.join().unwrap(), (stale, rotated));
        assert_eq!(output.message.content(), "Ready.");
    }

    #[test]
    fn unauthorized_response_stands_when_the_login_did_not_change() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        write_login(
            &auth_path,
            &access_token(unix_timestamp() + 3_600, "account-123"),
            "refresh-secret",
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let _request = read_http_request(&mut stream);
            write_response(
                &mut stream,
                "401 Unauthorized",
                r#"{"error":{"message":"token revoked"}}"#,
            );
        });
        let config = ChatGptCodexConfig::new(base_url, "test-model", auth_path).unwrap();
        let mut model = ChatGptCodexModel::new(config);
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
                &mut RecordingEvents::default(),
                CancellationToken::new(),
            )
            .unwrap_err();

        server.join().unwrap();
        assert_eq!(
            error,
            ModelError::HttpStatus {
                status: 401,
                request_id: Some("request-codex-1".to_owned()),
                message: "token revoked".to_owned(),
            }
        );
    }
}
