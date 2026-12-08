//! Attempts and the inputs a worker reports when one starts, fails, or
//! completes.
//!
//! An attempt is dispatch's numbered record of one try at a queue item; its
//! completion carries the controls a turn asks the runtime to apply.

use ansi_journal::Event;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{WaitArm, WaitMode};
use crate::identity::{AttemptId, QueueItemId, RunId, SessionId};
use crate::state::{AttemptFailureCode, AttemptStatus, RetryPolicy};

/// Describes one durable invocation attempt read model.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Attempt {
    #[serde(rename = "attempt_id")]
    pub(crate) id: AttemptId,
    pub(crate) queue_item_id: QueueItemId,
    pub(crate) event_id: String,
    pub(crate) attempt_number: u32,
    pub(crate) target_agent: String,
    pub(crate) worker_name: Option<String>,
    pub(crate) status: AttemptStatus,
    pub(crate) started_at: String,
    pub(crate) finished_at: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) session_id: Option<SessionId>,
    pub(crate) run_id: Option<RunId>,
    pub(crate) project_revision: Option<String>,
}

impl Attempt {
    /// Returns the numbered attempt identity.
    pub fn id(&self) -> &AttemptId {
        &self.id
    }

    /// Returns the queue item this invocation advances.
    pub fn queue_item_id(&self) -> &QueueItemId {
        &self.queue_item_id
    }

    /// Returns the triggering journal event id.
    pub fn event_id(&self) -> &str {
        &self.event_id
    }

    /// Returns the positive attempt number.
    pub fn attempt_number(&self) -> u32 {
        self.attempt_number
    }

    /// Returns the bound authored agent id.
    pub fn target_agent(&self) -> &str {
        &self.target_agent
    }

    /// Returns the worker that started the attempt.
    pub fn worker_name(&self) -> Option<&str> {
        self.worker_name.as_deref()
    }

    /// Returns the projected attempt state.
    pub fn status(&self) -> AttemptStatus {
        self.status
    }

    /// Returns the producer-supplied start timestamp.
    pub fn started_at(&self) -> &str {
        &self.started_at
    }

    /// Returns the producer-supplied terminal timestamp.
    pub fn finished_at(&self) -> Option<&str> {
        self.finished_at.as_deref()
    }

    /// Returns the terminal error text when one was recorded.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Returns the pre-execution session identity.
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// Returns the invocation run identity.
    pub fn run_id(&self) -> Option<&RunId> {
        self.run_id.as_ref()
    }

    /// Returns the authored project revision selected during routing.
    pub fn project_revision(&self) -> Option<&str> {
        self.project_revision.as_deref()
    }
}

/// Returns the durable facts committed when a fenced attempt begins.
#[derive(Clone, Debug, PartialEq)]
pub struct StartedAttempt {
    pub(crate) attempt: Attempt,
    pub(crate) events: Vec<Event>,
}

impl StartedAttempt {
    /// Returns the running attempt read model.
    pub fn attempt(&self) -> &Attempt {
        &self.attempt
    }

    /// Returns the queue-claimed and attempt-started facts in journal order.
    pub fn events(&self) -> &[Event] {
        &self.events
    }
}

/// Describes a failed execution before Dispatch chooses retry or dead letter.
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptFailure {
    pub(crate) finished_at: String,
    pub(crate) error: String,
    pub(crate) error_code: AttemptFailureCode,
    pub(crate) retry_policy: RetryPolicy,
}

impl AttemptFailure {
    /// Creates one structured attempt failure.
    pub fn new(
        finished_at: impl Into<String>,
        error: impl Into<String>,
        error_code: AttemptFailureCode,
        retry_policy: RetryPolicy,
    ) -> Self {
        AttemptFailure {
            finished_at: finished_at.into(),
            error: error.into(),
            error_code,
            retry_policy,
        }
    }

    /// Returns the producer-supplied terminal timestamp.
    pub fn finished_at(&self) -> &str {
        &self.finished_at
    }

    /// Returns the stable diagnostic text.
    pub fn error(&self) -> &str {
        &self.error
    }

    /// Returns the structured failure code used for retry classification.
    pub fn error_code(&self) -> AttemptFailureCode {
        self.error_code
    }

    /// Returns the policy applied to this attempt number.
    pub fn retry_policy(&self) -> RetryPolicy {
        self.retry_policy
    }
}

/// Names the terminal state proposed for one claimed attempt.
///
/// # Examples
///
/// ```
/// let disposition = ansi_dispatch::AttemptCompletionDisposition::Succeeded;
/// assert_eq!(
///     disposition,
///     ansi_dispatch::AttemptCompletionDisposition::Succeeded,
/// );
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptCompletionDisposition {
    /// Completes the attempt and its queue item successfully.
    Succeeded,
    /// Cancels the attempt and its queue item without applying controls.
    Cancelled,
}

