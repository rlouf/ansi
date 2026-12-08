//! Session read models and the request and identities of a session message.
//!
//! A session is a conversation; these types report its activity and accept
//! the next message into it.

use ansi_journal::Event;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{RuntimeEventIdentity, WaitArm, WaitMode};
use crate::identity::{QueueItemId, RunId, SessionId};
use crate::state::AttemptStatus;

/// Describes the highest-priority current activity in one session.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityStatus {
    /// An attempt is currently running.
    Running,
    /// At least one turn is queued without a running attempt.
    Queued,
    /// No turn is executable and an active wait exists.
    Waiting,
    /// No running, queued, or waiting work remains.
    Idle,
}

/// Summarizes the active wait shown in a session catalog.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionActiveWait {
    pub(crate) handle: String,
    pub(crate) event_type: String,
    pub(crate) fields: Map<String, Value>,
    #[serde(default, rename = "where", skip_serializing_if = "Map::is_empty")]
    pub(crate) filter: Map<String, Value>,
    pub(crate) deadline_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) arms: Vec<WaitArm>,
    #[serde(default, skip_serializing_if = "is_any")]
    pub(crate) mode: WaitMode,
}

fn is_any(mode: &WaitMode) -> bool {
    *mode == WaitMode::Any
}

impl SessionActiveWait {
    /// Returns every arm of a wait set. It is empty for a wait on one event
    /// type, which `event_type`, `fields` and `filter` describe in full, so
    /// such a wait reads in the catalog as it always has.
    pub fn arms(&self) -> &[WaitArm] {
        &self.arms
    }

    /// Returns whether one arm or every arm must have an event.
    pub fn mode(&self) -> WaitMode {
        self.mode
    }

    /// Returns the retry-stable wait handle.
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// Returns the exact event type awaited.
    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    /// Returns the required top-level payload fields.
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// Returns the `where` clause: dotted-path predicates the event must satisfy.
    pub fn filter(&self) -> &Map<String, Value> {
        &self.filter
    }

    /// Returns the optional deadline in Unix milliseconds.
    pub fn deadline_ms(&self) -> Option<i64> {
        self.deadline_ms
    }
}

/// Summarizes the latest attempt associated with a session.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionLatestAttempt {
    pub(crate) run_id: Option<RunId>,
    pub(crate) status: AttemptStatus,
}

impl SessionLatestAttempt {
    /// Returns the invocation id when the attempt declared one.
    pub fn run_id(&self) -> Option<&RunId> {
        self.run_id.as_ref()
    }

    /// Returns the attempt's latest durable status.
    pub fn status(&self) -> AttemptStatus {
        self.status
    }
}

/// Describes current activity derived from durable session-scoped records.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Session {
    pub(crate) session_id: SessionId,
    pub(crate) agent_id: Option<String>,
    pub(crate) status: SessionActivityStatus,
    pub(crate) cancellation_requested: bool,
    pub(crate) active_run_id: Option<RunId>,
    pub(crate) queued_turns: u64,
    pub(crate) active_wait: Option<SessionActiveWait>,
    #[serde(rename = "latest_run")]
    pub(crate) latest_attempt: Option<SessionLatestAttempt>,
    pub(crate) updated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) conflicting_agent_ids: Vec<String>,
}

impl Session {
    /// Returns the durable timeline identity.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the single owner, or `None` for missing or conflicting owners.
    pub fn agent_id(&self) -> Option<&str> {
        self.agent_id.as_deref()
    }

    /// Returns the priority-derived current activity.
    pub fn status(&self) -> SessionActivityStatus {
        self.status
    }

    /// Reports whether unfinished work carries durable cancellation intent.
    pub fn cancellation_requested(&self) -> bool {
        self.cancellation_requested
    }

    /// Returns the newest currently running invocation.
    pub fn active_run_id(&self) -> Option<&RunId> {
        self.active_run_id.as_ref()
    }

    /// Returns unfinished turns excluding queue items with running attempts.
    pub fn queued_turns(&self) -> u64 {
        self.queued_turns
    }

    /// Returns the newest active wait when one exists.
    pub fn active_wait(&self) -> Option<&SessionActiveWait> {
        self.active_wait.as_ref()
    }

    /// Returns the newest attempt regardless of terminal state.
    pub fn latest_attempt(&self) -> Option<&SessionLatestAttempt> {
        self.latest_attempt.as_ref()
    }

