//! Conversation-only OpenAI-compatible model boundary.

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io::{self, BufRead, BufReader};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationMessage, ToolCall,
};

const DEFAULT_OPENAI_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_OPENAI_RESPONSE_LIMIT: u64 = 1_048_576;

/// Records provider-reported token usage for one generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// Stores the number of input tokens reported by the provider.
    pub input_tokens: u64,
    /// Stores the number of output tokens reported by the provider.
    pub output_tokens: u64,
}

/// Records model-request wall time measured by the adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTiming {
    /// Stores elapsed request time in milliseconds.
    pub wall_time_millis: u64,
}

/// Reports invalid configuration before an HTTP request can begin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelConfigError {
    /// Reports a base URL that cannot identify an HTTP or HTTPS server.
    InvalidBaseUrl {
        /// Stores the rejected value for diagnostics.
        value: String,
    },
    /// Reports a missing model identifier.
    EmptyModel,
    /// Reports a bearer token that cannot safely become an HTTP header.
    InvalidBearerToken,
}

impl fmt::Display for ModelConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBaseUrl { value } => {
                write!(formatter, "invalid OpenAI-compatible base URL: {value}")
            }
            Self::EmptyModel => formatter.write_str("model identifier cannot be empty"),
            Self::InvalidBearerToken => formatter.write_str("invalid bearer token"),
        }
    }
}

impl Error for ModelConfigError {}

/// Holds an optional bearer credential without exposing it through `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(String);

impl BearerToken {
    /// Validates one token before it enters an authorization header.
    ///
    /// # Errors
    ///
    /// Returns [`ModelConfigError::InvalidBearerToken`] for empty tokens or
    /// tokens containing whitespace or control characters.
    pub fn new(value: impl Into<String>) -> Result<Self, ModelConfigError> {
        let value = value.into();
        if value.is_empty() || value.chars().any(char::is_whitespace) {
            return Err(ModelConfigError::InvalidBearerToken);
        }
        Ok(Self(value))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BearerToken([REDACTED])")
    }
}

/// Selects how much reasoning work a compatible model should perform.
///
/// Individual models may support only a subset of these provider-defined
/// values. Leaving the setting unset preserves the provider's model default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Requests no reasoning work on models that support it.
    None,
    /// Requests the smallest nonzero reasoning budget.
    Minimal,
    /// Requests a low reasoning budget.
    Low,
    /// Requests a medium reasoning budget.
    Medium,
    /// Requests a high reasoning budget.
    High,
    /// Requests the highest reasoning budget on models that support it.
    Xhigh,
}

impl ReasoningEffort {
    /// Returns the provider-visible request value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
        }
    }
}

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
        let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let uri = endpoint.parse::<ureq::http::Uri>().map_err(|_error| {
            ModelConfigError::InvalidBaseUrl {
                value: base_url.clone(),
            }
        })?;
        let valid_scheme = matches!(uri.scheme_str(), Some("http" | "https"));
        if !valid_scheme || uri.authority().is_none() || base_url.contains(['?', '#']) {
            return Err(ModelConfigError::InvalidBaseUrl { value: base_url });
        }
        Ok(Self {
            endpoint,
            model,
            bearer_token: None,
            reasoning_effort: None,
            timeout: DEFAULT_OPENAI_TIMEOUT,
            response_body_limit: DEFAULT_OPENAI_RESPONSE_LIMIT,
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

    /// Replaces the complete request deadline.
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

/// Reports failures while requesting one assistant conversation turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    /// Reports a request or response transport failure.
    Transport {
        /// Stores provider-library diagnostics.
        message: String,
    },
    /// Reports a non-success HTTP response with bounded detail.
    HttpStatus {
        /// Stores the returned HTTP status code.
        status: u16,
        /// Stores a provider request identifier when returned.
        request_id: Option<String>,
        /// Stores bounded provider error detail.
        message: String,
    },
    /// Reports a response body larger than the configured bound.
    ResponseTooLarge {
        /// Stores the configured maximum body size.
        limit: u64,
    },
    /// Reports provider JSON that does not match the compatible response shape.
    MalformedResponse {
        /// Stores deserialization diagnostics.
        message: String,
    },
    /// Reports a valid response document with invalid assistant semantics.
    InvalidResponse {
        /// Describes the violated response invariant.
        message: String,
    },
    /// Reports cooperative cancellation requested by the caller.
    Cancelled,
}

impl fmt::Display for ModelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport { message } => write!(formatter, "model transport failed: {message}"),
            Self::HttpStatus {
                status,
                request_id,
                message,
            } => {
                write!(formatter, "model endpoint returned HTTP {status}")?;
                if let Some(request_id) = request_id {
                    write!(formatter, " ({request_id})")?;
                }
                write!(formatter, ": {message}")
            }
            Self::ResponseTooLarge { limit } => {
                write!(formatter, "model response exceeded {limit} bytes")
            }
            Self::MalformedResponse { message } => {
                write!(formatter, "malformed model response: {message}")
            }
            Self::InvalidResponse { message } => {
                write!(formatter, "invalid model response: {message}")
            }
            Self::Cancelled => formatter.write_str("model generation was cancelled"),
        }
    }
}

