//! Projects durable delegation facts and limits.

use std::collections::BTreeMap;
use std::path::PathBuf;

use ansi_dispatch::DispatchError;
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

/// Chooses what the runtime tells a child about the session that admitted it.
///
/// The mode narrows down a tree and never widens: a session admitted with
/// [`ParentContext::Explicit`] hands its own children explicit context too.
///
/// # Examples
///
/// ```
/// use ansi_session::delegation::ParentContext;
///
/// let explicit: ParentContext = serde_json::from_str("\"explicit\"")?;
/// assert_eq!(ParentContext::Brief.narrowed_to(Some(explicit)), Ok(explicit));
/// assert_eq!(explicit.narrowed_to(None), Ok(explicit));
/// assert!(explicit.narrowed_to(Some(ParentContext::Brief)).is_err());
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentContext {
    /// Sends the automatic brief: the parent's latest completed turns, the
    /// commands a person ran in it, and where its history can be read.
    #[default]
    Brief,
    /// Sends only what the admission names: the objective, `stdin` and
    /// structured `input`.
    Explicit,
}

impl ParentContext {
    /// Reports whether this is the brief, which a stored request leaves
    /// unstated so that it reads as it did before the choice existed.
    #[must_use]
    pub fn is_brief(&self) -> bool {
        matches!(self, Self::Brief)
    }

    /// Returns the mode of a child admitted by a session that was itself
    /// admitted under `self`: what the admission asks for, or the session's
    /// own mode when it asks for nothing.
    ///
    /// # Errors
    ///
    /// Returns the refusal when the admission asks for more than the
    /// admitting session was given.
    pub fn narrowed_to(self, requested: Option<Self>) -> Result<Self, &'static str> {
        match (self, requested) {
            (Self::Explicit, Some(Self::Brief)) => Err(
                "a session admitted with explicit parent context cannot hand its children the parent brief",
            ),
            (inherited, requested) => Ok(requested.unwrap_or(inherited)),
        }
    }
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
    /// Zero when the child was admitted without one.
    pub parent_cursor: u64,
    /// Records what the child was told of its parent. Requests stored before
    /// the choice existed leave it out, and they sent the brief.
    #[serde(default, skip_serializing_if = "ParentContext::is_brief")]
    pub parent_context: ParentContext,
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
    for event in dispatch.delegation_candidates()? {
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
