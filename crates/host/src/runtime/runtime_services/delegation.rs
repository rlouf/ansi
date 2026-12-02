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
    pub(crate) fn from_agent(agent: &AgentSpec) -> Result<Self, String> {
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
    /// Wakes the originating shell's conditional history import.
    pub history_notice: Option<PathBuf>,
    /// Prevents a pipeline filter from silently switching to interactive input.
    pub strict_filter: bool,
}

pub(crate) fn child_questions(
    dispatch: &Dispatch,
    session: &str,
) -> Result<Vec<Value>, DispatchError> {
    let mut questions = BTreeMap::new();
    for event in dispatch.list_events(&EventFilter {
        session_id: Some(session.to_owned()),
        ..EventFilter::default()
    })? {
        let Some(id) = event.payload.get("question_id").and_then(Value::as_str) else {
            continue;
        };
        if event.event_type == crate::event_types::JOB_QUESTION {
            questions.insert(id.to_owned(), Value::Object(event.payload));
        } else if event.event_type == crate::event_types::JOB_ANSWER {
            if let Some(question) = questions.get_mut(id) {
                question["answer"] = Value::Object(event.payload);
            }
        } else if event.event_type == crate::event_types::JOB_INPUT_CLAIMED
            && let Some(question) = questions.get_mut(id)
        {
            question["owner"] = Value::Object(event.payload);
        } else if event.event_type == crate::event_types::JOB_QUESTION_CLOSED
            && let Some(question) = questions.get_mut(id)
        {
            question["closed"] = Value::Bool(true);
        }
    }
    Ok(questions.into_values().collect())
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

pub(crate) fn delegated_session_status(
    dispatch: &Dispatch,
    child: &Delegation,
) -> Result<Value, DispatchError> {
    session_status(dispatch, &child.session_id, Some(child))
}

/// Computes the JSON status summary for one session (delegated or interactive).
pub fn session_status(
    dispatch: &Dispatch,
    session: &str,
    delegation: Option<&Delegation>,
) -> Result<Value, DispatchError> {
    let projection = crate::projection::Projection::new(dispatch);
    let turns = projection.turns(session)?;
    let Some(turn) = turns.last() else {
        return Err(DispatchError::CorruptJournal {
            cursor: None,
            field: "job.turn",
        });
    };
    let status = match turn.status() {
        ansi_dispatch::QueueItemStatus::Pending
        | ansi_dispatch::QueueItemStatus::Available
        | ansi_dispatch::QueueItemStatus::RetryScheduled => "queued",
        ansi_dispatch::QueueItemStatus::Claimed => "running",
        ansi_dispatch::QueueItemStatus::Completed => "completed",
        ansi_dispatch::QueueItemStatus::Cancelled => "cancelled",
        ansi_dispatch::QueueItemStatus::Failed
        | ansi_dispatch::QueueItemStatus::DeadLettered
        | ansi_dispatch::QueueItemStatus::Unhandled => "failed",
    };
    let event = dispatch
        .get_event(turn.event_id())?
        .ok_or(DispatchError::CorruptJournal {
            cursor: None,
            field: "job.request",
        })?;
    let run = projection.turn_run(turn)?.or(event.run_id.clone());
    let mut result = match delegation {
        Some(delegation) => serde_json::to_value(delegation).expect("delegation fields serialize"),
        None => {
            let cwd = event
                .payload
                .get("context")
                .and_then(|context| context.get("cwd"))
                .cloned();
            serde_json::json!({
                "workspace": {"directory": cwd, "cwd": cwd},
                "objective": projection.turn_input(turn)?,
                "agent": turn.target_agent(),
                "parent_session": null,
            })
        }
    };
    result["id"] = Value::String(session.to_owned());
    result["session_id"] = Value::String(session.to_owned());
    result["context"] = match delegation {
        Some(delegation) => serde_json::to_value(delegation).expect("delegation fields serialize"),
        None => Value::Null,
    };
    result["status"] = Value::String(status.to_owned());
    result["queue_item_id"] = Value::String(turn.id().as_str().to_owned());
    result["run_id"] = run.clone().map(Value::String).unwrap_or(Value::Null);
    result["answer"] = Value::Null;
    result["questions"] = Value::Array(child_questions(dispatch, session)?);
    if let Some(run) = run {
        let events = projection.run_events(&run)?;
        if events
            .iter()
            .any(|event| event.event_type == crate::event_types::JOB_INTERRUPTED)
        {
            result["status"] = Value::String("interrupted".to_owned());
        } else if events
            .iter()
            .any(|event| event.event_type == crate::event_types::JOB_BLOCKED)
        {
            result["status"] = Value::String("blocked".to_owned());
        }
        if let Ok(Some(answer)) = crate::projection::completed_answer(&events) {
            result["answer"] = Value::String(answer.to_owned());
        }
    }
    if result["status"] == "running"
        && result["questions"].as_array().is_some_and(|questions| {
            questions
                .iter()
                .any(|question| question["answer"].is_null() && question["closed"] != true)
        })
    {
        result["status"] = Value::String("waiting".to_owned());
    }
    result["trace"] = Value::String(format!("ansi show {session} --json"));
    for event in projection.session_events(session)? {
        if event.event_type == crate::event_types::JOB_RESULT
            && event.payload.get("queue_item_id") == result.get("queue_item_id")
        {
            result["result"] = Value::Object(event.payload);
        }
    }
    Ok(result)
}

/// Lists delegated child setups that recorded preparation or setup failure
/// without a committed session-message request.
pub fn incomplete_delegations(
    dispatch: &dyn crate::JournalRead,
    children: &[crate::runtime_services::Delegation],
) -> Result<Vec<Value>, DispatchError> {
    let mut setups = BTreeMap::new();
    for event in dispatch.list_events(&EventFilter {
        event_type_prefix: Some(crate::event_types::JOB_PREFIX.to_owned()),
        ..EventFilter::default()
    })? {
        if event.event_type != crate::event_types::JOB_PREPARING
            && event.event_type != crate::event_types::JOB_SETUP_FAILED
        {
            continue;
        }
        let Some(id) = event
            .payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        if children.iter().any(|child| child.session_id == id) {
            continue;
        }
        let mut setup = Value::Object(event.payload);
        setup["status"] = Value::String("setup_failed".to_owned());
        setup["parent_session"] = event.session_id.map(Value::String).unwrap_or(Value::Null);
        setups.insert(id, setup);
    }
    Ok(setups.into_values().collect())
}
