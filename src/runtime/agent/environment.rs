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
        cancellation: &crate::capability::CancellationToken,
    ) -> Result<crate::world::WorldExecution, WorldError>;

    /// Returns the retry contract the world assigns to one action.
    fn action_retry_policy(&self, action: &Action) -> Option<crate::effect::RetryPolicy>;

    /// Executes one custom capability invocation.
    fn execute_capability(&mut self, invocation: ToolInvocation) -> CapabilityOutcome {
        CapabilityOutcome::error(
            CapabilityErrorCode::UnknownCapability,
            format!("no provider owns {}", invocation.tool_id().as_str()),
        )
    }

    /// Returns the retry contract for one extension capability.
    fn capability_retry_policy(&self, _invocation: &ToolInvocation) -> crate::effect::RetryPolicy {
        crate::effect::RetryPolicy::Unsafe
    }
}
