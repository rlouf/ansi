//! Typed journal and namespace contracts shared by clients and the runtime.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub mod delegation;
pub mod event_types;
pub mod journal_read;
pub mod projection;
pub mod session_facts;
pub mod session_index;
pub mod session_request;
pub mod timeline;
pub use journal_read::JournalRead;
pub use projection::Projection;
pub use session_facts::{
    ShellCommandRecord, append_session_event, session_name_event, shell_binding_event,
    shell_command_event, validate_session_name,
};
pub use session_index::{Selection, SessionIndexEntry, select_session, session_index};
pub use session_request::{SessionEnvelope, SessionRequest};
/// Reports one transient observation from an active agent run.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct AgentProgress {
    /// Durable queue item that owns this run.
    pub queue_item_id: String,
    /// Active agent slug.
    pub agent_slug: String,
    /// Resolved durable session.
    pub session_id: String,
    /// Active invocation run.
    pub run_id: String,
    /// Transient model observation.
    pub observation: ansi_agent::Observation,
}

/// Reports durable work that the runtime can observe.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct RuntimeStatus {
    /// Identifies the latest local wake epoch.
    pub wake_epoch: u64,
    /// Counts queue items by durable lifecycle state.
    pub queue: BTreeMap<String, usize>,
    /// Counts active agent executions.
    pub active_agents: usize,
    /// States the configured agent execution capacity.
    pub agent_capacity: usize,
    /// Counts active waits.
    pub active_waits: usize,
    /// Counts pending deferred publications.
    pub pending_publications: usize,
    /// Contains the next durable maintenance deadline when one exists.
    pub next_deadline_ms: Option<i64>,
}

/// Keeps maintenance failures observable when the database cannot answer status queries.
///
/// # Examples
///
/// ```
/// let health = ansi_session::RuntimeHealth::default();
/// assert!(health.error.is_none());
/// assert!(health.retry_delay_ms.is_none());
/// ```
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeHealth {
    /// Describes the operation and cause of the unresolved maintenance failure.
    pub error: Option<String>,
    /// Reports the delay selected for the pending retry, rather than a countdown.
    pub retry_delay_ms: Option<u64>,
}

pub mod invocation;
pub use invocation::InvocationContext;

/// Identifies the layout served by the root and session directories.
pub const NAMESPACE_VERSION: &str = "ansi-namespace-v1";

/// Shared Plan 9 OS environment summary injected into external runner prompts.
pub const PLAN9_RUNNER_GUIDE: &str = "You are running inside an ANSI Plan 9 OS (a sandboxed Linux micro-VM with no general internet access; provider credentials stay on the host). Everything is a file mounted at `/`.\n\
- You start at `/`. Read `/help` for the runtime map and `/workspace/AGENTS.md` (when present) for project instructions.\n\
- Project files live at `/workspace` (read/write); build caches live at `/cache`.\n\
- Unified tools & MCP plugins: inspect `/tools/help` (and `/tools/<plugin>/help`) and run granted tools directly as `/tools/<plugin>/<tool> --flag value` (pass `--help` or `--describe` for usage).\n\
- Skills: inspect `/skills/help` and read `/skills/<name>/SKILL.md`.\n\
- Events: inspect `/events/help` and `/events/trigger.json`; run `/events/publish --help` to stage downstream events.\n\
- Peer agents: inspect `/sessions/help`; run `/sessions/spawn --help` to delegate and read `/sessions/<id>/turns/<n>/answer` to wait.\n\
- Host UTC clock: read `/now`.";
