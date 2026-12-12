//! Projects durable delegation facts and limits.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ansi_dispatch::{Dispatch, DispatchError};
use ansi_journal::EventFilter;
use ansi_manifest::AgentSpec;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bounds delegation depth and concurrency for the root agent and its descendants.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TreeLimits {
    /// Prevents recursively delegated objectives from growing an unbounded tree.
    pub max_depth: usize,
    /// Bounds queued and waiting children as well as executing children.
    pub max_outstanding: usize,
    /// Reserves independent capacity for unrelated conversations.
    pub max_executing: usize,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_outstanding: 16,
            max_executing: 8,
        }
    }
}

impl TreeLimits {
    pub fn from_agent(agent: &AgentSpec) -> Result<Self, String> {
        let defaults = Self::default();
        let Some(jobs) = agent.jobs else {
            return Ok(defaults);
        };
        let limit = |authored: Option<u64>, default: usize| match authored {
            None => Ok(default),
            Some(0) => Err("job limits must be positive".to_owned()),
            Some(value) => usize::try_from(value).map_err(|error| error.to_string()),
        };
        Ok(Self {
            max_depth: limit(jobs.max_depth, defaults.max_depth)?,
            max_outstanding: limit(jobs.max_outstanding, defaults.max_outstanding)?,
            max_executing: limit(jobs.max_executing, defaults.max_executing)?,
        })
    }
}

/// Identifies the workspace directory and working directory a delegated child runs in.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ChildWorkspace {
    /// Workspace root directory mounted for the child.
    pub directory: PathBuf,
    /// Initial working directory inside the workspace.
    pub cwd: PathBuf,
}

/// Keeps delegation lineage separate from transcript forks and process identities.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Delegation {
    /// Remains addressable after the launching terminal disappears.
    #[serde(alias = "id")]
    pub session_id: String,
    /// Deduplicates a retried admission request.
    pub key: String,
    /// Receives the compact result without importing the child's transcript.
    pub parent_session: String,
    /// Owns the shared history and resource allowance.
    pub root_session: String,
    /// Cancels only children of the interrupted turn when the foreground continues.
    pub parent_run: Option<String>,
    /// Excludes incomplete and subsequent parent turns from the child's brief.
    pub parent_cursor: u64,
    /// Bounds recursive delegation before work becomes eligible.
    pub depth: usize,
    /// Records the root allowance before this child can execute.
    pub limits: TreeLimits,
    /// Records the requested objective without relying on a shell's child label.
    pub objective: String,
    /// Pins code and instructions independently of later project reloads.
    pub revision_id: String,
    /// Retains the selected agent for attachment and follow-up.
    pub agent: String,
    /// Identifies the workspace directory the child runs in.
    pub workspace: ChildWorkspace,
}

/// Lists all delegated child sessions recorded in the journal.
pub fn delegations(dispatch: &dyn crate::JournalRead) -> Result<Vec<Delegation>, DispatchError> {
    let mut children = BTreeMap::new();
    for event in dispatch.list_events(&EventFilter {
        event_type: Some(ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED.to_owned()),
        ..EventFilter::default()
    })? {
        let Some(child) = delegation_of(&event)? else {
            continue;
        };
        children.entry(child.session_id.clone()).or_insert(child);
    }
    Ok(children.into_values().collect())
}

/// Reads the child a session request admitted, when the request was a child's.
pub fn delegation_of(event: &ansi_journal::Event) -> Result<Option<Delegation>, DispatchError> {
    if event.event_type != ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED {
        return Ok(None);
    }
    let Some(context) = event.payload.get("context") else {
        return Ok(None);
    };
    if ![Some("job"), Some("delegated")].contains(&context.get("mode").and_then(Value::as_str)) {
        return Ok(None);
    }
    let mut child: Delegation = serde_json::from_value(
        context
            .get("delegation")
            .or_else(|| context.get("job"))
            .cloned()
            .unwrap_or(Value::Null),
    )
    .map_err(|_error| DispatchError::CorruptJournal {
        cursor: event.cursor,
        field: "job.context",
    })?;
    child.session_id = event
        .session_id
        .clone()
        .ok_or(DispatchError::CorruptJournal {
            cursor: event.cursor,
            field: "delegation.session_id",
        })?;
    Ok(Some(child))
}

