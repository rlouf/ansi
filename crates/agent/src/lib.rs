//! Executes one resolved agent invocation through injected model and tool boundaries.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod capability;
mod control;
mod error;
mod invocation;
mod model;
mod prompt;
mod result;
mod runner;
mod tools;
mod trace;

pub use ansi_executor::{CommandOutput, CommandRunner, ShellContext, SystemCommandRunner};
pub use capability::{
    Capability, CapabilityExecutor, CapabilityFuture, CapabilityId, CapabilityInvocation,
    DeliverySemantics, DraftRecorder, IdSource,
};
pub use control::AgentProposal;
pub use error::{AgentError, AgentErrorKind, AgentRunAborted, AgentRunError};
pub use invocation::{AgentInvocation, PromptEnvironment, RuntimeControls};
pub use model::{
    chat_completions_request, codex_request_headers, decode_chat_completions_stream,
    decode_responses_stream, http_error_detail, model_stream_timeout, parse_sse_lines,
    responses_request, AbortReason, AbortSignal, AgentObserver, Clock, CodexCredentials,
    DecodedModelStream, HttpModelGateway, HttpModelGatewayConfig, ModelGateway, ModelHttpEndpoint,
    ModelInput, ModelOutput, ModelRequest, ModelStreamTimeout, ModelTransportTimeouts, Observation,
    SseByteDecoder,
};
pub use prompt::{build_prompt, PromptBuild, PromptComponent, PromptInput, PromptTransform};
pub use prompt::TIMELINE_TAIL_LIMIT;
pub use result::{AgentRunResult, RunStopReason, StepName};
pub use runner::AgentRunner;
pub use tools::{bash_capability, bounded_output, ShellExecutor, WebSearchClient, WebSearchConfig};
pub use trace::{AddressedDerivation, AddressedObject, PromptTrace, TraceBatch};
