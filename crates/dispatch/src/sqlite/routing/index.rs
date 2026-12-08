//! Projects queue-item lifecycle events into the `queue_items` table.
//!
//! Live writes and projection rebuilds share this path, so replay reproduces the
//! queue the original writes left.

use std::collections::HashSet;
use std::str::FromStr;

use ansi_journal::Event;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::identity::{QueueItemId, pending_queue_item_id};
use crate::sqlite::{
    DispatchError, database_error, optional_payload_string, required_payload_string,
    required_runtime_id, validate_optional_runtime_id,
};
use crate::state::QueueItemStatus;

pub(in crate::sqlite) fn index_queue_item_cancel_requested(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let queue_item_id = required_runtime_id(event, "queue_item_id")?;
    let queue_item_id = QueueItemId::from_str(&queue_item_id).map_err(|_error| {
        DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "queue_item_id",
        }
    })?;
    let input_event_id = required_runtime_id(event, "event_id")?;
    let target_agent = required_payload_string(event, "target_agent", true)?;
    let supplied_status = required_payload_string(event, "status", false)?;
    QueueItemStatus::from_str(&supplied_status).map_err(|_error| {
        DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "status",
        }
    })?;
    let reason = optional_payload_string(event, "reason")?;
    let changed = connection
        .execute(
            "UPDATE queue_items
             SET cancel_requested_event_id = COALESCE(cancel_requested_event_id, ?1),
                 cancel_requested_at = COALESCE(cancel_requested_at, ?2),
                 cancel_reason = COALESCE(cancel_reason, ?3)
             WHERE queue_item_id = ?4
               AND event_id = ?5
               AND target_agent = ?6",
            params![
                &event.id,
                event.timestamp_ms,
                reason,
                queue_item_id.as_str(),
                input_event_id,
                target_agent,
            ],
        )
        .map_err(|database| database_error("project cancellation request", database))?;
    if changed != 1 {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "queue_item_id",
        });
    }
    Ok(())
}

pub(in crate::sqlite) fn index_pending_queue_item(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let Some(cursor) = event.cursor else {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "cursor",
        });
    };
    if cursor > i64::MAX as u64 {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "cursor",
        });
    }
    let queue_item_id = pending_queue_item_id(&event.id);
    connection
        .execute(
            "INSERT INTO queue_items (
                queue_item_id, event_id, target_agent, input_cursor, status,
                available_at, updated_at
             ) VALUES (?1, ?2, '', ?3, 'pending', ?4, ?4)
             ON CONFLICT(queue_item_id) DO NOTHING",
            params![
                queue_item_id.as_str(),
                &event.id,
                cursor as i64,
                event.timestamp_ms
            ],
        )
        .map_err(|error| database_error("project pending queue item", error))?;
    Ok(())
}

