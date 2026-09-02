//! Defines the provider-neutral generation protocol and shared request metadata.

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::capability::CancellationToken;
use crate::provider::conversation::{AssistantMessage, Conversation};
use ansi_substrate::{Domain, canonical_json, derive_value};

#[cfg(feature = "http")]
pub mod openai;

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
                write!(formatter, "invalid model base URL: {value}")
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

    /// Returns the stable lowercase name used on the command line and in options.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("BearerToken([REDACTED])")
    }
}

/// Selects how much reasoning work a model should perform, on ansi's scale.
///
/// The variants are ansi's vocabulary, not any provider's: each adapter maps
/// them to its own wire values and may collapse or reject levels its provider
/// does not offer. Leaving the setting unset preserves the provider's model
/// default. The enum deliberately has no serialization so a neutral name can
/// never leak onto the wire by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "terminal", derive(clap::ValueEnum))]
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
    /// Reports a request or response document with a number outside the
    /// canonical range, which cannot be content-addressed and is never retried.
    NonCanonicalDocument {
        /// Names the document and the offending number.
        message: String,
    },
    /// Reports a local misconfiguration that no retry can fix.
    ///
    /// Missing credentials, an unusable endpoint, or an invalid option belong
    /// here so the runtime fails once instead of retrying a certain failure.
    Configuration {
        /// Describes the misconfiguration and how to fix it.
        message: String,
    },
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
            Self::Configuration { message } => formatter.write_str(message),
            Self::NonCanonicalDocument { message } => {
                write!(formatter, "document cannot be content-addressed: {message}")
            }
        }
    }
}

impl ModelError {
    /// Reports whether the same request may be retried without changing it.
    ///
    /// Transport interruptions, malformed provider output, and overload or
    /// throttling statuses are transient. Oversized responses, client-side
    /// rejections, and cancellation are not.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport { message: _ }
            | Self::MalformedResponse { message: _ }
            | Self::InvalidResponse { message: _ } => true,
            Self::HttpStatus {
                status,
                request_id: _,
                message: _,
            } => {
                *status == 408
                    || *status == 409
                    || *status == 425
                    || *status == 429
                    || (500..=599).contains(status)
            }
            Self::ResponseTooLarge { limit: _ } => false,
            Self::Cancelled => false,
            Self::Configuration { message: _ } => false,
            Self::NonCanonicalDocument { message: _ } => false,
        }
    }
}

impl Error for ModelError {}
/// Holds one exact provider-neutral model input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prompt {
    system_prompt: String,
    conversation: Conversation,
    tools: Vec<ModelToolDefinition>,
}

impl Prompt {
    /// Creates a prompt from its exact provider-neutral components.
    #[must_use]
    pub fn new(
        system_prompt: impl Into<String>,
        conversation: Conversation,
        tools: Vec<ModelToolDefinition>,
    ) -> Self {
        Self {
            system_prompt: system_prompt.into(),
            conversation,
            tools,
        }
    }

    /// Returns the complete system instruction.
    #[must_use]
    pub fn system_prompt(&self) -> &str {
        &self.system_prompt
    }

    /// Returns the exact model-visible conversation.
    #[must_use]
    pub const fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Returns the ordered provider-visible tool definitions.
    #[must_use]
    pub fn tools(&self) -> &[ModelToolDefinition] {
        &self.tools
    }

    /// Estimates serialized input size using four characters per token.
    #[must_use]
    pub fn estimated_tokens(&self) -> usize {
        PromptSizeEstimate::new(self).total_tokens()
    }
}

pub(crate) struct PromptSizeEstimate {
    pub(crate) fixed_chars: usize,
    pub(crate) message_chars: Vec<usize>,
    pub(crate) total_message_chars: usize,
}

impl PromptSizeEstimate {
    pub(crate) fn new(prompt: &Prompt) -> Self {
        let tool_chars =
            serde_json::to_string(&prompt.tools).map_or(0, |serialized| serialized.chars().count());
        let fixed_chars = prompt
            .system_prompt
            .chars()
            .count()
            .saturating_add(tool_chars);
        let mut message_chars = Vec::with_capacity(prompt.conversation.messages().len());
        let mut total_message_chars = 0usize;
        for message in prompt.conversation.messages() {
            let chars =
                serde_json::to_string(message).map_or(0, |serialized| serialized.chars().count());
            total_message_chars = total_message_chars.saturating_add(chars);
            message_chars.push(chars);
        }
        Self {
            fixed_chars,
            message_chars,
            total_message_chars,
        }
    }

