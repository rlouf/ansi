//! Projects wait and deferred-publication events into their tables.
//!
//! Live writes and projection rebuilds share this path, so replay reproduces
//! the rows the original writes left.

use std::str::FromStr;

use ansi_journal::Event;
use jiff::Timestamp;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::dispatch::{DeferredPublicationStatus, WaitArm, WaitMode, WaitStatus};
use crate::identity::{QueueItemId, RunId, SessionId};
use crate::sqlite::attempts::MAX_WAIT_ARMS;
use crate::sqlite::{
    DispatchError, database_error, invalid_lifecycle, optional_payload_string,
    required_payload_object, required_runtime_id, validate_optional_runtime_id,
};

pub(in crate::sqlite) fn index_wait(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    match event.event_type.as_str() {
        "runtime.wait.created" => index_wait_created(connection, event),
        "runtime.wait.matched" => index_wait_terminal(connection, event, WaitStatus::Matched),
        "runtime.wait.timed_out" => index_wait_terminal(connection, event, WaitStatus::TimedOut),
        "runtime.wait.cancelled" => index_wait_terminal(connection, event, WaitStatus::Cancelled),
        _ => Err(invalid_lifecycle(event, "event_type")),
    }
}

fn index_wait_created(connection: &Connection, event: &Event) -> Result<(), DispatchError> {
    let handle = required_runtime_id(event, "handle")?;
    let agent_id = required_runtime_id(event, "agent_id")?;
    let session_id = required_runtime_id(event, "session_id")?;
    SessionId::from_str(&session_id).map_err(|_error| invalid_lifecycle(event, "session_id"))?;
    if event.session_id.as_deref() != Some(session_id.as_str()) {
        return Err(invalid_lifecycle(event, "session_id"));
    }
    let event_type = required_runtime_id(event, "event_type")?;
    if event_type.starts_with("runtime.") {
        return Err(invalid_lifecycle(event, "event_type"));
    }
    let fields = required_payload_object(event, "fields")?;
    let fields_json =
        serde_json::to_string(&fields).map_err(|_error| invalid_lifecycle(event, "fields"))?;
    let where_json = match event.payload.get("where") {
        None => "{}".to_owned(),
        Some(filter @ Value::Object(_)) => {
            serde_json::to_string(filter).map_err(|_error| invalid_lifecycle(event, "where"))?
        }
        Some(_) => return Err(invalid_lifecycle(event, "where")),
    };
    let deadline_ms = optional_payload_string(event, "deadline")?
        .map(|deadline| lifecycle_timestamp_ms(event, "deadline", &deadline))
        .transpose()?;
    let source_queue_item_id = required_runtime_id(event, "source_queue_item_id")?;
    QueueItemId::from_str(&source_queue_item_id)
        .map_err(|_error| invalid_lifecycle(event, "source_queue_item_id"))?;
    let project_revision = optional_payload_string(event, "project_revision")?;
    validate_optional_runtime_id(event, "project_revision", project_revision.as_deref())?;
    let created_cursor = event
        .cursor
        .and_then(|cursor| i64::try_from(cursor).ok())
        .ok_or_else(|| invalid_lifecycle(event, "cursor"))?;
    // A wait recorded before `from_cursor` existed listens from its own
    // creation, as it did then.
    let from_cursor = match event.payload.get("from_cursor") {
        None => created_cursor,
        Some(value) => value
            .as_i64()
            .filter(|from| (0..=created_cursor).contains(from))
            .ok_or_else(|| invalid_lifecycle(event, "from_cursor"))?,
    };
    let first = WaitArm {
        event_type: event_type.clone(),
        fields,
        filter: match serde_json::from_str(&where_json) {
            Ok(Value::Object(filter)) => filter,
            _ => return Err(invalid_lifecycle(event, "where")),
        },
        from_cursor: None,
    };
    let (arms, mode) = wait_arms(event, first)?;
    // No arm listens from beyond the wait's own creation.
    if arms.iter().any(|arm| {
        arm.from_cursor
            .is_some_and(|from| i64::try_from(from).map_or(true, |from| from > created_cursor))
    }) {
        return Err(invalid_lifecycle(event, "arms"));
    }
    let arms_json =
        serde_json::to_string(&arms).map_err(|_error| invalid_lifecycle(event, "arms"))?;
    // A session holds one wait. A turn that ran while the session was parked,
    // and ends on a wait of its own, replaces the older one: it ends as
    // cancelled, with the new wait's creation as the fact that ended it.
    connection
        .execute(
            "UPDATE waits
             SET status = 'cancelled', terminal_event_id = ?1, updated_at = ?2
             WHERE session_id = ?3 AND status = 'active'",
            params![&event.id, event.timestamp_ms, session_id],
        )
        .map_err(|database| database_error("replace older wait", database))?;
    connection
        .execute(
            "INSERT INTO waits (
                handle, agent_id, session_id, event_type, fields_json,
                deadline_ms, source_queue_item_id, project_revision,
                created_event_id, status, matched_event_id,
                terminal_event_id, updated_at, where_json,
                from_cursor, created_cursor, arms_json, mode, source_run_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                       'active', NULL, NULL, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                handle,
                agent_id,
                session_id,
                event_type,
                fields_json,
                deadline_ms,
                source_queue_item_id,
                project_revision,
                &event.id,
                event.timestamp_ms,
                where_json,
                from_cursor,
                created_cursor,
                arms_json,
                mode.as_str(),
                &event.run_id,
            ],
        )
        .map_err(|database| database_error("project wait creation", database))?;
    Ok(())
}

