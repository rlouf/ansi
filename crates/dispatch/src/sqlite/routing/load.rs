//! Reads queue items back from the `queue_items` projection.
//!
//! One column list and one row decoder keep every query's queue items identical.

use std::collections::HashSet;
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::dispatch::QueueItem;
use crate::identity::{QueueItemId, SessionId};
use crate::sqlite::{
    DispatchError, corrupt_projection, database_error, nonnegative_u32_projection,
    positive_u64_projection,
};
use crate::state::QueueItemStatus;

const QUEUE_ITEM_COLUMNS: &str = "queue.queue_item_id, queue.event_id,
    queue.target_agent, queue.project_revision, queue.session_id,
    queue.lock_keys_json, queue.input_cursor,
    CASE WHEN claim.queue_item_id IS NULL THEN queue.status ELSE 'claimed' END,
    queue.available_at, claim.worker_name, claim.claimed_until,
    queue.cancel_requested_event_id, queue.cancel_requested_at,
    queue.cancel_reason, queue.attempt_count, queue.last_error, queue.updated_at";

pub(in crate::sqlite) fn load_queue_item(
    connection: &Connection,
    queue_item_id: &str,
) -> Result<Option<QueueItem>, DispatchError> {
    let sql = format!(
        "SELECT {QUEUE_ITEM_COLUMNS}
         FROM queue_items AS queue
         LEFT JOIN queue_claims AS claim
           ON claim.queue_item_id = queue.queue_item_id
         WHERE queue.queue_item_id = ?1"
    );
    let stored = connection
        .query_row(&sql, params![queue_item_id], StoredQueueItem::from_row)
        .optional()
        .map_err(|error| database_error("read queue item", error))?;
    stored.map(StoredQueueItem::into_model).transpose()
}

pub(in crate::sqlite) fn load_queue_items(
    connection: &Connection,
) -> Result<Vec<QueueItem>, DispatchError> {
    let sql = format!(
        "SELECT {QUEUE_ITEM_COLUMNS}
         FROM queue_items AS queue
         LEFT JOIN queue_claims AS claim
           ON claim.queue_item_id = queue.queue_item_id
         ORDER BY queue.input_cursor ASC, queue.queue_item_id ASC"
    );
    read_queue_items(connection, &sql, [])
}

pub(in crate::sqlite) fn load_session_queue_items(
    connection: &Connection,
    session_id: &str,
) -> Result<Vec<QueueItem>, DispatchError> {
    let sql = format!(
        "SELECT {QUEUE_ITEM_COLUMNS}
         FROM queue_items AS queue
         LEFT JOIN queue_claims AS claim
           ON claim.queue_item_id = queue.queue_item_id
         WHERE queue.session_id = ?1
         ORDER BY queue.input_cursor ASC, queue.queue_item_id ASC"
    );
    read_queue_items(connection, &sql, params![session_id])
}

pub(super) fn session_turn(
    connection: &Connection,
    session: &str,
    number: Option<usize>,
) -> Result<Option<QueueItem>, DispatchError> {
    let (direction, offset) = match number {
        Some(n) => {
            let Some(offset) = n.checked_sub(1).and_then(|i| i64::try_from(i).ok()) else {
                return Ok(None);
            };
            ("ASC", offset)
        }
        None => ("DESC", 0),
    };
    let sql = format!(
        "SELECT {QUEUE_ITEM_COLUMNS}
         FROM queue_items AS queue
         LEFT JOIN queue_claims AS claim ON claim.queue_item_id = queue.queue_item_id
         WHERE queue.session_id = ?1
         ORDER BY queue.input_cursor {direction}, queue.queue_item_id {direction}
         LIMIT 1 OFFSET ?2"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|error| database_error("prepare session turn", error))?;
    statement
        .query_row(params![session, offset], StoredQueueItem::from_row)
        .optional()
        .map_err(|error| database_error("read session turn", error))?
        .map(StoredQueueItem::into_model)
        .transpose()
}

pub(in crate::sqlite) fn count_routed_queue_items_for_event(
    connection: &Connection,
    event_id: &str,
) -> Result<usize, DispatchError> {
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM queue_items WHERE event_id = ?1 AND target_agent != ''",
            params![event_id],
            |row| row.get(0),
        )
        .map_err(|error| database_error("count routed queue items", error))?;
    usize::try_from(count).map_err(|_error| corrupt_projection("queue_items", "event_id"))
}

