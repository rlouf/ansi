//! Pure lifecycle hook traits evaluated inside [`AgentRunner`](crate::AgentRunner)
//! and [`ShellExecutor`](crate::ShellExecutor).
//!
//! Hooks default to zero-overhead no-ops so invocations without authored
//! lifecycle scripts incur no extra work or protocol changes.

use std::path::Path;

use crate::executor::CommandOutput;

use crate::{AbortSignal, AgentError};

/// Journal event type emitted when a `pre-finish` hook rejects a proposed answer.
pub const PRE_FINISH_REJECTED_EVENT: &str = "ansi.agent.pre_finish_rejected";

/// Journal event type emitted when a steering event is injected mid-turn.
pub const SESSION_STEERED_EVENT: &str = "ansi.session.steered";

/// One steering event delivered to an active session between model steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteerMessage {
    /// Human- or model-readable content injected as a user message.
    pub content: String,
    /// Optional journal event ID of the triggering external/CLI event.
    pub event_id: Option<String>,
    /// Event type that produced this steer (for example `"session.message"`).
    pub event_type: String,
}

/// Optional inbox consulted between model steps to inject mid-turn steering
/// events into an active run.
pub trait SteerInbox: Send {
    /// Drains any pending steering messages for this session.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the inbox cannot be read.
    fn drain(&mut self) -> Result<Vec<SteerMessage>, AgentError>;
}

/// Decision returned by a [`PreFinishCheck`] before an agent turn completes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreFinishDecision {
    /// Accept the model's proposed answer and finish the run.
    Accept,
    /// Reject the proposed answer and feed `feedback` back into the model loop.
    Reject {
        /// Diagnostic output from the hook explaining what must be fixed.
        feedback: String,
    },
}

/// Optional gate evaluated when the model returns a final answer with no tool calls.
pub trait PreFinishCheck {
    /// Inspects `proposed_answer` before the run finishes.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the hook cannot be executed.
    fn check(
        &mut self,
        proposed_answer: &str,
        abort: &dyn AbortSignal,
    ) -> Result<PreFinishDecision, AgentError>;
}

/// Default no-op pre-finish check that always accepts.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopPreFinishCheck;

impl PreFinishCheck for NoopPreFinishCheck {
    fn check(
        &mut self,
        _proposed_answer: &str,
        _abort: &dyn AbortSignal,
    ) -> Result<PreFinishDecision, AgentError> {
        Ok(PreFinishDecision::Accept)
    }
}

/// Decision returned by [`CommandHooks::pre_command`] before executing Bash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreCommandDecision {
    /// Allow the command to run.
    Allow,
    /// Block execution and return `reason` to the model as a tool error.
    Block {
        /// Explanation surfaced to the model.
        reason: String,
    },
}

/// Optional lifecycle hooks around one shell command execution.
pub trait CommandHooks {
    /// Runs before `command` executes in `base_directory`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the hook itself fails to execute.
    fn pre_command(
        &mut self,
        command: &str,
        base_directory: &Path,
        abort: &dyn AbortSignal,
    ) -> Result<PreCommandDecision, AgentError> {
        let _ = (command, base_directory, abort);
        Ok(PreCommandDecision::Allow)
    }

    /// Runs after `command` finishes, optionally rewriting captured output
    /// before output truncation bounds are applied.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when the hook itself fails to execute.
    fn post_command(
        &mut self,
        command: &str,
        base_directory: &Path,
        output: &mut CommandOutput,
        abort: &dyn AbortSignal,
    ) -> Result<(), AgentError> {
        let _ = (command, base_directory, output, abort);
        Ok(())
    }
}

/// Default no-op command hooks.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopCommandHooks;

impl CommandHooks for NoopCommandHooks {}
