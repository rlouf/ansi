//! Programmatically registered capability definitions and execution interfaces.

mod api;
pub mod builtin;

pub use api::{
    Capability, CapabilityDefinition, CapabilityErrorCode, CapabilityExecutor, CapabilityId,
    CapabilityInvocation, CapabilityOutcome, CapabilityProvider, CapabilitySetupError,
    SessionContext,
};
