//! Waits, deferred publications, and the outcome of cancelling either.
//!
//! Both are resources a session holds on the clock or on a future event.

use ansi_journal::Event;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::identity::{QueueItemId, RunId, SessionId};

/// Describes the durable lifecycle of one event wait.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitStatus {
    /// A matching event or deadline may consume the wait.
    Active,
    /// One event resumed the waiting session.
    Matched,
    /// The deadline resumed the waiting session.
    TimedOut,
    /// An authorized request terminated the wait.
    Cancelled,
}

/// One condition of a wait: an event type and what its payload must hold.
///
/// `fields` is exact equality on top-level payload keys. The `where` clause
/// uses the subscription filter language. An event satisfies the arm when it
/// has the type and satisfies both.
///
/// # Examples
///
/// ```
/// let arm = ansi_dispatch::WaitArm::new(
///     "training.finished",
///     serde_json::Map::new(),
///     serde_json::json!({"job": "run-7"}).as_object().unwrap().clone(),
/// );
/// assert_eq!(arm.event_type(), "training.finished");
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WaitArm {
    pub(crate) event_type: String,
    #[serde(default)]
    pub(crate) fields: Map<String, Value>,
    #[serde(default, rename = "where", skip_serializing_if = "Map::is_empty")]
    pub(crate) filter: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) from_cursor: Option<u64>,
}

impl WaitArm {
    /// Creates an arm on `event_type` narrowed by `fields` and `filter`.
    pub fn new(
        event_type: impl Into<String>,
        fields: Map<String, Value>,
        filter: Map<String, Value>,
    ) -> Self {
        Self {
            event_type: event_type.into(),
            fields,
            filter,
            from_cursor: None,
        }
    }

    /// Makes the arm listen from `cursor` instead of from where the wait
    /// does. An arm on something that has already happened, such as a child
    /// that finished before the turn began, names a position before it and
    /// is satisfied as soon as the wait exists.
    #[must_use]
    pub fn listening_from(mut self, cursor: u64) -> Self {
        self.from_cursor = Some(cursor);
        self
    }

    /// Returns the position this arm listens from, when it differs from the
    /// wait's.
    pub fn from_cursor(&self) -> Option<u64> {
        self.from_cursor
    }

    /// Returns the exact accepted event type.
    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    /// Returns required top-level payload fields.
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// Returns the `where` clause: dotted-path predicates the event must satisfy.
    pub fn filter(&self) -> &Map<String, Value> {
        &self.filter
    }

    /// Creates the arm that stands for the session's mailbox: it has an
    /// event when a standing watch of the session holds a message the
    /// session has not consumed.
    ///
    /// # Examples
    ///
    /// ```
    /// let arm = ansi_dispatch::WaitArm::mailbox();
    /// assert!(arm.is_mailbox());
    /// assert_eq!(arm.event_type(), ansi_dispatch::MAILBOX_ARM);
    /// ```
    pub fn mailbox() -> Self {
        Self::new(MAILBOX_ARM, Map::new(), Map::new())
    }

    /// Returns whether this arm stands for the session's mailbox.
    pub fn is_mailbox(&self) -> bool {
        self.event_type == MAILBOX_ARM
    }
}

/// The event type of the wait arm that stands for the session's mailbox.
///
/// No event has this type. An arm that names it is satisfied by what the
/// session's standing watches hold, whatever the types of those events.
pub const MAILBOX_ARM: &str = "ansi.mailbox";

/// Describes a standing watch: what a session keeps listening for, whether
/// or not it is waiting.
///
/// A wait listens until it is satisfied; a watch listens until it is
/// removed. What a watch catches is the session's mail.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Watch {
    pub(crate) handle: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: SessionId,
    pub(crate) event_type: String,
    pub(crate) fields: Map<String, Value>,
    #[serde(default, rename = "where", skip_serializing_if = "Map::is_empty")]
    pub(crate) filter: Map<String, Value>,
    pub(crate) from_cursor: u64,
    pub(crate) created_event_id: String,
    #[serde(default)]
    pub(crate) created_cursor: u64,
    #[serde(default)]
    pub(crate) source_run_id: Option<String>,
}

impl Watch {
    /// Describes a watch that is not journaled yet, listening from
    /// `from_cursor`. A turn uses it to see the mail of a watch it has
    /// staged and not committed.
    pub fn staged(
        handle: impl Into<String>,
        agent_id: impl Into<String>,
        session_id: SessionId,
        arm: &WaitArm,
        from_cursor: u64,
    ) -> Self {
        Self {
            handle: handle.into(),
            agent_id: agent_id.into(),
            session_id,
            event_type: arm.event_type.clone(),
            fields: arm.fields.clone(),
            filter: arm.filter.clone(),
            from_cursor,
            created_event_id: String::new(),
            // It is not journaled, so nothing was written before it by its
            // own turn: that turn's events are journaled with it.
            created_cursor: from_cursor,
            source_run_id: None,
        }
    }

