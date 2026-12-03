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
    PreCommandDecision, PreFinishCheck, PreFinishDecision, SESSION_STEERED_EVENT, SteerInbox,
    SteerMessage,
};
pub use invocation::{AgentInvocation, PromptEnvironment, RuntimeControls};
pub use model::{
    AbortReason, AbortSignal, AgentObserver, Clock, CodexCredentials, HttpModelGateway,
    HttpModelGatewayConfig, ModelGateway, ModelHttpEndpoint, ModelInput, ModelOutput, ModelRequest,
    ModelRetryPolicy, ModelStreamTimeout, ModelTransportTimeouts, Observation,
    codex_request_headers,
};
pub use prompt::{
    AGENT_COMPACTION_PRODUCER, ContextCompaction, ContextErrorKind, ContextPin, ContextState,
    ContextStateProvider, ContextValidationError, HarnessPinInfo, MAX_COMPACTION_SUMMARY_BYTES,
    MAX_PIN_REASON_CHARS, PreparedCompaction, PromptBuild, PromptComponent, PromptInput,
    PromptTransform, TIMELINE_TAIL_LIMIT, build_prompt, component_match_key,
    estimated_component_tokens, harness_pin_info, is_harness_pinned, matching_agent_pin,
    prepare_compaction, resolve_pinned_object_ids, validate_b3_object_id, validate_pin,
    validate_restore, validate_unpin,
};
pub use result::{AgentRunResult, RunStopReason, StepName};
pub use runner::AgentRunner;
pub use tools::{
    ShellExecutor, WebSearchClient, WebSearchConfig, bash_capability,
    bash_capability_with_max_timeout, bounded_output,
};
pub use trace::{AddressedDerivation, AddressedObject, PromptTrace, TraceBatch};
