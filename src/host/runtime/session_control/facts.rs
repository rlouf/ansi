//! The facts a frontend states about a session through its `ctl`: its
//! name, a fork of one of its turns, the shell bound to it, and a command
//! that shell ran. Each is checked here, where the journal is, so no client
//! writes a session fact the runtime did not judge.

use super::*;
use crate::host::Projection;
use crate::host::session_facts::{
    ShellCommandRecord, fresh_session_id, session_name_event, shell_binding_event,
    shell_command_event, validate_session_name,
};
use crate::host::timeline::FORK_EVENT;

/// Names `session`, or clears its name when `name` is null. A name another
/// session carries is refused; the actor judges every name, so two clients
/// cannot take the same one.
pub(super) fn name_session(
    dispatch: &mut Dispatch,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let name = match params.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(
            validate_session_name(name).map_err(|error| RuntimeError::new(error.to_string()))?,
        ),
        Some(_other) => return Err(RuntimeError::new("a session name is a string or null")),
    };
    if let Some(name) = &name {
        let taken = Projection::new(dispatch)
            .session_names()?
            .into_iter()
            .any(|(id, held)| id != session && held == *name);
        if taken {
            return Err(RuntimeError::new(format!(
                "session name {name} is already in use"
            )));
        }
    }
    dispatch.append_trusted_event(session_name_event(
        session,
        name.as_deref(),
        current_time_ms()?,
    ))?;
    Ok(serde_json::json!({"session": session, "name": name}))
}

/// Forks `session` at one of its turns: the fork's history is the parent's
/// up to that turn's last event, and the reply names the new session.
pub(super) fn fork_session(
    dispatch: &mut Dispatch,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let number = params
        .get("turn")
        .and_then(Value::as_u64)
        .ok_or_else(|| RuntimeError::new("a fork names a turn number"))?;
    let (item, mut parent_cursor) = {
        let projection = Projection::new(dispatch);
        let item = projection
            .turn(session, number)?
            .ok_or_else(|| RuntimeError::new(format!("turn {number} does not exist")))?;
        let mut cursor = 0;
        if let Some(run) = projection.turn_run(&item)? {
            for event in projection.run_events(&run)? {
                cursor = cursor.max(event.cursor.unwrap_or(0));
            }
        }
        (item, cursor)
    };
    if let Some(event) = dispatch.get_event(item.event_id())? {
        parent_cursor = parent_cursor.max(event.cursor.unwrap_or(0));
    }
    let fork = fresh_session_id();
    dispatch.append_trusted_event(Event::from_draft(
        &next_event_id("fork"),
        current_time_ms()?,
        DraftEvent {
            event_type: FORK_EVENT.to_owned(),
            source: "user".to_owned(),
            payload: serde_json::json!({
                "parent_session": session,
                "parent_cursor": parent_cursor,
                "turn": number,
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
            idempotency_key: None,
            caused_by: Some(item.event_id().to_owned()),
            session_id: Some(fork.clone()),
            run_id: None,
            turn_id: None,
        },
    ))?;
    Ok(serde_json::json!({"session": fork}))
}

/// Binds a shell to `session` in `workspace`, so the session is resumable
/// before its first turn.
pub(super) fn bind_shell(
    dispatch: &mut Dispatch,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let workspace = child_field(params, "workspace")?;
    if !Path::new(workspace).is_absolute() {
        return Err(RuntimeError::new("a shell binds to an absolute workspace"));
    }
    let event = shell_binding_event(session, Path::new(workspace), current_time_ms()?);
    let workspace = event.payload.get("workspace").cloned();
    dispatch.append_trusted_event(event)?;
    Ok(serde_json::json!({"session": session, "workspace": workspace}))
}

/// Records one state of a command the session's shell ran.
pub(super) fn record_shell_command(
    dispatch: &mut Dispatch,
    session: &str,
    params: &Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let record = params
        .get("record")
        .cloned()
        .ok_or_else(|| RuntimeError::new("a command carries its record"))?;
    let record: ShellCommandRecord = serde_json::from_value(record)
        .map_err(|error| RuntimeError::new(format!("invalid command record: {error}")))?;
    if record.session != session {
        return Err(RuntimeError::new("the record names another session"));
    }
    let outcome =
        crate::host::append_session_event(dispatch, shell_command_event(session, &record))?;
    Ok(serde_json::json!({"event_id": outcome.event.id, "inserted": outcome.inserted}))
}
