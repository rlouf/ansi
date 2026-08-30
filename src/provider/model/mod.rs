//! Defines the provider-neutral generation protocol and shared request metadata.

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::provider::conversation::AssistantMessage;
use crate::runtime::context::Prompt;

mod openai;

pub use openai::OpenAiChatCompletionsModel;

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

/// Preserves one provider result before runtime acceptance and correlation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOutput {
    /// Stores assistant text and provider-native calls.
    pub message: AssistantMessage,
    /// Stores provider usage when available.
    pub usage: Option<ModelUsage>,
    /// Stores provider timing when available.
    pub timing: Option<ModelTiming>,
    /// Stores the successful provider response document when available.
    pub provider_response: Option<ProviderResponseArtifact>,
}

/// Preserves one parsed successful provider response and request identity.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResponseArtifact {
    provider: String,
    document: serde_json::Value,
    request_id: Option<String>,
}

impl ProviderResponseArtifact {
    /// Creates an exact semantic response artifact.
    #[must_use]
    pub fn new(
        provider: impl Into<String>,
        document: serde_json::Value,
        request_id: Option<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            document,
            request_id,
        }
    }

    /// Returns the stable provider adapter identity.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the parsed successful response document.
    #[must_use]
    pub const fn document(&self) -> &serde_json::Value {
        &self.document
    }

    /// Returns the provider request identifier when one was supplied.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    pub(crate) fn set_request_id(&mut self, request_id: Option<String>) {
        self.request_id = request_id;
    }
}

impl fmt::Debug for ProviderResponseArtifact {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderResponseArtifact")
            .field("provider", &self.provider)
            .field("document", &"[REDACTED]")
            .field("request_id", &self.request_id)
            .finish()
    }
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

const PROVIDER_PAYLOAD_DOMAIN: &str = "ansi 2026-08 provider request payload";

/// Holds one exact model request prepared before dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequest {
    metadata: ModelRequestMetadata,
    mode: ModelRequestMode,
    prompt: Arc<Prompt>,
    payload: serde_json::Value,
    payload_hash: String,
}

impl ModelRequest {
    /// Creates a request from its provider-neutral inputs and exact wire payload.
    #[must_use]
    pub fn new(
        metadata: ModelRequestMetadata,
        mode: ModelRequestMode,
        prompt: impl Into<Arc<Prompt>>,
        payload: serde_json::Value,
    ) -> Self {
        let payload_hash = provider_payload_hash(&payload);
        Self {
            metadata,
            mode,
            prompt: prompt.into(),
            payload,
            payload_hash,
        }
    }

    /// Returns provider and model metadata for this request.
    #[must_use]
    pub const fn metadata(&self) -> &ModelRequestMetadata {
        &self.metadata
    }

    /// Returns how the request is delivered.
    #[must_use]
    pub const fn mode(&self) -> ModelRequestMode {
        self.mode
    }

    /// Returns the exact provider-neutral prompt supplied to the adapter.
    #[must_use]
    pub fn prompt(&self) -> &Prompt {
        &self.prompt
    }

    /// Returns the exact JSON payload dispatched by the adapter.
    #[must_use]
    pub const fn payload(&self) -> &serde_json::Value {
        &self.payload
    }

    /// Returns the domain-separated BLAKE3 hash of the serialized payload.
    #[must_use]
    pub fn payload_hash(&self) -> &str {
        &self.payload_hash
    }

    /// Returns whether the stored payload hash matches the exact JSON payload.
    #[must_use]
    pub fn has_valid_payload_hash(&self) -> bool {
        self.payload_hash == provider_payload_hash(&self.payload)
    }
}

fn provider_payload_hash(payload: &serde_json::Value) -> String {
    let payload = payload.to_string();
    let mut hasher = blake3::Hasher::new_derive_key(PROVIDER_PAYLOAD_DOMAIN);
    hasher.update(payload.as_bytes());
    format!("b3:{}", hasher.finalize().to_hex())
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
pub type ModelGeneration<'a> = Pin<Box<dyn Future<Output = Result<ModelOutput, ModelError>> + 'a>>;

/// Ignores incremental model events for blocking callers that only need the result.
pub struct DiscardModelEvents;

impl ModelEventSink for DiscardModelEvents {
    fn emit(&mut self, _event: ModelEvent) {}
}

/// Generates assistant events and one completed turn from a conversation.
pub trait ConversationModel: Send {
    /// Prepares one exact provider request without dispatching it.
    ///
    /// `preferred_mode` describes the caller's preferred delivery. The returned
    /// request records the delivery mode the provider will actually use.
    ///
    /// # Errors
    ///
    /// Returns a model error when the settled conversation cannot be encoded
    /// for this provider.
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        preferred_mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError>;

    /// Asynchronously produces one assistant message and optional text deltas.
    ///
    /// # Errors
    ///
    /// Returns a model error for transport failures or invalid output. A failed
    /// attempt must not mutate the borrowed conversation.
    fn generate<'a>(
        &'a mut self,
        request: &'a ModelRequest,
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
        request: &ModelRequest,
        events: &mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        futures_lite::future::block_on(self.generate(request, events, cancellation))
    }
}
