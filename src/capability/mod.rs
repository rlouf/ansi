//! Programmatically registered capability contracts and execution interfaces.

mod api;
pub mod builtin;

pub use api::{
    Capability, CapabilityContract, CapabilityErrorCode, CapabilityExecutor, CapabilityId,
    CapabilityInvocation, CapabilityOutcome, CapabilityProvider, CapabilitySetupError,
    SessionContext,
};
