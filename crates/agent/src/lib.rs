//! Executes one resolved agent invocation through injected model and tool boundaries.

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
pub struct ReadmeDoctests;

mod capability;
mod control;
mod error;
mod hooks;
mod invocation;
mod model;
mod prompt;
mod result;
mod runner;
mod tools;
mod trace;

pub use ansi_executor::{
    BashLimits, BashTruncation, CommandOutput, CommandRunner, ShellContext, SystemCommandRunner,
};
pub use capability::{
    Capability, CapabilityExecutor, CapabilityFuture, CapabilityId, CapabilityInvocation,
    DeliverySemantics, DraftRecorder, IdSource,
};
pub use control::AgentProposal;
pub use error::{AgentError, AgentErrorKind, AgentRunAborted, AgentRunError};
pub use hooks::{
    CommandHooks, NoopCommandHooks, NoopPreFinishCheck, PRE_FINISH_REJECTED_EVENT,
    PreCommandDecision, PreFinishCheck, PreFinishDecision,
};
pub use invocation::{AgentInvocation, PromptEnvironment, RuntimeControls};
pub use model::{
    AbortReason, AbortSignal, AgentObserver, Clock, CodexCredentials, HttpModelGateway,
    HttpModelGatewayConfig, ModelGateway, ModelHttpEndpoint, ModelInput, ModelOutput, ModelRequest,
    ModelRetryPolicy, ModelStreamTimeout, ModelTransportTimeouts, Observation,
    codex_request_headers,
};
pub use prompt::TIMELINE_TAIL_LIMIT;
pub use prompt::{PromptBuild, PromptComponent, PromptInput, PromptTransform, build_prompt};
pub use result::{AgentRunResult, RunStopReason, StepName};
pub use runner::AgentRunner;
pub use tools::{ShellExecutor, WebSearchClient, WebSearchConfig, bash_capability, bounded_output};
pub use trace::{AddressedDerivation, AddressedObject, PromptTrace, TraceBatch};
