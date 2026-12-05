//! Provider-neutral model values and injected runtime boundaries.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::capability::CapabilityId;
use crate::error::AgentError;

mod anthropic;
mod chat_completions;
mod http;
mod responses;
mod sse;

#[cfg(test)]
mod live_tests;

#[cfg(test)]
mod vector_tests;

pub(crate) use chat_completions::http_error_detail;
#[cfg(test)]
pub(crate) use chat_completions::{chat_completions_request, decode_chat_completions_stream};
pub(crate) use http::retry::{RetryableStreamError, classify_provider_error};
pub use http::{
    HttpModelGateway, HttpModelGatewayConfig, ModelHttpEndpoint, ModelRetryPolicy,
    ModelTransportTimeouts,
};
pub use responses::{CodexCredentials, codex_request_headers};
#[cfg(test)]
pub(crate) use responses::{decode_responses_stream, responses_request};
pub use sse::ModelStreamTimeout;
pub(crate) use sse::SseByteDecoder;
#[cfg(test)]
pub(crate) use sse::{model_stream_timeout, parse_sse_lines};

/// Identifies one supported model wire protocol.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum ModelApi {
    /// OpenAI-compatible Chat Completions streaming API (`chat-completions`).
    #[serde(rename = "chat-completions")]
    ChatCompletions,
    /// OpenAI Codex Responses streaming API (`codex-responses`).
    #[serde(rename = "codex-responses")]
    CodexResponses,
    /// Anthropic Messages streaming API (`anthropic-messages`).
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

impl ModelApi {
    /// Returns the canonical wire-protocol identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat-completions",
            Self::CodexResponses => "codex-responses",
            Self::AnthropicMessages => "anthropic-messages",
        }
    }
}

impl fmt::Display for ModelApi {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ModelApi {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "chat-completions" => Ok(Self::ChatCompletions),
            "codex-responses" => Ok(Self::CodexResponses),
            "anthropic-messages" => Ok(Self::AnthropicMessages),
            other => Err(format!("unsupported model API {other:?}")),
        }
    }
}

/// Provider-neutral token usage normalized across Chat Completions, Responses, and Anthropic.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NormalizedUsage {
    /// Total prompt/input tokens (including cached reads and cache creation).
    #[serde(default)]
    pub input_tokens: u64,
    /// Output/completion tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Total tokens (`input_tokens + output_tokens` when omitted by the provider).
    #[serde(default)]
    pub total_tokens: u64,
    /// Cached input tokens read from prompt cache.
    #[serde(default)]
    pub cached_input_tokens: u64,
    /// Cache creation input tokens (e.g. Anthropic prompt caching).
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    /// Reasoning tokens when reported separately by the provider.
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl NormalizedUsage {
    /// Extracts normalized token usage from any provider or journal usage JSON object.
    ///
    /// Returns `None` when the object contains none of the recognized token count fields.
    #[must_use]
    pub fn from_json(map: &Map<String, Value>) -> Option<Self> {
        let input = map
            .get("input_tokens")
            .or_else(|| map.get("prompt_tokens"))
            .and_then(Value::as_u64);
        let output = map
            .get("output_tokens")
            .or_else(|| map.get("completion_tokens"))
            .and_then(Value::as_u64);
        let total = map.get("total_tokens").and_then(Value::as_u64);
        let cached = map
            .get("cache_read_input_tokens")
            .or_else(|| map.get("cached_tokens"))
            .or_else(|| {
                map.get("input_tokens_details")
                    .and_then(Value::as_object)
                    .and_then(|details| details.get("cached_tokens"))
            })
            .or_else(|| {
                map.get("prompt_tokens_details")
                    .and_then(Value::as_object)
                    .and_then(|details| details.get("cached_tokens"))
            })
            .and_then(Value::as_u64);
        let cache_creation = map
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64);
        let reasoning = map
            .get("reasoning_tokens")
            .or_else(|| {
                map.get("output_tokens_details")
                    .and_then(Value::as_object)
                    .and_then(|details| details.get("reasoning_tokens"))
            })
            .or_else(|| {
                map.get("completion_tokens_details")
                    .and_then(Value::as_object)
                    .and_then(|details| details.get("reasoning_tokens"))
            })
            .and_then(Value::as_u64);

        if input.is_none()
            && output.is_none()
            && total.is_none()
            && cached.is_none()
            && cache_creation.is_none()
            && reasoning.is_none()
        {
            return None;
        }
        let input_tokens = input.unwrap_or(0);
        let output_tokens = output.unwrap_or(0);
        let total_tokens = total.unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
        Some(Self {
            input_tokens,
            output_tokens,
            total_tokens,
            cached_input_tokens: cached.unwrap_or(0),
            cache_creation_input_tokens: cache_creation.unwrap_or(0),
            reasoning_tokens: reasoning.unwrap_or(0),
        })
    }

    /// Serializes normalized usage into the canonical telemetry JSON object shape.
    #[must_use]
    pub fn to_wire_map(self) -> Map<String, Value> {
        let mut usage = Map::from_iter([
            ("prompt_tokens".to_owned(), json!(self.input_tokens)),
            ("completion_tokens".to_owned(), json!(self.output_tokens)),
            ("total_tokens".to_owned(), json!(self.total_tokens)),
        ]);
        if self.cache_creation_input_tokens > 0 {
            usage.insert(
                "cache_creation_input_tokens".to_owned(),
                json!(self.cache_creation_input_tokens),
            );
        }
        if self.cached_input_tokens > 0 {
            usage.insert(
                "cache_read_input_tokens".to_owned(),
                json!(self.cached_input_tokens),
            );
        }
        if self.reasoning_tokens > 0 {
            usage.insert("reasoning_tokens".to_owned(), json!(self.reasoning_tokens));
        }
        usage
    }
}

