//! Session identities and command records shared by readers and writers.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ansi_interpreter::SessionError;
use ansi_substrate::{Domain, derive};
use serde::{Deserialize, Serialize};

static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

/// Keeps executable history separate from proposals and unavailable outcomes.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ShellCommandRecord {
    /// Orders the latest retained state for incremental history import.
    #[serde(default)]
    pub cursor: u64,
    /// Addresses the immutable lifecycle state independently of prompt retention.
    #[serde(default)]
    pub object_id: Option<String>,
    /// Identifies one execution across lifecycle updates.
    pub id: String,
    /// Attributes the command to the human or agent.
    pub actor: String,
    /// Identifies the owning conversation.
    pub session: String,
    /// Preserves the agent execution's owning run when one exists.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Links agent execution to the actual tool call, never a synthetic human call.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Addresses captured output without embedding it in every history observation.
    #[serde(default)]
    pub output_object_id: Option<String>,
    /// Preserves the source actually submitted for execution.
    pub command: String,
    /// Preserves the execution directory independently of the project root.
    pub cwd: PathBuf,
    /// Records the request time until spawning, then the actual start time.
    pub started_ms: i64,
    /// Records completion when an outcome is available.
    pub completed_ms: Option<i64>,
    /// Preserves the shell status independently of the agent turn outcome.
    pub exit_code: Option<i32>,
    /// Distinguishes pending, running, completed, and interrupted execution.
    pub outcome: String,
    /// Prevents proposals and spawn failures from entering executable recall.
    pub executed: bool,
}

/// Checks a session name the way every entry point does: trimmed, 1 to 64
/// characters, none of them control characters.
pub fn validate_session_name(name: &str) -> Result<String, SessionError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(SessionError::invalid("session name cannot be empty"));
    }
    if name.chars().count() > 64 {
        return Err(SessionError::invalid(
            "session name cannot exceed 64 characters",
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(SessionError::invalid(
            "session name cannot contain control characters",
        ));
    }
    Ok(name.to_owned())
}

/// Mints an id for a new session, unique across processes and time.
pub fn fresh_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = derive(Domain::SessionName, identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
}
