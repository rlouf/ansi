//! Programmatically registered extension capabilities and tool contracts.

mod api;
pub mod parallel;

pub use api::{
    CancellationToken, Capability, CapabilityErrorCode, CapabilityExecutor, CapabilityOutcome,
    CapabilityProvider, ProviderSetupError, SessionContext, ToolContract, ToolId, ToolInvocation,
};
