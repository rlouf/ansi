//! The session facts a frontend states and the runtime records: shell
//! bindings, shell commands, names, and fresh session ids. Both the
//! interactive frontend and the runtime's session control build them, so
//! they live beneath both.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ansi_dispatch::{Dispatch, DispatchError};
use ansi_journal::{AppendOutcome, DraftEvent, Event};
use ansi_substrate::{Domain, Object, derive};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::host::timeline::{self, NAME_EVENT};
use crate::interpreter::SessionError;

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

/// Makes a shell binding resumable before its first model turn.
#[must_use]
pub fn shell_binding_event(session: &str, workspace: &Path, now: i64) -> Event {
    let workspace = fs::canonicalize(workspace).unwrap_or_else(|_error| workspace.to_path_buf());
    Event::from_draft(
        &format!("shell-bind-{session}"),
        now,
        DraftEvent {
            event_type: timeline::SHELL_BINDING_EVENT.to_owned(),
            source: "shell".to_owned(),
            payload: json!({"workspace": workspace})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            idempotency_key: Some(format!("shell-bind:{session}")),
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: None,
            turn_id: None,
        },
    )
}

/// Preserves one command lifecycle state without fabricating a model tool call.
#[must_use]
pub fn shell_command_event(session: &str, record: &ShellCommandRecord) -> Event {
    Event::from_draft(
        &format!("shell-command-{}-{}", record.id, record.outcome),
        record.completed_ms.unwrap_or(record.started_ms),
        DraftEvent {
            event_type: timeline::SHELL_COMMAND_EVENT.to_owned(),
            source: record.actor.clone(),
            payload: serde_json::to_value(record)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default(),
            idempotency_key: Some(format!("shell-command:{}:{}", record.id, record.outcome)),
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: None,
            turn_id: None,
        },
    )
}

/// Makes command capture durable before any prompt chooses to include it.
///
/// Command events reference immutable CAS records; other session facts retain
/// their existing journal representation. Objects are committed before events,
/// so a failed journal append can leave an unreferenced object, never a dangling
/// reference. Retries preserve the caller's event and execution identities.
///
/// # Examples
///
/// ```
/// let mut dispatch = ansi_dispatch::Dispatch::open_in_memory()?;
/// let event = ansi::host::shell_binding_event("session", std::path::Path::new("."), 1);
/// ansi::host::append_session_event(&mut dispatch, event)?;
/// # Ok::<(), ansi_dispatch::DispatchError>(())
/// ```
///
/// # Errors
///
/// Returns [`DispatchError`] for malformed command records, unavailable output
/// references, or failed object or journal persistence.
pub fn append_session_event(
    dispatch: &mut Dispatch,
    mut event: Event,
) -> Result<AppendOutcome, DispatchError> {
    if event.event_type != timeline::SHELL_COMMAND_EVENT {
        return dispatch.append_trusted_event(event);
    }
    let invalid = |field| DispatchError::InvalidLifecycleEvent {
        event_id: event.id.clone(),
        field,
    };
    let mut record: ShellCommandRecord =
        serde_json::from_value(Value::Object(event.payload.clone()))
            .map_err(|_error| invalid("command_record"))?;
    if record.id.is_empty() || record.outcome.is_empty() {
        return Err(invalid("execution_identity"));
    }
    if event.session_id.as_deref() != Some(record.session.as_str()) {
        return Err(invalid("session_id"));
    }
    if let Some(run_id) = &event.run_id {
        record.run_id = Some(run_id.clone());
    }
    if record.actor == "agent" && record.tool_call_id.is_none() {
        record.tool_call_id = event.caused_by.clone();
    }
    let mut objects = Vec::new();
    if let Some(output) = event.payload.get("output") {
        let output = Object {
            kind: "shell_output".to_owned(),
            schema: "ansi.shell_output.v1".to_owned(),
            data: output
                .as_object()
                .cloned()
                .ok_or_else(|| invalid("output"))?,
            links: Vec::new(),
        };
        let address = output
            .content_address()
            .map_err(|_error| invalid("output"))?
            .to_string();
        record.output_object_id = Some(address.clone());
        objects.push((address, output));
    } else if let Some(address) = &record.output_object_id {
        let output = dispatch
            .trace_object(address)?
            .ok_or_else(|| invalid("output_object_id"))?;
        if output.schema != "ansi.shell_output.v1" || output.kind != "shell_output" {
            return Err(invalid("output_object_id"));
        }
    }
    record.cursor = 0;
    record.object_id = None;
    let mut data = serde_json::to_value(&record)
        .map_err(|_error| invalid("command_record"))?
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("command_record"))?;
    data.remove("cursor");
    data.remove("object_id");
    let mut links = Vec::new();
    if let Some(address) = &record.output_object_id {
        links.push(address.clone());
    }
    let object = Object {
        kind: "shell_command".to_owned(),
        schema: "ansi.shell_command.v1".to_owned(),
        data,
        links,
    };
    let address = object
        .content_address()
        .map_err(|_error| invalid("command_record"))?
        .to_string();
    objects.push((address.clone(), object));
    let mut references = Vec::new();
    for (address, object) in &objects {
        references.push((address.as_str(), object));
    }
    dispatch.persist_trace(&references, &[])?;
    event.payload = json!({
        "id": record.id,
        "actor": record.actor,
        "session": record.session,
        "outcome": record.outcome,
        "object_id": address,
    })
    .as_object()
    .cloned()
    .ok_or_else(|| invalid("command_record"))?;
    dispatch.append_trusted_event(event)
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

/// Builds the fact that names a session, or clears its name when `name` is
/// `None`.
#[must_use]
pub fn session_name_event(session: &str, name: Option<&str>, now_ms: i64) -> Event {
    Event::from_draft(
        &format!("name_{}", Uuid::new_v4()),
        now_ms,
        DraftEvent {
            event_type: NAME_EVENT.to_owned(),
            source: "user".to_owned(),
            payload: json!({ "name": name })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            idempotency_key: None,
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: None,
            turn_id: None,
        },
    )
}

/// Mints an id for a new session, unique across processes and time.
pub(crate) fn fresh_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = derive(Domain::SessionName, identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
}
