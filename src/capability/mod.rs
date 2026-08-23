//! Programmatically registered extension capabilities and tool contracts.

mod api;
pub mod builtin;
pub mod parallel;

pub use api::{
    Capability, CapabilityErrorCode, CapabilityExecutor, CapabilityId, CapabilityInvocation,
    CapabilityOutcome, CapabilityProvider, ProviderSetupError, SessionContext, ToolContract,
};