    /// Returns the latest activity timestamp normalized to UTC.
    pub fn updated_at(&self) -> &str {
        &self.updated_at
    }

    /// Returns lexically ordered owners when history is inconsistent.
    pub fn conflicting_agent_ids(&self) -> &[String] {
        &self.conflicting_agent_ids
    }
}

/// Carries one user-authored turn addressed directly to an existing session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionMessageRequest {
    pub(crate) message: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: SessionId,
    pub(crate) project_revision: String,
    pub(crate) run_id: RunId,
    pub(crate) idempotency_key: Option<String>,
    pub(crate) context: Option<Map<String, Value>>,
    pub(crate) input: Option<Map<String, Value>>,
    pub(crate) lock_keys: Vec<String>,
}

impl SessionMessageRequest {
    /// Creates a direct session turn without a retry key.
    pub fn new(
        message: impl Into<String>,
        agent_id: impl Into<String>,
        session_id: SessionId,
        project_revision: impl Into<String>,
        run_id: RunId,
    ) -> Self {
        SessionMessageRequest {
            message: message.into(),
            agent_id: agent_id.into(),
            session_id,
            project_revision: project_revision.into(),
            run_id,
            idempotency_key: None,
            context: None,
            input: None,
            lock_keys: Vec::new(),
        }
    }

    /// Pins host-owned execution context to this message across retries.
    pub fn with_context(mut self, context: Map<String, Value>) -> Self {
        self.context = Some(context);
        self
    }

    /// Retains caller-supplied structured input separately from the instruction.
    pub fn with_input(mut self, input: Option<Map<String, Value>>) -> Self {
        self.input = input;
        self
    }

    /// Preserves authored exclusion for direct turns as well as routed events.
    pub fn with_lock_keys(mut self, lock_keys: Vec<String>) -> Self {
        self.lock_keys = lock_keys;
        self
    }

    /// Adds the final durable idempotency key used across retries.
    pub fn with_idempotency_key(mut self, idempotency_key: impl Into<String>) -> Self {
        self.idempotency_key = Some(idempotency_key.into());
        self
    }

    /// Returns the user-authored message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the agent that owns the addressed session.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Returns the addressed durable timeline.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the authored revision used by the queued turn.
    pub fn project_revision(&self) -> &str {
        &self.project_revision
    }

    /// Returns the public invocation identity reserved for this turn.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Returns the optional final durable retry key.
    pub fn idempotency_key(&self) -> Option<&str> {
        self.idempotency_key.as_deref()
    }
}

/// Supplies identities for every possible fact in direct session submission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionMessageIdentities {
    pub(crate) wait_cancelled: RuntimeEventIdentity,
    pub(crate) requested: RuntimeEventIdentity,
    pub(crate) available: RuntimeEventIdentity,
}

impl SessionMessageIdentities {
    /// Creates identities in possible journal order.
    ///
    /// `wait_cancelled` remains unused when the session has no active wait.
    pub fn new(
        wait_cancelled: RuntimeEventIdentity,
        requested: RuntimeEventIdentity,
        available: RuntimeEventIdentity,
    ) -> Self {
        SessionMessageIdentities {
            wait_cancelled,
            requested,
            available,
        }
    }
}

/// Returns the durable binding created or retained for a direct session turn.
#[derive(Clone, Debug, PartialEq)]
pub struct SubmittedSessionMessage {
    pub(crate) event_id: String,
    pub(crate) queue_item_id: QueueItemId,
    pub(crate) agent_id: String,
    pub(crate) session_id: SessionId,
    pub(crate) run_id: RunId,
    pub(crate) changed: bool,
    pub(crate) events: Vec<Event>,
}

impl SubmittedSessionMessage {
    /// Returns the retained user-message event identity.
    pub fn event_id(&self) -> &str {
        &self.event_id
    }

    /// Returns the stable queue binding for the addressed agent.
    pub fn queue_item_id(&self) -> &QueueItemId {
        &self.queue_item_id
    }

    /// Returns the owner recorded by the retained user-message fact.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Returns the timeline recorded by the retained user-message fact.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the invocation identity recorded by the retained fact.
    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Reports whether this call committed any new fact.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Returns retained or inserted facts in transaction order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }
}