/// Carries a model-ready request without provider transport details.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ModelInput {
    /// Lists chat messages in their exact render order.
    pub messages: Vec<Map<String, Value>>,
    /// Lists model-facing function descriptors.
    pub tools: Vec<Value>,
    /// Carries the provider-neutral tool selection value.
    pub tool_choice: Value,
    /// Bounds completion output tokens.
    pub max_tokens: u64,
    /// Selects a model when the caller resolved one.
    pub selected_model: Option<String>,
    /// Associates provider state with a session.
    pub session_id: Option<String>,
    /// Carries the resolved reasoning option.
    pub thinking: Option<String>,
    /// Carries an optional sampling temperature override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
}

/// Carries provider selection metadata beside a normalized model input.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ModelRequest {
    /// Selects a provider protocol.
    pub api: Option<ModelApi>,
    /// Selects a provider model.
    pub model: Option<String>,
    /// Selects a provider endpoint.
    pub url: Option<String>,
    /// Carries a provider reasoning option.
    pub thinking: Option<String>,
    /// Associates provider state with a session.
    pub session_id: Option<String>,
}

/// Returns one normalized assistant message and its request telemetry.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ModelOutput {
    /// Carries assistant content, reasoning, and tool calls.
    pub message: Map<String, Value>,
    /// Carries normalized provider telemetry.
    pub telemetry: Map<String, Value>,
    /// Reports whether the provider emitted any text delta.
    #[serde(default)]
    pub streamed_content: bool,
}

/// Carries one decoded stream error together with optional transient retry metadata.
#[derive(Debug)]
pub(crate) struct StreamFrameError {
    pub error: AgentError,
    pub retryable: Option<RetryableStreamError>,
}

impl StreamFrameError {
    pub(crate) fn provider(
        error: AgentError,
        error_obj: Option<&Map<String, Value>>,
        envelope: &Map<String, Value>,
    ) -> Self {
        let retryable = error_obj.and_then(|obj| classify_provider_error(obj, envelope));
        Self { error, retryable }
    }
}

impl From<AgentError> for StreamFrameError {
    fn from(error: AgentError) -> Self {
        Self {
            error,
            retryable: None,
        }
    }
}

/// Carries one typed decoded model turn and its streamed observations.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DecodedModelTurn {
    /// Reconstructed assistant message object.
    pub message: Map<String, Value>,
    /// Normalized finish reason (`stop`, `tool_calls`, `length`, etc.).
    pub finish_reason: Option<String>,
    /// Normalized token usage, when reported by the provider.
    pub usage: Option<NormalizedUsage>,
    /// Provider-native stop reason (e.g. Anthropic `end_turn` / `tool_use`).
    pub stop_reason: Option<String>,
    /// Provider-reported model identifier.
    pub model: Option<String>,
    /// Provider-reported response/message identifier.
    pub id: Option<String>,
    /// Additional Chat Completions envelope metadata preserved for vector tests.
    pub extra_metadata: Map<String, Value>,
    /// Whether legacy vector format includes `"index": 0` on the single choice.
    pub include_choice_index: bool,
    /// Preserves visible deltas in arrival order.
    pub observations: Vec<Observation>,
}

