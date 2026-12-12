//! Projects durable delegation facts and limits.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ansi_dispatch::DispatchError;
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

// Historical public paths used by embedders.
pub use crate::summary::{
    SessionStatus, SessionSummary, delegated_session_status, session_status, session_summary,
    waiting_on,
};
