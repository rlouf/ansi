//! The facts a frontend states about a session through its `ctl`: its
//! name, a fork of one of its turns, the shell bound to it, a command that
//! shell ran, and the recovery of calls a crash left without a result. Each
//! is checked here, where the journal is, so no client writes a session
//! fact the runtime did not judge.

use super::*;
use crate::host::Projection;
use crate::host::interactive::{
    ShellCommandRecord, fresh_session_id, session_name_event, shell_binding_event,
    shell_command_event, validate_session_name,
};
use crate::host::projection::{TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT};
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

/// Finishes what a crash left open in `session`, when nothing runs in it:
/// an agent command without an outcome is recorded as unknown, and a tool
/// call without a result as interrupted. Nothing is re-run. The reply names
/// the interrupted calls so the person can be told.
pub(super) fn recover_session(
    dispatch: &mut Dispatch,
    session: &str,
) -> Result<Value, RuntimeError> {
    let running = session
        .parse::<ansi_dispatch::SessionId>()
        .ok()
        .and_then(|id| dispatch.session_status(&id).ok())
        .is_some_and(|status| status.active_run_id().is_some());
    if running {
        return Ok(serde_json::json!({"interrupted": []}));
    }
    let (started, records) = {
        let projection = Projection::new(dispatch);
        let mut started: BTreeMap<String, Event> = BTreeMap::new();
        for event in projection.session_events(session)? {
            let Some(call_id) = event.payload.get("tool_call_id").and_then(Value::as_str) else {
                continue;
            };
            if event.event_type == TOOL_STARTED_EVENT {
                started.insert(call_id.to_owned(), event.clone());
            }
            if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
                started.remove(call_id);
            }
        }
        (started, projection.shell_commands(session, 0)?)
    };
    let now = current_time_ms()?;
    for mut record in records {
        if record.actor != "agent" || record.completed_ms.is_some() {
            continue;
        }
        record.completed_ms = Some(now);
        record.outcome = if record.executed {
            "unknown"
        } else {
            "not_executed"
        }
        .to_owned();
        crate::host::append_session_event(dispatch, shell_command_event(session, &record))?;
    }
    let mut interrupted = Vec::new();
    for (call_id, call) in started {
        let name = call
            .payload
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_owned();
        let mut payload = serde_json::json!({
            "tool_call_id": call_id,
            "name": name,
            "status": "interrupted",
            "result": {
                "ok": false,
                "error": {
                    "code": "interrupted",
                    "message": "the session ended before this call returned; its outcome is unknown",
                },
            },
            "_timeline_type": "tool_result",
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        if let Some(capability_id) = call.payload.get("capability_id") {
            payload.insert("capability_id".to_owned(), capability_id.clone());
        }
        dispatch.append_trusted_event(Event::from_draft(
            &next_event_id("interrupted"),
            now,
            DraftEvent {
                event_type: TOOL_FAILED_EVENT.to_owned(),
                source: "ansi".to_owned(),
                payload,
                idempotency_key: None,
                caused_by: Some(call.id.clone()),
                session_id: call.session_id.clone(),
                run_id: call.run_id.clone(),
                turn_id: call.turn_id.clone(),
            },
        ))?;
        interrupted.push(name);
    }
    Ok(serde_json::json!({"interrupted": interrupted}))
}
