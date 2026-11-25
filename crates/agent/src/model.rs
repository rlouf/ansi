//! Provider-neutral model values and injected runtime boundaries.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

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
    pub api: Option<String>,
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

/// Carries one reconstructed provider response and its transient deltas.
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

pub use ansi_executor::{AbortReason, AbortSignal};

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