pub(in crate::sqlite) fn index_queue_item(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let queue_item_id = required_runtime_id(event, "queue_item_id")?;
    let queue_item_id = QueueItemId::from_str(&queue_item_id).map_err(|_error| {
        DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "queue_item_id",
        }
    })?;
    let input_event_id = required_runtime_id(event, "event_id")?;
    let target_agent = required_payload_string(event, "target_agent", true)?;
    let status = lifecycle_queue_status(event)?;
    if let Some(session_id) = event.payload.get("session_id").and_then(Value::as_str) {
        match status {
            QueueItemStatus::Available => {
                crate::sqlite::resources::consume_input(connection, session_id, &input_event_id)?;
            }
            // A turn that is over is a good moment to move the session's
            // watches past what is not its mail any more.
            QueueItemStatus::Completed
            | QueueItemStatus::Failed
            | QueueItemStatus::Cancelled
            | QueueItemStatus::DeadLettered => {
                crate::sqlite::resources::turn_ended(connection, session_id, event)?;
            }
            _ => {}
        }
    }
    let pending_id = pending_queue_item_id(&input_event_id);
    if queue_item_id != pending_id {
        connection
            .execute(
                "DELETE FROM queue_items
                 WHERE queue_item_id = ?1 AND target_agent = ''",
                params![pending_id.as_str()],
            )
            .map_err(|error| database_error("close pending route barrier", error))?;
    }

    let previous = connection
        .query_row(
            "SELECT event_id, target_agent, status
             FROM queue_items WHERE queue_item_id = ?1",
            params![queue_item_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| database_error("read queue transition", error))?;
    let previous_status = match previous {
        Some((previous_event_id, previous_target_agent, previous_status)) => {
            if previous_event_id != input_event_id {
                return Err(DispatchError::InvalidLifecycleEvent {
                    event_id: event.id.clone(),
                    field: "event_id",
                });
            }
            if previous_target_agent != target_agent
                && previous_status != QueueItemStatus::Pending.to_string()
            {
                return Err(DispatchError::InvalidLifecycleEvent {
                    event_id: event.id.clone(),
                    field: "target_agent",
                });
            }
            Some(
                QueueItemStatus::from_str(&previous_status).map_err(|_error| {
                    DispatchError::CorruptProjection {
                        table: "queue_items",
                        field: "status",
                    }
                })?,
            )
        }
        None => None,
    };
    let closes_unbound_barrier = previous_status == Some(QueueItemStatus::Pending)
        && queue_item_id == pending_id
        && target_agent.is_empty()
        && status == QueueItemStatus::Completed;
    let cancels_pending_item = previous_status == Some(QueueItemStatus::Pending)
        && status == QueueItemStatus::Cancelled
        && connection
            .query_row(
                "SELECT 1 FROM queue_items
                 WHERE queue_item_id = ?1
                   AND cancel_requested_event_id IS NOT NULL",
                params![queue_item_id.as_str()],
                |_row| Ok(()),
            )
            .optional()
            .map_err(|database| database_error("check pending cancellation", database))?
            .is_some();
    let requeues_terminal_item = event.payload.get("requeued") == Some(&Value::Bool(true))
        && status == QueueItemStatus::Available
        && matches!(
            previous_status,
            Some(
                QueueItemStatus::DeadLettered
                    | QueueItemStatus::Failed
                    | QueueItemStatus::Cancelled
            )
        );
    if !closes_unbound_barrier && !cancels_pending_item && !requeues_terminal_item {
        QueueItemStatus::validate_transition(previous_status, status)?;
    }

    let input_cursor = input_event_cursor(connection, &input_event_id, event)?;
    let session_id =
        optional_payload_string(event, "session_id")?.or_else(|| event.session_id.clone());
    validate_optional_runtime_id(event, "session_id", session_id.as_deref())?;
    let project_revision = optional_payload_string(event, "project_revision")?;
    validate_optional_runtime_id(event, "project_revision", project_revision.as_deref())?;
    let lock_keys = optional_payload_string_array(event, "lock_keys")?;
    let lock_keys_json = lock_keys
        .map(|keys| serde_json::to_string(&keys))
        .transpose()
        .map_err(|_error| DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "lock_keys",
        })?;
    let last_error = queue_last_error(event)?;
    let available_at = if status == QueueItemStatus::Available {
        Some(queue_available_at(event)?)
    } else {
        None
    };
    connection
        .execute(
            "INSERT INTO queue_items (
                queue_item_id, event_id, target_agent, project_revision,
                session_id, lock_keys_json, input_cursor, status, available_at,
                last_error, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?6, '[]'), ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(queue_item_id) DO UPDATE SET
                event_id = excluded.event_id,
                target_agent = excluded.target_agent,
                project_revision = COALESCE(
                    excluded.project_revision,
                    queue_items.project_revision
                ),
                session_id = COALESCE(excluded.session_id, queue_items.session_id),
                lock_keys_json = COALESCE(?6, queue_items.lock_keys_json),
                input_cursor = excluded.input_cursor,
                status = excluded.status,
                available_at = CASE
                    WHEN excluded.status = 'available' THEN excluded.available_at
                    ELSE queue_items.available_at
                END,
                last_error = excluded.last_error,
                updated_at = excluded.updated_at",
            params![
                queue_item_id.as_str(),
                input_event_id,
                target_agent,
                project_revision,
                session_id,
                lock_keys_json,
                input_cursor,
                status.to_string(),
                available_at,
                last_error,
                event.timestamp_ms,
            ],
        )
        .map_err(|error| database_error("project queue lifecycle", error))?;
    if requeues_terminal_item {
        connection
            .execute(
                "UPDATE queue_items
                 SET cancel_requested_event_id = NULL,
                     cancel_requested_at = NULL,
                     cancel_reason = NULL
                 WHERE queue_item_id = ?1",
                params![queue_item_id.as_str()],
            )
            .map_err(|error| database_error("clear requeued cancellation state", error))?;
    }
    Ok(())
}

