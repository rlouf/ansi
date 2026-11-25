//! Durable workspace delivery lifecycle inputs and read models.
//!
//! When an agent declares `writes:`, the runtime forks a staged workspace
//! before running the agent and records `runtime.delivery.prepared` in the
//! journal. Once the turn ends, the delivery transitions to `merged`,
//! `conflicted` (preserving the stage for human resolution), or `aborted`.
//! Keeping these facts in Dispatch lets startup recovery reconcile crashes
//! between workspace landing and journal commit.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::identity::{QueueItemId, RunId, SessionId};
use crate::state::StateParseError;

/// Describes every durable workspace delivery state.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    /// The staged workspace was forked and is ready for execution or landing.
    Prepared,
    /// Staged edits validated and landed cleanly under the configured policy.
    Merged,
    /// Landing failed with a write-scope violation or merge conflict; the
    /// stage is preserved on disk for inspection or `ansi attach`.
    Conflicted,
    /// The run failed, was cancelled, or was abandoned on crash recovery and
    /// its stage was discarded.
    Aborted,
}

impl DeliveryStatus {
    /// Reports whether transitioning from `previous` to `current` is legal.
    pub fn can_transition(previous: Option<DeliveryStatus>, current: DeliveryStatus) -> bool {
        match previous {
            None => current == DeliveryStatus::Prepared,
            Some(DeliveryStatus::Prepared) => matches!(
                current,
                DeliveryStatus::Merged | DeliveryStatus::Conflicted | DeliveryStatus::Aborted
            ),
            Some(DeliveryStatus::Merged | DeliveryStatus::Conflicted | DeliveryStatus::Aborted) => {
                false
            }
        }
    }
}

impl fmt::Display for DeliveryStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            DeliveryStatus::Prepared => "prepared",
            DeliveryStatus::Merged => "merged",
            DeliveryStatus::Conflicted => "conflicted",
            DeliveryStatus::Aborted => "aborted",
        };
        formatter.write_str(text)
    }
}

impl FromStr for DeliveryStatus {
    type Err = StateParseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "prepared" => Ok(DeliveryStatus::Prepared),
            "merged" => Ok(DeliveryStatus::Merged),
            "conflicted" => Ok(DeliveryStatus::Conflicted),
            "aborted" => Ok(DeliveryStatus::Aborted),
            _ => Err(StateParseError::new("delivery", text)),
        }
    }
}

/// Describes one durable workspace delivery read model projected from
/// `runtime.delivery.*` journal events.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Delivery {
    pub(crate) delivery_id: String,
    pub(crate) queue_item_id: QueueItemId,
    pub(crate) event_id: String,
    pub(crate) target_agent: String,
    pub(crate) session_id: Option<SessionId>,
    pub(crate) run_id: Option<RunId>,
    pub(crate) stage_id: String,
    pub(crate) stage_path: String,
    pub(crate) base_path: String,
    pub(crate) landing_policy: String,
    pub(crate) status: DeliveryStatus,
    pub(crate) commit_sha: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) files: Vec<String>,
    pub(crate) conflict_paths: Vec<String>,
    pub(crate) error: Option<String>,
    pub(crate) updated_at: i64,
}

impl Delivery {
    /// Returns the unique delivery identifier (also written to `Ansi-Delivery` Git trailers).
    pub fn delivery_id(&self) -> &str {
        &self.delivery_id
    }

    /// Returns the queue item this delivery belongs to.
    pub fn queue_item_id(&self) -> &QueueItemId {
        &self.queue_item_id
    }

    /// Returns the triggering event id.
    pub fn event_id(&self) -> &str {
        &self.event_id
    }

    /// Returns the target agent slug.
    pub fn target_agent(&self) -> &str {
        &self.target_agent
    }

    /// Returns the session id when present.
    pub fn session_id(&self) -> Option<&SessionId> {
        self.session_id.as_ref()
    }

    /// Returns the run id when present.
    pub fn run_id(&self) -> Option<&RunId> {
        self.run_id.as_ref()
    }

    /// Returns the `stagefs` stage identifier.
    pub fn stage_id(&self) -> &str {
        &self.stage_id
    }

    /// Returns the filesystem path to the staged working tree (`work/`).
    pub fn stage_path(&self) -> &str {
        &self.stage_path
    }

    /// Returns the canonical base workspace directory path.
    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    /// Returns the configured landing policy (`staged`, `apply`, `commit`, `branch`).
    pub fn landing_policy(&self) -> &str {
        &self.landing_policy
    }

    /// Returns the current lifecycle status.
    pub fn status(&self) -> DeliveryStatus {
        self.status
    }

    /// Returns the landed Git commit SHA when landed via Git.
    pub fn commit_sha(&self) -> Option<&str> {
        self.commit_sha.as_deref()
    }

    /// Returns the target or created Git branch name when applicable.
    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    /// Returns the sorted repository-relative paths touched by a merged delivery.
    pub fn files(&self) -> &[String] {
        &self.files
    }

    /// Returns the conflicting or out-of-scope paths for a conflicted delivery.
    pub fn conflict_paths(&self) -> &[String] {
        &self.conflict_paths
    }

    /// Returns the diagnostic message for a conflicted or aborted delivery.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Returns the Unix millisecond timestamp of the latest delivery transition.
    pub fn updated_at(&self) -> i64 {
        self.updated_at
    }
}

/// Carries the fields recorded when a staged workspace delivery is prepared.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryPrepared {
    /// Unique delivery identifier.
    pub delivery_id: String,
    /// Queue item owning this run.
    pub queue_item_id: QueueItemId,
    /// Triggering event id.
    pub event_id: String,
    /// Agent slug executing the run.
    pub target_agent: String,
    /// Session id for the run.
    pub session_id: Option<SessionId>,
    /// Run id for the attempt.
    pub run_id: Option<RunId>,
    /// `stagefs` 12-hex stage identifier.
    pub stage_id: String,
    /// Filesystem path to the staged `work/` tree.
    pub stage_path: String,
    /// Canonical base workspace path.
    pub base_path: String,
    /// Resolved landing policy (`staged`, `apply`, `commit`, or `branch`).
    pub landing_policy: String,
    /// Target Git branch when landing policy is `commit` or `branch`.
    pub branch: Option<String>,
}

/// Carries the fields recorded when a prepared delivery lands cleanly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryMerged {
    /// Delivery identifier matching the prior `prepared` fact.
    pub delivery_id: String,
    /// Landed Git commit SHA when applicable.
    pub commit_sha: Option<String>,
    /// Landed Git branch when applicable.
    pub branch: Option<String>,
    /// Sorted repository-relative paths touched by the delivery.
    pub files: Vec<String>,
}

/// Carries the fields recorded when a prepared delivery hits a conflict or
/// write-scope violation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryConflicted {
    /// Delivery identifier matching the prior `prepared` fact.
    pub delivery_id: String,
    /// Conflicting or out-of-scope repository-relative paths.
    pub conflict_paths: Vec<String>,
    /// Human-readable conflict or scope error diagnostic.
    pub error: String,
}

/// Carries the fields recorded when a prepared delivery is aborted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeliveryAborted {
    /// Delivery identifier matching the prior `prepared` fact.
    pub delivery_id: String,
    /// Reason the stage was discarded.
    pub reason: String,
}