/// Carries one typed control proposal in global tool-call order.
///
/// # Examples
///
/// ```
/// let control = ansi_dispatch::AttemptControl::publish(
///     "pub-example",
///     "example.created",
///     serde_json::Map::new(),
///     None,
///     2,
/// );
/// assert_eq!(control.position(), 2);
/// ```
#[derive(Clone, Debug, PartialEq)]
pub enum AttemptControl {
    /// Proposes immediate or deferred publication of a durable event.
    Publish {
        /// Identifies the retry-stable proposal.
        handle: String,
        /// Names the event vocabulary entry.
        event_type: String,
        /// Carries the event payload.
        payload: Map<String, Value>,
        /// Schedules publication at an optional RFC 3339 timestamp.
        at: Option<String>,
        /// Preserves global tool-call order.
        position: u64,
    },
    /// Proposes waiting for durable events.
    Wait {
        /// Identifies the retry-stable wait.
        handle: String,
        /// Lists what to wait for; at least one arm.
        arms: Vec<WaitArm>,
        /// Says whether one arm or every arm must have an event.
        mode: WaitMode,
        /// Stops waiting at an optional RFC 3339 timestamp.
        deadline: Option<String>,
        /// Preserves global tool-call order.
        position: u64,
    },
    /// Proposes cancelling an existing wait or deferred publication.
    Cancel {
        /// Identifies the resource to cancel.
        handle: String,
        /// Explains the cancellation when supplied.
        reason: Option<String>,
        /// Associates the request with an agent.
        source_agent_id: String,
        /// Associates the request with a session.
        source_session_id: String,
        /// Preserves global tool-call order.
        position: u64,
    },
    /// Proposes a standing watch: the session keeps what matches as mail,
    /// whether or not it is waiting.
    Watch {
        /// Identifies the retry-stable watch.
        handle: String,
        /// Says what to listen for.
        arm: WaitArm,
        /// Preserves global tool-call order.
        position: u64,
    },
    /// Proposes removing a standing watch of the session.
    Unwatch {
        /// Identifies the watch to remove.
        handle: String,
        /// Preserves global tool-call order.
        position: u64,
    },
    /// Proposes consuming messages of the session's mailbox.
    Ack {
        /// Names the events to consume, one by one.
        event_ids: Vec<String>,
        /// Names an event to consume together with every earlier message.
        through: Option<String>,
        /// Preserves global tool-call order.
        position: u64,
    },
}

impl AttemptControl {
    /// Creates a proposal for a standing watch.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_dispatch::{AttemptControl, WaitArm};
    /// use serde_json::Map;
    ///
    /// let arm = WaitArm::new("linear.Comment", Map::new(), Map::new());
    /// let control = AttemptControl::watch("watch_1", arm, 0);
    /// assert_eq!(control.position(), 0);
    /// ```
    pub fn watch(handle: impl Into<String>, arm: WaitArm, position: u64) -> Self {
        AttemptControl::Watch {
            handle: handle.into(),
            arm,
            position,
        }
    }

    /// Creates a proposal to remove a standing watch.
    pub fn unwatch(handle: impl Into<String>, position: u64) -> Self {
        AttemptControl::Unwatch {
            handle: handle.into(),
            position,
        }
    }

    /// Creates a proposal to consume mailbox messages: each of `event_ids`,
    /// and `through` with every message before it.
    pub fn ack(event_ids: Vec<String>, through: Option<String>, position: u64) -> Self {
        AttemptControl::Ack {
            event_ids,
            through,
            position,
        }
    }

    /// Creates a typed event-publication proposal.
    pub fn publish(
        handle: impl Into<String>,
        event_type: impl Into<String>,
        payload: Map<String, Value>,
        at: Option<String>,
        position: u64,
    ) -> Self {
        AttemptControl::Publish {
            handle: handle.into(),
            event_type: event_type.into(),
            payload,
            at,
            position,
        }
    }

    /// Creates a typed event-wait proposal.
    pub fn wait(
        handle: impl Into<String>,
        event_type: impl Into<String>,
        fields: Map<String, Value>,
        deadline: Option<String>,
        position: u64,
    ) -> Self {
        AttemptControl::wait_where(handle, event_type, fields, Map::new(), deadline, position)
    }