fn lifecycle_queue_status(event: &Event) -> Result<QueueItemStatus, DispatchError> {
    let suffix = event.event_type.rsplit('.').next().unwrap_or_default();
    let expected = QueueItemStatus::from_str(suffix).map_err(|_error| {
        DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "event_type",
        }
    })?;
    let actual = match event.payload.get("status") {
        Some(Value::String(status)) => QueueItemStatus::from_str(status).map_err(|_error| {
            DispatchError::InvalidLifecycleEvent {
                event_id: event.id.clone(),
                field: "status",
            }
        })?,
        Some(_value) => {
            return Err(DispatchError::InvalidLifecycleEvent {
                event_id: event.id.clone(),
                field: "status",
            });
        }
        None => expected,
    };
    if actual != expected {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "status",
        });
    }
    Ok(actual)
}

fn optional_payload_string_array(
    event: &Event,
    field: &'static str,
) -> Result<Option<Vec<String>>, DispatchError> {
    let Some(value) = event.payload.get(field) else {
        return Ok(None);
    };
    let Value::Array(values) = value else {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field,
        });
    };
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let Value::String(value) = value else {
            return Err(DispatchError::InvalidLifecycleEvent {
                event_id: event.id.clone(),
                field,
            });
        };
        if value.is_empty() || !seen.insert(value) {
            return Err(DispatchError::InvalidLifecycleEvent {
                event_id: event.id.clone(),
                field,
            });
        }
        result.push(value.clone());
    }
    Ok(Some(result))
}

fn queue_last_error(event: &Event) -> Result<Option<String>, DispatchError> {
    if let Some(error) = optional_payload_string(event, "error")? {
        return Ok(Some(error));
    }
    let Some(value) = event.payload.get("last_error") else {
        return Ok(None);
    };
    let Value::Object(last_error) = value else {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "last_error",
        });
    };
    match last_error.get("message") {
        Some(Value::String(message)) => Ok(Some(message.clone())),
        _ => Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "last_error",
        }),
    }
}

fn queue_available_at(event: &Event) -> Result<i64, DispatchError> {
    let Some(value) = event.payload.get("not_before") else {
        return Ok(event.timestamp_ms);
    };
    let Value::Number(number) = value else {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "not_before",
        });
    };
    if let Some(value) = number.as_i64() {
        return Ok(value);
    }
    let Some(value) = number.as_f64() else {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "not_before",
        });
    };
    if !value.is_finite() || value < i64::MIN as f64 || value >= i64::MAX as f64 {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: event.id.clone(),
            field: "not_before",
        });
    }
    Ok(value as i64)
}

fn input_event_cursor(
    connection: &Connection,
    event_id: &str,
    lifecycle_event: &Event,
) -> Result<i64, DispatchError> {
    let cursor = connection
        .query_row(
            "SELECT cursor FROM journal_entries WHERE event_id = ?1",
            params![event_id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| database_error("read input event cursor", error))?;
    let Some(cursor) = cursor else {
        return Err(DispatchError::InvalidLifecycleEvent {
            event_id: lifecycle_event.id.clone(),
            field: "event_id",
        });
    };
    if cursor <= 0 {
        return Err(DispatchError::CorruptJournal {
            cursor: None,
            field: "cursor",
        });
    }
    Ok(cursor)
}