impl Error for ModelError {}

/// Describes one provider-visible function tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelToolDefinition {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

impl ModelToolDefinition {
    /// Creates one function definition from its JSON Schema parameters.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }

    /// Returns the provider-visible function name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the provider-visible function description.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Returns the JSON Schema for the function arguments.
    #[must_use]
    pub const fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }
}

/// Preserves one complete assistant turn and its provider metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationModelOutput {
    /// Stores assistant text and provider-native calls.
    pub message: AssistantMessage,
    /// Stores provider usage when available.
    pub usage: Option<ModelUsage>,
    /// Stores provider timing when available.
    pub timing: Option<ModelTiming>,
}

/// Identifies how one provider request is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRequestMode {
    /// Requests one complete response without incremental delivery.
    Complete,
    /// Requests incremental provider events.
    Streaming,
}

/// Stores provider-owned options that affect one exact model request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequestMetadata {
    provider: String,
    model: String,
    options: serde_json::Value,
}

impl ModelRequestMetadata {
    /// Creates exact provider request metadata.
    #[must_use]
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        options: serde_json::Value,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            options,
        }
    }

    /// Returns the stable provider adapter identity.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the exact model identifier.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns provider-owned request options that affect the wire request.
    #[must_use]
    pub const fn options(&self) -> &serde_json::Value {
        &self.options
    }
}

impl Default for ModelRequestMetadata {
    fn default() -> Self {
        Self::new("custom", "unknown", serde_json::json!({}))
    }
}

/// Represents incremental output produced while generating one assistant turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelEvent {
    /// Contains one assistant-text fragment in provider order.
    AssistantTextDelta(String),
}

/// Receives incremental model output.
pub trait ModelEventSink {
    /// Handles one incremental model event before generation completes.
    fn emit(&mut self, event: ModelEvent);
}

/// A shareable cooperative cancellation signal for one generation.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    /// Creates an unset cancellation token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing atomic cancellation flag.
    #[must_use]
    pub fn from_flag(cancelled: Arc<AtomicBool>) -> Self {
        Self { cancelled }
    }

    /// Requests cancellation for every clone of this token.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Future returned by one asynchronous model generation.
pub type ModelGeneration<'a> =
    Pin<Box<dyn Future<Output = Result<ConversationModelOutput, ModelError>> + 'a>>;

/// Ignores incremental model events for blocking callers that only need the result.
pub struct DiscardModelEvents;

impl ModelEventSink for DiscardModelEvents {
    fn emit(&mut self, _event: ModelEvent) {}
}

/// Generates assistant events and one completed turn from a conversation.
pub trait ConversationModel: Send {
    /// Returns provider-owned metadata for one exact request mode.
    fn request_metadata(&self, mode: ModelRequestMode) -> ModelRequestMetadata {
        ModelRequestMetadata::new("custom", "unknown", serde_json::json!({"mode": mode}))
    }

