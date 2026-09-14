//! Defines the boundary between a user interface and whatever runs its sessions.
//!
//! A user interface submits requests and renders events; it never needs to
//! know whether the session runs in this process or behind a socket. This
//! trait is that boundary, so a second host can replace the first one without
//! the interface noticing.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::{InterpreterError, InterpreterEvent, InterpreterOutcome, InterpreterRequest};

/// Bounds the model calls one submission may use.
///
/// Reaching a limited budget ends the submission; the turn is still recorded
/// and the session awaits the next message.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StepBudget {
    /// Allows the agent to continue until it finishes or is cancelled.
    #[default]
    Unlimited,
    /// Stops the agent after the specified number of model calls.
    Limited(NonZeroUsize),
}

/// Runs one interactive session on behalf of a user interface.
pub trait SessionHost {
    /// Runs one request, emitting events as they happen.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the request cannot be carried out; a
    /// turn the model fails is reported through events, not this error.
    fn submit(
        &mut self,
        request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError>;

    /// Asks the in-flight request to stop at the next safe point.
    fn cancel(&mut self);

    /// Returns the flag a signal handler may set to cancel the in-flight request.
    fn cancellation_flag(&self) -> Arc<AtomicBool>;

    /// Returns the flag that ends observation when the frontend disconnects.
    fn disconnection_flag(&self) -> Arc<AtomicBool> {
        self.cancellation_flag()
    }

    /// Lists the skills the session may activate, for completion and help.
    fn skill_names(&self) -> Vec<String>;

    /// Returns the number the next submission will receive.
    fn next_turn(&self) -> u64;

    /// Returns the active session's durable identifier.
    fn session_name(&self) -> &str;

    /// Returns the active session's human-facing name.
    fn session_display_name(&self) -> &str;
}