    /// Returns the handle that names the watch.
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// Returns the agent whose turn added the watch.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Returns the session the watch belongs to.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the exact accepted event type.
    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    /// Returns required top-level payload fields.
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// Returns the `where` clause: dotted-path predicates the event must satisfy.
    pub fn filter(&self) -> &Map<String, Value> {
        &self.filter
    }

    /// Immutable creation position, independent of later mailbox scans.
    pub fn created_cursor(&self) -> u64 {
        self.created_cursor
    }

    /// Returns the journal position the watch listens after.
    pub fn from_cursor(&self) -> u64 {
        self.from_cursor
    }
}

/// One message in a session's mailbox: an event a standing watch caught and
/// the session has not consumed.
#[derive(Clone, Debug, PartialEq)]
pub struct MailMessage {
    pub(crate) event: Event,
    pub(crate) watches: Vec<String>,
}

impl MailMessage {
    /// Returns the event.
    pub fn event(&self) -> &Event {
        &self.event
    }

    /// Returns the handles of the watches that caught the event.
    pub fn watches(&self) -> &[String] {
        &self.watches
    }
}

/// Says when a wait with several arms is satisfied.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    /// One arm with an event is enough.
    #[default]
    Any,
    /// Every arm needs an event.
    All,
}

impl WaitMode {
    /// Returns the spelling the journal stores.
    pub fn as_str(self) -> &'static str {
        match self {
            WaitMode::Any => "any",
            WaitMode::All => "all",
        }
    }
}

/// Describes one durable wait read model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Wait {
    pub(crate) handle: String,
    pub(crate) agent_id: String,
    pub(crate) session_id: SessionId,
    pub(crate) event_type: String,
    pub(crate) fields: Map<String, Value>,
    #[serde(default, rename = "where", skip_serializing_if = "Map::is_empty")]
    pub(crate) filter: Map<String, Value>,
    pub(crate) deadline_ms: Option<i64>,
    pub(crate) source_queue_item_id: QueueItemId,
    pub(crate) project_revision: Option<String>,
    pub(crate) created_event_id: String,
    pub(crate) status: WaitStatus,
    pub(crate) matched_event_id: Option<String>,
    pub(crate) terminal_event_id: Option<String>,
    pub(crate) updated_at: i64,
    #[serde(default)]
    pub(crate) from_cursor: u64,
    #[serde(default)]
    pub(crate) created_cursor: u64,
    #[serde(default)]
    pub(crate) arms: Vec<WaitArm>,
    #[serde(default)]
    pub(crate) mode: WaitMode,
    #[serde(default)]
    pub(crate) source_run_id: Option<String>,
}

impl Wait {
    /// Returns the run of the turn that created the wait, when it had one.
    pub fn source_run_id(&self) -> Option<&str> {
        self.source_run_id.as_deref()
    }

    /// Returns every arm of the wait, in the order it was authored. A wait
    /// on one event type has one arm; `event_type`, `fields` and `filter`
    /// describe the first.
    pub fn arms(&self) -> &[WaitArm] {
        &self.arms
    }

    /// Returns whether one arm or every arm must have an event.
    pub fn mode(&self) -> WaitMode {
        self.mode
    }

    /// Returns the journal position the wait listens from: an event after it
    /// can satisfy the wait. It is where the turn that created the wait took
    /// its input, so nothing that arrived while that turn ran is missed. A
    /// wait recorded before this position existed listens from its own
    /// creation.
    pub fn from_cursor(&self) -> u64 {
        self.from_cursor
    }

    /// Returns the journal position of the event that created the wait.
    pub fn created_cursor(&self) -> u64 {
        self.created_cursor
    }

    /// Returns the retry-stable request handle.
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// Returns the agent resumed by this wait.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Returns the single session that owns this wait.
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Returns the exact accepted event type.
    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    /// Returns required top-level payload fields.
    pub fn fields(&self) -> &Map<String, Value> {
        &self.fields
    }

    /// Returns the `where` clause: dotted-path predicates the event must satisfy.
    pub fn filter(&self) -> &Map<String, Value> {
        &self.filter
    }

    /// Returns the optional Unix deadline in milliseconds.
    pub fn deadline_ms(&self) -> Option<i64> {
        self.deadline_ms
    }

    /// Returns the queue item whose completion created the wait.
    pub fn source_queue_item_id(&self) -> &QueueItemId {
        &self.source_queue_item_id
    }

    /// Returns the revision used for its continuation.
    pub fn project_revision(&self) -> Option<&str> {
        self.project_revision.as_deref()
    }

    /// Returns the lifecycle fact that created the wait.
    pub fn created_event_id(&self) -> &str {
        &self.created_event_id
    }