impl DecodedModelTurn {
    pub(crate) fn into_model_output(self) -> Result<ModelOutput, AgentError> {
        match self.finish_reason.as_deref() {
            Some("stop" | "tool_calls") => {}
            Some(reason) => {
                return Err(AgentError::model(format!(
                    "model stream failed: completion ended with {reason}"
                )));
            }
            None => {
                return Err(AgentError::model(
                    "model stream failed: completion finish reason is missing",
                ));
            }
        }
        let mut telemetry = Map::new();
        if let Some(usage) = self.usage {
            telemetry.insert("usage".to_owned(), Value::Object(usage.to_wire_map()));
        }
        if let Some(stop_reason) = self.stop_reason {
            telemetry.insert("stop_reason".to_owned(), Value::String(stop_reason));
        }
        if let Some(model) = self.model {
            telemetry.insert("model".to_owned(), Value::String(model));
        }
        if let Some(id) = self.id {
            telemetry.insert("id".to_owned(), Value::String(id));
        }
        let streamed_content = self
            .observations
            .iter()
            .any(|observation| matches!(observation, Observation::TextDelta { .. }));
        Ok(ModelOutput {
            message: self.message,
            telemetry,
            streamed_content,
        })
    }

    #[cfg(test)]
    pub(crate) fn into_legacy_stream(self) -> DecodedModelStream {
        let mut choice = Map::new();
        if self.include_choice_index {
            choice.insert("index".to_owned(), json!(0));
        }
        choice.insert("message".to_owned(), Value::Object(self.message));
        choice.insert(
            "finish_reason".to_owned(),
            self.finish_reason.map(Value::String).unwrap_or(Value::Null),
        );
        let mut response = self.extra_metadata;
        if let Some(id) = self.id {
            response.insert("id".to_owned(), Value::String(id));
        }
        if let Some(model) = self.model {
            response.insert("model".to_owned(), Value::String(model));
        }
        if let Some(stop_reason) = self.stop_reason {
            response.insert("stop_reason".to_owned(), Value::String(stop_reason));
        }
        if let Some(usage) = self.usage {
            response.insert("usage".to_owned(), Value::Object(usage.to_wire_map()));
        }
        response.insert(
            "choices".to_owned(),
            Value::Array(vec![Value::Object(choice)]),
        );
        DecodedModelStream {
            response,
            observations: self.observations,
        }
    }
}

/// Legacy JSON-wrapped stream shape retained for Python parity vector tests.
#[cfg(test)]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct DecodedModelStream {
    /// Carries the provider response after all stream fragments are joined.
    pub response: Map<String, Value>,
    /// Preserves visible deltas in arrival order.
    pub observations: Vec<Observation>,
}

/// Reports transient output without turning it into a durable event proposal.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Observation {
    /// Carries one streamed answer fragment.
    TextDelta { text: String },
    /// Carries one streamed reasoning fragment.
    ReasoningDelta { text: String },
    /// Carries a transient run status.
    Status { status: String, text: String },
    /// Reports that one tool call was accepted and is about to run.
    ToolCallStarted {
        /// Names the tool as the model called it.
        name: String,
        /// Identifies the canonical capability the name resolved to, absent
        /// when the call named no known tool.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capability_id: Option<CapabilityId>,
        /// Carries the parsed arguments.
        input: Map<String, Value>,
    },
    /// Reports that one tool call returned.
    ToolCallFinished {
        /// Names the tool as the model called it.
        name: String,
        /// Identifies the canonical capability that ran, absent when the
        /// call was rejected before any capability ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capability_id: Option<CapabilityId>,
        /// Carries the tool's status word.
        status: String,
        /// Carries the tool's result object.
        result: Map<String, Value>,
    },
}

/// Receives transient observations while a run is active.
pub trait AgentObserver {
    /// Observes the assembled context before a model call starts.
    ///
    /// # Errors
    /// Returns an error when the observer cannot publish the context.
    fn context_prepared(
        &mut self,
        _prompt: &crate::PromptBuild,
        _invocation: &crate::AgentInvocation,
    ) -> Result<(), AgentError> {
        Ok(())
    }

    /// Records one transient observation.
    fn observe(&mut self, observation: Observation);
}

pub use crate::executor::{AbortReason, AbortSignal};

/// Supplies time without reading a process-global clock.
pub trait Clock {
    /// Returns the caller's current time in milliseconds.
    fn now_millis(&self) -> i64;
}

/// Generates one normalized model response.
pub trait ModelGateway {
    /// Starts one provider request and emits transient observations.
    fn generate<'a>(
        &'a mut self,
        input: &'a ModelInput,
        request: &'a ModelRequest,
        observer: &'a mut dyn AgentObserver,
        abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, AgentError>> + 'a>>;
}
