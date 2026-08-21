//! Programmatically registered extension capabilities and tool contracts.

mod api;
pub mod builtin;

pub use api::{
    Capability, CapabilityErrorCode, CapabilityExecutor, CapabilityId, CapabilityInvocation,
    CapabilityOutcome, CapabilityProvider, ProviderSetupError, SessionContext, ToolContract,
};
