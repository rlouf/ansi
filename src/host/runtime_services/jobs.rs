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
pub struct JobLimits {
    /// Prevents recursively delegated objectives from growing an unbounded tree.
    pub max_depth: usize,
    /// Bounds queued and waiting jobs as well as executing jobs.
    pub max_outstanding: usize,
    /// Reserves independent capacity for unrelated conversations.
    pub max_executing: usize,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            max_depth: 4,
            max_outstanding: 16,
            max_executing: 2,
        }
    }
}

impl JobLimits {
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

/// Keeps delegation lineage separate from transcript forks and process identities.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobContext {
    /// Remains addressable after the launching terminal disappears.
    pub id: String,
    /// Deduplicates a retried admission request.
    pub key: String,
    /// Receives the compact result without importing the child's transcript.
    pub parent_session: String,
    /// Owns the shared history and resource allowance.
    pub root_session: String,
    /// Preserves the supervision tree independently of native shell job numbers.
    pub parent_job: Option<String>,
    /// Cancels only children of the interrupted turn when the foreground continues.
    pub parent_run: Option<String>,
    /// Excludes incomplete and subsequent parent turns from the child's brief.
    pub parent_cursor: u64,
    /// Bounds recursive delegation before work becomes eligible.
    pub depth: usize,
    /// Records the root allowance before this child can execute.
    pub limits: JobLimits,
    /// Records the requested objective without relying on a shell's job label.
    pub objective: String,
    /// Pins code and instructions independently of later project reloads.
    pub revision_id: String,
    /// Retains the selected agent for attachment and follow-up.
    pub agent: String,
    /// Preserves the exact execution baseline and its isolated destination.
    pub workspace: crate::host::project_revision::JobWorkspace,
    /// Wakes the originating shell's conditional history import.
    pub history_notice: Option<PathBuf>,
    /// Prevents a pipeline filter from silently switching to interactive input.
    pub strict_filter: bool,
}

pub(crate) fn job_questions(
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
        if event.event_type == "ansi.job.question" {
            questions.insert(id.to_owned(), Value::Object(event.payload));
        } else if event.event_type == "ansi.job.answer" {
            if let Some(question) = questions.get_mut(id) {
                question["answer"] = Value::Object(event.payload);
            }
        } else if event.event_type == "ansi.job.input_claimed"
            && let Some(question) = questions.get_mut(id)
        {
            question["owner"] = Value::Object(event.payload);
        } else if event.event_type == "ansi.job.question_closed"
            && let Some(question) = questions.get_mut(id)
        {
            question["closed"] = Value::Bool(true);
        }
    }
    Ok(questions.into_values().collect())
}

pub(crate) fn job_contexts(
    dispatch: &dyn crate::host::JournalRead,
) -> Result<Vec<JobContext>, DispatchError> {
    let mut jobs = BTreeMap::new();
    for event in dispatch.list_events(&EventFilter {
        event_type: Some("session.message.requested".to_owned()),
        ..EventFilter::default()
    })? {
        let Some(job) = job_context_of(&event)? else {
            continue;
        };
        jobs.entry(job.id.clone()).or_insert(job);
    }
    Ok(jobs.into_values().collect())
}

/// Reads the job a session request admitted, when the request was a job's.
pub(crate) fn job_context_of(
    event: &ansi_journal::Event,
) -> Result<Option<JobContext>, DispatchError> {
    if event.event_type != "session.message.requested" {
        return Ok(None);
    }
    let Some(context) = event.payload.get("context") else {
        return Ok(None);
    };
    if context.get("mode").and_then(Value::as_str) != Some("job") {
        return Ok(None);
    }
    let job: JobContext = serde_json::from_value(context["job"].clone()).map_err(|_error| {
        DispatchError::CorruptJournal {
            cursor: event.cursor,
            field: "job.context",
        }
    })?;
    Ok(Some(job))
}

pub(crate) fn job_status(dispatch: &Dispatch, job: &JobContext) -> Result<Value, DispatchError> {
    let projection = crate::host::projection::Projection::new(dispatch);
    let turns = projection.turns(&job.id)?;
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
    let run = projection.turn_run(turn)?.or(event.run_id);
    let mut result = serde_json::to_value(job).expect("job fields serialize");
    result["context"] = serde_json::to_value(job).expect("job fields serialize");
    result["status"] = Value::String(status.to_owned());
    result["queue_item_id"] = Value::String(turn.id().as_str().to_owned());
    result["run_id"] = run.clone().map(Value::String).unwrap_or(Value::Null);
    result["answer"] = Value::Null;
    result["questions"] = Value::Array(job_questions(dispatch, &job.id)?);
    if let Some(run) = run {
        let events = projection.run_events(&run)?;
        if events
            .iter()
            .any(|event| event.event_type == "ansi.job.interrupted")
        {
            result["status"] = Value::String("interrupted".to_owned());
        } else if events
            .iter()
            .any(|event| event.event_type == "ansi.job.blocked")
        {
            result["status"] = Value::String("blocked".to_owned());
        }
        if let Ok(Some(answer)) = crate::host::projection::completed_answer(&events) {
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
    result["trace"] = Value::String(format!("ansi sessions show {} --json", job.id));
    for event in projection.session_events(&job.id)? {
        if event.event_type == "ansi.job.result"
            && event.payload.get("queue_item_id") == result.get("queue_item_id")
        {
            result["result"] = Value::Object(event.payload);
        }
    }
    Ok(result)
}