    pub(crate) fn total_tokens(&self) -> usize {
        self.tokens_for(self.message_chars.len(), self.total_message_chars)
    }

    pub(crate) fn tokens_for(&self, message_count: usize, message_chars: usize) -> usize {
        let array_chars = message_chars
            .saturating_add(message_count.saturating_sub(1))
            .saturating_add(2);
        self.fixed_chars.saturating_add(array_chars).div_ceil(4)
    }
}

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

impl ModelOutput {
    /// Creates a plain assistant reply with no usage, timing, or provider artifact.
    #[must_use]
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            message: AssistantMessage::text(content),
            usage: None,
            timing: None,
            provider_response: None,
        }
    }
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
    ///
    /// The document becomes part of the output's content identity, so it is
    /// checked once here against the canonical number range; a provider that
    /// returns an integer wider than 64 bits is rejected with a clear error
    /// instead of failing deep inside the journal.
    ///
    /// # Errors
    ///
    /// Returns [`ModelError::NonCanonicalDocument`] when the document carries
    /// a number outside the canonical integer or finite binary64 range.
    pub fn new(
        provider: impl Into<String>,
        document: serde_json::Value,
        request_id: Option<String>,
    ) -> Result<Self, ModelError> {
        canonical_json(&document).map_err(|error| ModelError::NonCanonicalDocument {
            message: format!("provider response: {error}"),
        })?;
        Ok(Self {
            provider: provider.into(),
            document,
            request_id,
        })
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

    #[cfg(feature = "http")]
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
    ///
    /// # Errors
    ///
    /// Returns [`ModelError::NonCanonicalDocument`] when the payload carries a
    /// number outside the canonical range, since the payload hash is part of
    /// the attempt's identity.
    pub fn new(
        metadata: ModelRequestMetadata,
        mode: ModelRequestMode,
        prompt: impl Into<Arc<Prompt>>,
        payload: serde_json::Value,
    ) -> Result<Self, ModelError> {
        let payload_hash = provider_payload_hash(&payload)?;
        Ok(Self {
            metadata,
            mode,
            prompt: prompt.into(),
            payload,
            payload_hash,
        })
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
        provider_payload_hash(&self.payload).is_ok_and(|hash| hash == self.payload_hash)
    }
}

fn provider_payload_hash(payload: &serde_json::Value) -> Result<String, ModelError> {
    let hash = derive_value(Domain::ProviderPayload, payload).map_err(|error| {
        ModelError::NonCanonicalDocument {
            message: format!("request payload: {error}"),
        }
    })?;
    Ok(hash.to_string())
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
    /// request records the delivery mode the provider will actually use. The
    /// request payload is opaque to the runtime: it is hashed, journaled, and
    /// shown by `/request`, never interpreted, so an adapter may use any shape.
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

    /// Produces one assistant message, emitting text deltas as they arrive.
    ///
    /// Generation blocks the calling thread. The runtime drives the agent from
    /// a worker thread, and `cancellation` is the cooperative way to stop a
    /// long request early.
    ///
    /// # Errors
    ///
    /// Returns a model error for transport failures or invalid output. A failed
    /// attempt must not mutate the borrowed conversation.
    fn generate(
        &mut self,
        request: &ModelRequest,
        events: &mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> Result<ModelOutput, ModelError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_hash_ignores_json_key_insertion_order() {
        let mut forward = serde_json::Map::new();
        forward.insert("model".to_owned(), serde_json::json!("m"));
        forward.insert("messages".to_owned(), serde_json::json!([{"role": "user"}]));
        let mut backward = serde_json::Map::new();
        backward.insert("messages".to_owned(), serde_json::json!([{"role": "user"}]));
        backward.insert("model".to_owned(), serde_json::json!("m"));
        let prompt = Arc::new(Prompt::new(
            "",
            Conversation::new("hello").unwrap(),
            Vec::new(),
        ));

        let forward = ModelRequest::new(
            ModelRequestMetadata::default(),
            ModelRequestMode::Complete,
            Arc::clone(&prompt),
            serde_json::Value::Object(forward),
        )
        .unwrap();
        let backward = ModelRequest::new(
            ModelRequestMetadata::default(),
            ModelRequestMode::Complete,
            prompt,
            serde_json::Value::Object(backward),
        )
        .unwrap();

        assert_eq!(forward.payload_hash(), backward.payload_hash());
        assert!(forward.has_valid_payload_hash());
    }
}