pub fn delegated_session_status(
    dispatch: &Dispatch,
    child: &Delegation,
) -> Result<Value, DispatchError> {
    session_status(dispatch, &child.session_id, Some(child))
}

/// Says in a few words what a parked session waits on: `mail` for its
/// mailbox, `child <id>` for a child session, and the event type otherwise,
/// joined by `any of` or `all of` when the wait has several arms.
///
/// # Examples
///
/// ```
/// let wait: ansi_dispatch::SessionActiveWait = serde_json::from_value(serde_json::json!({
///     "handle": "wait_1",
///     "event_type": "review.posted",
///     "fields": {},
///     "deadline_ms": null,
///     "arms": [
///         {"event_type": "review.posted", "fields": {}},
///         {"event_type": "ansi.mailbox", "fields": {}},
///     ],
/// }))
/// .unwrap();
/// assert_eq!(ansi_session::waiting_on(&wait), "any of review.posted, mail");
/// ```
pub fn waiting_on(wait: &ansi_dispatch::SessionActiveWait) -> String {
    let describe = |event_type: &str, fields: &serde_json::Map<String, Value>| {
        if event_type == ansi_dispatch::MAILBOX_ARM {
            return "mail".to_owned();
        }
        match fields.get("session_id").and_then(Value::as_str) {
            Some(child) if event_type == crate::event_types::JOB_JOINED => {
                format!("child {}", child.chars().take(16).collect::<String>())
            }
            _ => event_type.to_owned(),
        }
    };
    let arms: Vec<String> = if wait.arms().is_empty() {
        vec![describe(wait.event_type(), wait.fields())]
    } else {
        wait.arms()
            .iter()
            .map(|arm| describe(arm.event_type(), arm.fields()))
            .collect()
    };
    match (arms.as_slice(), wait.mode()) {
        ([one], _) => one.clone(),
        (_, ansi_dispatch::WaitMode::Any) => format!("any of {}", arms.join(", ")),
        (_, ansi_dispatch::WaitMode::All) => format!("all of {}", arms.join(", ")),
    }
}

/// The latest turn as observed by status readers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionStatus {
    Queued,
    Running,
    Completed,
    Cancelled,
    Failed,
    Interrupted,
    Waiting,
}

impl From<ansi_dispatch::QueueItemStatus> for SessionStatus {
    fn from(status: ansi_dispatch::QueueItemStatus) -> Self {
        match status {
            ansi_dispatch::QueueItemStatus::Pending
            | ansi_dispatch::QueueItemStatus::Available
            | ansi_dispatch::QueueItemStatus::RetryScheduled => SessionStatus::Queued,
            ansi_dispatch::QueueItemStatus::Claimed => SessionStatus::Running,
            ansi_dispatch::QueueItemStatus::Completed => SessionStatus::Completed,
            ansi_dispatch::QueueItemStatus::Cancelled => SessionStatus::Cancelled,
            ansi_dispatch::QueueItemStatus::Failed
            | ansi_dispatch::QueueItemStatus::DeadLettered
            | ansi_dispatch::QueueItemStatus::Unhandled => SessionStatus::Failed,
        }
    }
}