    /// Returns the current event-sourced state.
    pub fn status(&self) -> WaitStatus {
        self.status
    }

    /// Returns the external event that matched this wait.
    pub fn matched_event_id(&self) -> Option<&str> {
        self.matched_event_id.as_deref()
    }

    /// Returns the matched, timeout, or cancellation fact.
    pub fn terminal_event_id(&self) -> Option<&str> {
        self.terminal_event_id.as_deref()
    }

    /// Returns the latest lifecycle time in Unix milliseconds.
    pub fn updated_at(&self) -> i64 {
        self.updated_at
    }
}

/// Describes the durable lifecycle of a future publication.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferredPublicationStatus {
    /// The publication time has not been consumed.
    Pending,
    /// A transaction is currently publishing the event.
    Claimed,
    /// The requested event and terminal fact committed.
    Published,
    /// An authorized request prevented publication.
    Cancelled,
}

/// Describes one durable future publication read model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeferredPublication {
    pub(crate) handle: String,
    pub(crate) event_type: String,
    pub(crate) payload: Map<String, Value>,
    pub(crate) publish_at_ms: i64,
    pub(crate) source_agent_id: String,
    pub(crate) source_session_id: Option<SessionId>,
    pub(crate) source_run_id: Option<RunId>,
    pub(crate) source_queue_item_id: QueueItemId,
    pub(crate) position: u64,
    pub(crate) created_event_id: String,
    pub(crate) status: DeferredPublicationStatus,
    pub(crate) published_event_id: Option<String>,
    pub(crate) terminal_event_id: Option<String>,
    pub(crate) updated_at: i64,
}

impl DeferredPublication {
    /// Returns the retry-stable publication handle.
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// Returns the future event type.
    pub fn event_type(&self) -> &str {
        &self.event_type
    }

    /// Returns the future event payload.
    pub fn payload(&self) -> &Map<String, Value> {
        &self.payload
    }

    /// Returns the due time in Unix milliseconds.
    pub fn publish_at_ms(&self) -> i64 {
        self.publish_at_ms
    }

    /// Returns the agent that requested publication.
    pub fn source_agent_id(&self) -> &str {
        &self.source_agent_id
    }

    /// Returns the originating session when one exists.
    pub fn source_session_id(&self) -> Option<&SessionId> {
        self.source_session_id.as_ref()
    }

    /// Returns the originating run when one exists.
    pub fn source_run_id(&self) -> Option<&RunId> {
        self.source_run_id.as_ref()
    }

    /// Returns the queue item that requested publication.
    pub fn source_queue_item_id(&self) -> &QueueItemId {
        &self.source_queue_item_id
    }

    /// Returns the request's global control position.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Returns the lifecycle fact that created the publication.
    pub fn created_event_id(&self) -> &str {
        &self.created_event_id
    }

    /// Returns the current event-sourced state.
    pub fn status(&self) -> DeferredPublicationStatus {
        self.status
    }

    /// Returns the published event identity after success.
    pub fn published_event_id(&self) -> Option<&str> {
        self.published_event_id.as_deref()
    }

    /// Returns the publication or cancellation fact.
    pub fn terminal_event_id(&self) -> Option<&str> {
        self.terminal_event_id.as_deref()
    }

    /// Returns the latest lifecycle time in Unix milliseconds.
    pub fn updated_at(&self) -> i64 {
        self.updated_at
    }
}

/// Identifies the durable resource addressed by a cancellation handle.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    /// An event wait owned by one agent session.
    Wait,
    /// A pending one-shot publication.
    DeferredPublication,
}

/// Describes the terminal winner observed by resource cancellation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceCancellationStatus {
    /// Cancellation won while the resource was active.
    Cancelled,
    /// An external event already consumed the wait.
    Matched,
    /// The deadline already consumed the wait.
    TimedOut,
    /// The deferred publication already committed.
    Published,
}

/// Returns the terminal state observed by one resource cancellation request.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceCancellationOutcome {
    pub(crate) handle: String,
    pub(crate) resource_kind: ResourceKind,
    pub(crate) status: ResourceCancellationStatus,
    pub(crate) changed: bool,
    pub(crate) event: Option<Event>,
}

impl ResourceCancellationOutcome {
    /// Returns the retry-stable resource handle.
    pub fn handle(&self) -> &str {
        &self.handle
    }

    /// Returns whether the handle names a wait or one-shot publication.
    pub fn resource_kind(&self) -> ResourceKind {
        self.resource_kind
    }

    /// Returns the terminal winner after this request.
    pub fn status(&self) -> ResourceCancellationStatus {
        self.status
    }

    /// Reports whether this call appended the cancellation fact.
    pub fn changed(&self) -> bool {
        self.changed
    }

    /// Returns the newly appended cancellation fact when this call won.
    pub fn event(&self) -> Option<&Event> {
        self.event.as_ref()
    }
}