    /// Creates a typed event-wait proposal narrowed by a `where` clause.
    ///
    /// `fields` keeps exact equality on top-level payload keys. `filter` uses
    /// the subscription filter language: dotted paths, lists of alternatives,
    /// and the `not`, `exists`, `glob`, `prefix`, and `contains` operators.
    /// An event must satisfy both.
    ///
    /// # Examples
    ///
    /// ```
    /// let filter = serde_json::json!({"data.issueId": "REM-78"});
    /// let control = ansi_dispatch::AttemptControl::wait_where(
    ///     "wait:1",
    ///     "linear.Comment",
    ///     serde_json::Map::new(),
    ///     filter.as_object().unwrap().clone(),
    ///     None,
    ///     0,
    /// );
    /// assert_eq!(control.position(), 0);
    /// ```
    pub fn wait_where(
        handle: impl Into<String>,
        event_type: impl Into<String>,
        fields: Map<String, Value>,
        filter: Map<String, Value>,
        deadline: Option<String>,
        position: u64,
    ) -> Self {
        AttemptControl::wait_set(
            handle,
            vec![WaitArm::new(event_type, fields, filter)],
            WaitMode::Any,
            deadline,
            position,
        )
    }

    /// Creates a typed proposal to wait on several arms at once.
    ///
    /// With [`WaitMode::Any`] the session resumes when one arm has an event;
    /// with [`WaitMode::All`], when every arm has one. One deadline covers
    /// the whole set.
    ///
    /// # Examples
    ///
    /// ```
    /// use ansi_dispatch::{AttemptControl, WaitArm, WaitMode};
    /// use serde_json::Map;
    ///
    /// let control = AttemptControl::wait_set(
    ///     "wait:1",
    ///     vec![
    ///         WaitArm::new("linear.Comment", Map::new(), Map::new()),
    ///         WaitArm::new("training.finished", Map::new(), Map::new()),
    ///     ],
    ///     WaitMode::Any,
    ///     Some("2026-12-10T09:00:00Z".to_owned()),
    ///     0,
    /// );
    /// assert_eq!(control.position(), 0);
    /// ```
    pub fn wait_set(
        handle: impl Into<String>,
        arms: Vec<WaitArm>,
        mode: WaitMode,
        deadline: Option<String>,
        position: u64,
    ) -> Self {
        AttemptControl::Wait {
            handle: handle.into(),
            arms,
            mode,
            deadline,
            position,
        }
    }

    /// Creates a typed resource-cancellation proposal.
    pub fn cancel(
        handle: impl Into<String>,
        reason: Option<String>,
        source_agent_id: impl Into<String>,
        source_session_id: impl Into<String>,
        position: u64,
    ) -> Self {
        AttemptControl::Cancel {
            handle: handle.into(),
            reason,
            source_agent_id: source_agent_id.into(),
            source_session_id: source_session_id.into(),
            position,
        }
    }

    /// Returns the global tool-call position.
    pub fn position(&self) -> u64 {
        match self {
            AttemptControl::Publish { position, .. } => *position,
            AttemptControl::Wait { position, .. } => *position,
            AttemptControl::Cancel { position, .. } => *position,
            AttemptControl::Watch { position, .. } => *position,
            AttemptControl::Unwatch { position, .. } => *position,
            AttemptControl::Ack { position, .. } => *position,
        }
    }
}

/// Carries one typed attempt terminal proposal for an atomic commit.
///
/// # Examples
///
/// ```
/// let completion = ansi_dispatch::AttemptCompletion::new(
///     "2026-08-12T10:00:01Z",
///     ansi_dispatch::AttemptCompletionDisposition::Succeeded,
///     serde_json::Map::new(),
///     Vec::new(),
/// );
/// assert!(completion.controls().is_empty());
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct AttemptCompletion {
    pub(crate) finished_at: String,
    pub(crate) disposition: AttemptCompletionDisposition,
    pub(crate) metadata: Map<String, Value>,
    pub(crate) controls: Vec<AttemptControl>,
}

impl AttemptCompletion {
    /// Creates a completion proposal without mutating durable state.
    pub fn new(
        finished_at: impl Into<String>,
        disposition: AttemptCompletionDisposition,
        metadata: Map<String, Value>,
        controls: Vec<AttemptControl>,
    ) -> Self {
        AttemptCompletion {
            finished_at: finished_at.into(),
            disposition,
            metadata,
            controls,
        }
    }

    /// Returns the producer-supplied terminal timestamp.
    pub fn finished_at(&self) -> &str {
        &self.finished_at
    }

    /// Returns the proposed terminal disposition.
    pub fn disposition(&self) -> AttemptCompletionDisposition {
        self.disposition
    }

    /// Returns the open durable result metadata.
    pub fn metadata(&self) -> &Map<String, Value> {
        &self.metadata
    }

    /// Returns typed control proposals in caller order.
    pub fn controls(&self) -> &[AttemptControl] {
        &self.controls
    }
}