fn read_queue_items(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<QueueItem>, DispatchError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| database_error("prepare queue item read", error))?;
    let rows = statement
        .query_map(parameters, StoredQueueItem::from_row)
        .map_err(|error| database_error("read queue items", error))?;
    let mut items = Vec::new();
    for row in rows {
        let stored = row.map_err(|error| database_error("read queue item", error))?;
        items.push(stored.into_model()?);
    }
    Ok(items)
}

struct StoredQueueItem {
    queue_item_id: String,
    event_id: String,
    target_agent: String,
    project_revision: Option<String>,
    session_id: Option<String>,
    lock_keys_json: String,
    input_cursor: i64,
    status: String,
    available_at: Option<i64>,
    claimed_by: Option<String>,
    claimed_until: Option<i64>,
    cancellation_requested_event_id: Option<String>,
    cancellation_requested_at: Option<i64>,
    cancellation_reason: Option<String>,
    attempt_count: i64,
    last_error: Option<String>,
    updated_at: i64,
}

impl StoredQueueItem {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(StoredQueueItem {
            queue_item_id: row.get(0)?,
            event_id: row.get(1)?,
            target_agent: row.get(2)?,
            project_revision: row.get(3)?,
            session_id: row.get(4)?,
            lock_keys_json: row.get(5)?,
            input_cursor: row.get(6)?,
            status: row.get(7)?,
            available_at: row.get(8)?,
            claimed_by: row.get(9)?,
            claimed_until: row.get(10)?,
            cancellation_requested_event_id: row.get(11)?,
            cancellation_requested_at: row.get(12)?,
            cancellation_reason: row.get(13)?,
            attempt_count: row.get(14)?,
            last_error: row.get(15)?,
            updated_at: row.get(16)?,
        })
    }

    fn into_model(self) -> Result<QueueItem, DispatchError> {
        let id = QueueItemId::from_str(&self.queue_item_id)
            .map_err(|_error| corrupt_projection("queue_items", "queue_item_id"))?;
        let session_id = self
            .session_id
            .map(|id| SessionId::from_str(&id))
            .transpose()
            .map_err(|_error| corrupt_projection("queue_items", "session_id"))?;
        let status = QueueItemStatus::from_str(&self.status)
            .map_err(|_error| corrupt_projection("queue_items", "status"))?;
        let lock_keys: Vec<String> = serde_json::from_str(&self.lock_keys_json)
            .map_err(|_error| corrupt_projection("queue_items", "lock_keys_json"))?;
        let mut seen_lock_keys = HashSet::new();
        for lock_key in &lock_keys {
            if lock_key.is_empty() || !seen_lock_keys.insert(lock_key) {
                return Err(corrupt_projection("queue_items", "lock_keys_json"));
            }
        }
        let input_cursor =
            positive_u64_projection(self.input_cursor, "queue_items", "input_cursor")?;
        let attempt_count =
            nonnegative_u32_projection(self.attempt_count, "queue_items", "attempt_count")?;
        Ok(QueueItem {
            id,
            event_id: self.event_id,
            target_agent: self.target_agent,
            project_revision: self.project_revision,
            session_id,
            lock_keys,
            input_cursor,
            status,
            available_at: self.available_at,
            claimed_by: self.claimed_by,
            claimed_until: self.claimed_until,
            cancellation_requested_event_id: self.cancellation_requested_event_id,
            cancellation_requested_at: self.cancellation_requested_at,
            cancellation_reason: self.cancellation_reason,
            attempt_count,
            last_error: self.last_error,
            updated_at: self.updated_at,
        })
    }
}

pub(super) fn queue_status_and_target(
    connection: &Connection,
    queue_item_id: &QueueItemId,
) -> Result<Option<(QueueItemStatus, String)>, DispatchError> {
    let stored = connection
        .query_row(
            "SELECT status, target_agent FROM queue_items WHERE queue_item_id = ?1",
            params![queue_item_id.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| database_error("read queue routing state", error))?;
    let Some((status, target_agent)) = stored else {
        return Ok(None);
    };
    let status =
        QueueItemStatus::from_str(&status).map_err(|_error| DispatchError::CorruptProjection {
            table: "queue_items",
            field: "status",
        })?;
    Ok(Some((status, target_agent)))
}