/// Reads the arms and mode of a created wait.
///
/// An event without `arms` is one arm, the one its top-level fields
/// describe, in mode `any`. An event with `arms` lists every arm; its first
/// must be the one at the top, and none may listen to runtime events.
fn wait_arms(event: &Event, first: WaitArm) -> Result<(Vec<WaitArm>, WaitMode), DispatchError> {
    let mode = match event.payload.get("mode") {
        None => WaitMode::Any,
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_error| invalid_lifecycle(event, "mode"))?,
    };
    let Some(listed) = event.payload.get("arms") else {
        if mode != WaitMode::Any {
            return Err(invalid_lifecycle(event, "mode"));
        }
        return Ok((vec![first], mode));
    };
    let arms: Vec<WaitArm> = serde_json::from_value(listed.clone())
        .map_err(|_error| invalid_lifecycle(event, "arms"))?;
    // The first arm is the one at the top of the payload; only its
    // listening position, which the top has no place for, may differ.
    let top = arms.first().map(|arm| WaitArm {
        from_cursor: None,
        ..arm.clone()
    });
    if arms.len() > MAX_WAIT_ARMS || top.as_ref() != Some(&first) {
        return Err(invalid_lifecycle(event, "arms"));
    }
    if arms
        .iter()
        .any(|arm| arm.event_type.is_empty() || arm.event_type.starts_with("runtime."))
    {
        return Err(invalid_lifecycle(event, "arms"));
    }
    Ok((arms, mode))
}

fn index_wait_terminal(
    connection: &Connection,
    event: &Event,
    status: WaitStatus,
) -> Result<(), DispatchError> {
    let handle = required_runtime_id(event, "handle")?;
    let matched_event_id = if status == WaitStatus::Matched {
        Some(required_runtime_id(event, "matched_event_id")?)
    } else {
        None
    };
    if matched_event_id
        .as_deref()
        .is_some_and(|matched_event_id| event.caused_by.as_deref() != Some(matched_event_id))
    {
        return Err(invalid_lifecycle(event, "matched_event_id"));
    }
    let changed = connection
        .execute(
            "UPDATE waits
             SET status = ?1, matched_event_id = ?2,
                 terminal_event_id = ?3, updated_at = ?4
             WHERE handle = ?5 AND status = 'active'",
            params![
                wait_status_str(status),
                matched_event_id,
                &event.id,
                event.timestamp_ms,
                handle,
            ],
        )
        .map_err(|database| database_error("project wait terminal", database))?;
    if changed != 1 {
        return Err(invalid_lifecycle(event, "handle"));
    }
    if status == WaitStatus::Cancelled {
        return Ok(());
    }
    super::mailbox::consume_delivered(connection, event)
}

pub(in crate::sqlite) fn index_deferred_publication(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    match event.event_type.as_str() {
        "runtime.deferred_publication.created" => {
            index_deferred_publication_created(connection, event)
        }
        "runtime.deferred_publication.published" => index_deferred_publication_terminal(
            connection,
            event,
            DeferredPublicationStatus::Published,
        ),
        "runtime.deferred_publication.cancelled" => index_deferred_publication_terminal(
            connection,
            event,
            DeferredPublicationStatus::Cancelled,
        ),
        _ => Err(invalid_lifecycle(event, "event_type")),
    }
}

