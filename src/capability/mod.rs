//! Programmatically registered extension capabilities and tool contracts.

mod api;
#[cfg(feature = "http")]
pub mod parallel;

pub use api::{
    CancellationToken, Capability, CapabilityErrorCode, CapabilityExecutor, CapabilityOutcome,
    CapabilityProvider, ProviderSetupError, SessionContext, ToolContract, ToolId, ToolInvocation,
};