impl Serialize for SessionStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl SessionStatus {
    /// Label used for both status documents and turn status files.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Waiting => "waiting",
        }
    }

    /// Interruption is a journal fact, independent of the queue's terminal code.
    #[must_use]
    pub fn with_run(self, events: &[ansi_journal::Event]) -> Self {
        if events
            .iter()
            .any(|e| e.event_type == crate::event_types::JOB_INTERRUPTED)
        {
            Self::Interrupted
        } else {
            self
        }
    }

    /// A parent observes an answer only after the latest turn comes to rest.
    #[must_use]
    pub fn terminal(self) -> bool {
        !self.active() && self != Self::Waiting
    }

    /// A queued continuation or a running turn takes precedence over a wait.
    #[must_use]
    pub fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    /// The latest turn may be over while the session is still parked.
    #[must_use]
    pub fn with_wait(self, waiting: bool) -> Self {
        if waiting && !self.active() {
            Self::Waiting
        } else {
            self
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Details {
    Delegated(std::sync::Arc<Delegation>),
    Direct {
        session_id: String,
        workspace: Box<Workspace>,
        objective: String,
        agent: String,
        parent_session: (),
    },
}

#[derive(Debug, Serialize)]
struct Workspace {
    directory: Option<Value>,
    cwd: Option<Value>,
}

/// The namespace repeats child context at the top level and in `context`.
/// A direct session still has explicit null fields for context and parent.
#[derive(Debug, Serialize)]
pub struct SessionSummary {
    id: String,
    #[serde(flatten)]
    details: Details,
    context: Option<std::sync::Arc<Delegation>>,
    pub status: SessionStatus,
    queue_item_id: String,
    run_id: Option<String>,
    answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waiting_on: Option<String>,
    trace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Map<String, Value>>,
}

/// Computes the JSON status summary for one session (delegated or interactive).
pub fn session_status(
    dispatch: &Dispatch,
    session: &str,
    delegation: Option<&Delegation>,
) -> Result<Value, DispatchError> {
    let summary = session_summary(dispatch, session, delegation)?;
    Ok(serde_json::to_value(summary).expect("session summary fields serialize"))
}

/// Project a session before the wire adapter encodes it.
pub fn session_summary(
    dispatch: &Dispatch,
    session: &str,
    delegation: Option<&Delegation>,
) -> Result<SessionSummary, DispatchError> {
    let projection = crate::projection::Projection::new(dispatch);
    let turns = projection.turns(session)?;
    let Some(turn) = turns.last() else {
        return Err(DispatchError::CorruptJournal {
            cursor: None,
            field: "job.turn",
        });
    };
    let mut status = SessionStatus::from(turn.status());
    let event = dispatch
        .get_event(turn.event_id())?
        .ok_or(DispatchError::CorruptJournal {
            cursor: None,
            field: "job.request",
        })?;
    let run = projection.turn_run(turn)?.or(event.run_id.clone());
    let context = delegation.cloned().map(std::sync::Arc::new);
    let details = match &context {
        Some(child) => Details::Delegated(child.clone()),
        None => {
            let cwd = event
                .payload
                .get("context")
                .and_then(|c| c.get("cwd"))
                .cloned();
            Details::Direct {
                session_id: session.to_owned(),
                workspace: Box::new(Workspace {
                    directory: cwd.clone(),
                    cwd,
                }),
                objective: projection.turn_input(turn)?,
                agent: turn.target_agent().to_owned(),
                parent_session: (),
            }
        }
    };
    let mut answer = None;
    if let Some(run) = &run {
        let events = projection.run_events(run)?;
        status = status.with_run(&events);
        answer = crate::projection::completed_answer(&events)
            .ok()
            .flatten()
            .map(str::to_owned);
    }
    let mut waiting = None;
    if !status.active()
        && let Ok(id) = session.parse::<ansi_dispatch::SessionId>()
        && let Ok(catalog) = dispatch.session_status(&id)
        && let Some(wait) = catalog.active_wait()
    {
        waiting = Some(waiting_on(wait));
    }
    let queue_item_id = turn.id().as_str();
    // A previous turn's result can arrive after this turn's result. Keep
    // the queue identity check even when reading the newest records first.
    let result = dispatch
        .list_events(&EventFilter {
            event_type: Some(crate::event_types::JOB_RESULT.to_owned()),
            session_id: Some(session.to_owned()),
            newest_first: true,
            ..EventFilter::default()
        })?
        .into_iter()
        .find(|event| {
            event.payload.get("queue_item_id").and_then(Value::as_str) == Some(queue_item_id)
        })
        .map(|event| event.payload);
    Ok(SessionSummary {
        id: session.to_owned(),
        context,
        details,
        status: status.with_wait(waiting.is_some()),
        queue_item_id: queue_item_id.to_owned(),
        run_id: run,
        answer,
        waiting_on: waiting,
        trace: format!("ansi show {session} --json"),
        result,
    })
}