    /// Asynchronously produces one assistant message and optional text deltas.
    ///
    /// # Errors
    ///
    /// Returns a model error for transport failures or invalid output. A failed
    /// call must not mutate the borrowed conversation.
    fn generate<'a>(
        &'a mut self,
        system_prompt: &'a str,
        conversation: &'a Conversation,
        tools: &'a [ModelToolDefinition],
        mode: ModelRequestMode,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a>;

    /// Runs the single asynchronous generation interface to completion.
    ///
    /// # Errors
    ///
    /// Returns the same provider, protocol, or cancellation error as
    /// [`ConversationModel::generate`].
    fn generate_blocking(
        &mut self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
        mode: ModelRequestMode,
        events: &mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> Result<ConversationModelOutput, ModelError> {
        futures_lite::future::block_on(self.generate(
            system_prompt,
            conversation,
            tools,
            mode,
            events,
            cancellation,
        ))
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
        let http_config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(config.timeout))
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
            "stream": false,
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

    fn streaming_request(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<serde_json::Value, ModelError> {
        let mut request = self.request(system_prompt, conversation, tools)?;
        request
            .as_object_mut()
            .expect("the request root must remain an object")
            .insert("stream".to_owned(), serde_json::Value::Bool(true));
        Ok(request)
    }

    fn send(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<ConversationModelOutput, ModelError> {
        let body = self.request(system_prompt, conversation, tools)?;
        let started = Instant::now();
        let mut request = self
            .agent
            .post(&self.config.endpoint)
            .header("accept", "application/json");
        if let Some(token) = &self.config.bearer_token {
            request = request.header("authorization", format!("Bearer {}", token.as_str()));
        }
        let mut response = request
            .send_json(&body)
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
        let response: OpenAiChatResponse =
            serde_json::from_str(&response_body).map_err(|error| {
                ModelError::MalformedResponse {
                    message: error.to_string(),
                }
            })?;
        let (message, usage) = one_openai_message(response)?;
        let millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        Ok(ConversationModelOutput {
            message,
            usage,
            timing: Some(ModelTiming {
                wall_time_millis: millis,
            }),
        })
    }

    fn send_streaming(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ConversationModelOutput, ModelError> {
        let body = self.streaming_request(system_prompt, conversation, tools)?;
        let started = Instant::now();
        let mut request = self
            .agent
            .post(&self.config.endpoint)
            .header("accept", "text/event-stream");
        if let Some(token) = &self.config.bearer_token {
            request = request.header("authorization", format!("Bearer {}", token.as_str()));
        }
        let mut response = request
            .send_json(&body)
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
    fn request_metadata(&self, mode: ModelRequestMode) -> ModelRequestMetadata {
        ModelRequestMetadata::new(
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
        )
    }

    fn generate<'a>(
        &'a mut self,
        system_prompt: &'a str,
        conversation: &'a Conversation,
        tools: &'a [ModelToolDefinition],
        mode: ModelRequestMode,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let output = match mode {
                ModelRequestMode::Complete => self.send(system_prompt, conversation, tools),
                ModelRequestMode::Streaming => {
                    self.send_streaming(system_prompt, conversation, tools, events, &cancellation)
                }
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
) -> Result<ConversationModelOutput, ModelError> {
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
    let chunk: OpenAiChatChunk =
        serde_json::from_str(data).map_err(|error| ModelError::MalformedResponse {
            message: error.to_string(),
        })?;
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

fn finish_openai_stream(
    accumulator: OpenAiStreamAccumulator,
) -> Result<ConversationModelOutput, ModelError> {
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
    Ok(ConversationModelOutput {
        message,
        usage,
        timing: None,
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
    fn request_metadata_distinguishes_streaming_and_reasoning_options() {
        let config = OpenAiChatCompletionsConfig::new("http://localhost/v1", "model")
            .unwrap()
            .with_reasoning_effort(ReasoningEffort::High);
        let model = OpenAiChatCompletionsModel::new(config);
        let complete = model.request_metadata(ModelRequestMode::Complete);
        let streaming = model.request_metadata(ModelRequestMode::Streaming);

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
            .request("You are a coding agent.", &conversation, &tools)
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

        let request = model.request("", &conversation, &[]).unwrap();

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
