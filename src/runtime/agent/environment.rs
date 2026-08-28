//! Defines the effectful semantic-world and capability boundary.

use super::*;

/// Combined semantic-world and capability environment used by the agent.
pub trait AgentEnvironment: Send {
    /// Invalidates cached world state after an uncontrolled external effect.
    fn invalidate_world(&mut self) {}

    /// Observes the authoritative ambient workspace.
    fn observe_world(
        &mut self,
    ) -> Result<crate::semantic::observation::WorkspaceObserved, WorldError>;

    /// Executes one canonical semantic action, stopping early once `cancellation` is set.
    fn execute_action(
        &mut self,
        action: Action,
        cancellation: &crate::provider::model::CancellationToken,
    ) -> Result<crate::semantic::observation::Observation, WorldError>;

    /// Executes one custom capability invocation.
    fn execute_capability(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        CapabilityOutcome::error(
            CapabilityErrorCode::UnknownCapability,
            format!("no provider owns {}", invocation.capability_id().as_str()),
        )
    }

    /// Returns the retry contract for one extension capability.
    fn capability_retry_policy(
        &self,
        _invocation: &CapabilityInvocation,
    ) -> crate::effect::RetryPolicy {
        crate::effect::RetryPolicy::Unsafe
    }
}

impl AgentEnvironment for FilesystemWorld {
    fn invalidate_world(&mut self) {
        World::invalidate(self);
    }

    fn observe_world(
        &mut self,
    ) -> Result<crate::semantic::observation::WorkspaceObserved, WorldError> {
        World::observe(self)
    }

    fn execute_action(
        &mut self,
        action: Action,
        cancellation: &crate::provider::model::CancellationToken,
    ) -> Result<crate::semantic::observation::Observation, WorldError> {
        World::execute(self, action, cancellation)
    }
}
