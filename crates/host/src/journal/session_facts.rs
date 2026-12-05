//! Constructs and persists trusted facts only after runtime admission.
use ansi_dispatch::{Dispatch, DispatchError};
use ansi_journal::{AppendOutcome, DraftEvent, Event};
pub use ansi_session::session_facts::{
    ShellCommandRecord, fresh_session_id, validate_session_name,
};
use ansi_session::timeline::{self, NAME_EVENT};
use ansi_substrate::Object;
use serde_json::{Value, json};
use std::{fs, path::Path};
use uuid::Uuid;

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
/// let event = ansi_host::shell_binding_event("session", std::path::Path::new("."), 1);
/// ansi_host::append_session_event(&mut dispatch, event)?;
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