fn index_deferred_publication_created(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let handle = required_runtime_id(event, "handle")?;
    let event_type = required_runtime_id(event, "event_type")?;
    if event_type.starts_with("runtime.") {
        return Err(invalid_lifecycle(event, "event_type"));
    }
    let payload = required_payload_object(event, "payload")?;
    let payload_json =
        serde_json::to_string(&payload).map_err(|_error| invalid_lifecycle(event, "payload"))?;
    let publish_at = required_runtime_id(event, "publish_at")?;
    let publish_at_ms = lifecycle_timestamp_ms(event, "publish_at", &publish_at)?;
    let source_agent_id = required_runtime_id(event, "source_agent_id")?;
    let source_queue_item_id = required_runtime_id(event, "source_queue_item_id")?;
    QueueItemId::from_str(&source_queue_item_id)
        .map_err(|_error| invalid_lifecycle(event, "source_queue_item_id"))?;
    let position = required_nonnegative_u64(event, "position")?;
    let position =
        i64::try_from(position).map_err(|_error| invalid_lifecycle(event, "position"))?;
    let source_session_id = optional_payload_string(event, "source_session_id")?;
    if source_session_id != event.session_id {
        return Err(invalid_lifecycle(event, "source_session_id"));
    }
    if let Some(session_id) = &source_session_id {
        SessionId::from_str(session_id)
            .map_err(|_error| invalid_lifecycle(event, "source_session_id"))?;
    }
    if let Some(run_id) = &event.run_id {
        RunId::from_str(run_id).map_err(|_error| invalid_lifecycle(event, "source_run_id"))?;
    }
    connection
        .execute(
            "INSERT INTO deferred_publications (
                handle, event_type, payload_json, publish_at_ms,
                source_agent_id, source_session_id, source_run_id,
                source_queue_item_id, position, created_event_id, status,
                published_event_id, terminal_event_id, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                       'pending', NULL, NULL, ?11)",
            params![
                handle,
                event_type,
                payload_json,
                publish_at_ms,
                source_agent_id,
                source_session_id,
                event.run_id.as_deref(),
                source_queue_item_id,
                position,
                &event.id,
                event.timestamp_ms,
            ],
        )
        .map_err(|database| database_error("project deferred publication creation", database))?;
    Ok(())
}

fn index_deferred_publication_terminal(
    connection: &Connection,
    event: &Event,
    status: DeferredPublicationStatus,
) -> Result<(), DispatchError> {
    let handle = required_runtime_id(event, "handle")?;
    let published_event_id = if status == DeferredPublicationStatus::Published {
        Some(required_runtime_id(event, "published_event_id")?)
    } else {
        None
    };
    if published_event_id
        .as_deref()
        .is_some_and(|published_event_id| event.caused_by.as_deref() != Some(published_event_id))
    {
        return Err(invalid_lifecycle(event, "published_event_id"));
    }
    let changed = connection
        .execute(
            "UPDATE deferred_publications
             SET status = ?1, published_event_id = ?2,
                 terminal_event_id = ?3, updated_at = ?4
             WHERE handle = ?5 AND status IN ('pending', 'claimed')",
            params![
                deferred_publication_status_str(status),
                published_event_id,
                &event.id,
                event.timestamp_ms,
                handle,
            ],
        )
        .map_err(|database| database_error("project deferred publication terminal", database))?;
    if changed != 1 {
        return Err(invalid_lifecycle(event, "handle"));
    }
    Ok(())
}

fn required_nonnegative_u64(event: &Event, field: &'static str) -> Result<u64, DispatchError> {
    event
        .payload
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid_lifecycle(event, field))
}

fn lifecycle_timestamp_ms(
    event: &Event,
    field: &'static str,
    value: &str,
) -> Result<i64, DispatchError> {
    let timestamp = value
        .parse::<Timestamp>()
        .map_err(|_error| invalid_lifecycle(event, field))?;
    Ok(timestamp.as_millisecond())
}

fn wait_status_str(status: WaitStatus) -> &'static str {
    match status {
        WaitStatus::Active => "active",
        WaitStatus::Matched => "matched",
        WaitStatus::TimedOut => "timed_out",
        WaitStatus::Cancelled => "cancelled",
    }
}

fn deferred_publication_status_str(status: DeferredPublicationStatus) -> &'static str {
    match status {
        DeferredPublicationStatus::Pending => "pending",
        DeferredPublicationStatus::Claimed => "claimed",
        DeferredPublicationStatus::Published => "published",
        DeferredPublicationStatus::Cancelled => "cancelled",
    }
}
