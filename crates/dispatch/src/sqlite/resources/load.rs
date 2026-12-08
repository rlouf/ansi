//! Reads waits and deferred publications back from their projections.
//!
//! One column list and one row decoder per resource keep every query's rows
//! identical.

use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;

use crate::dispatch::{
    DeferredPublication, DeferredPublicationStatus, Wait, WaitArm, WaitMode, WaitStatus,
};
use crate::identity::{QueueItemId, RunId, SessionId};
use crate::sqlite::{DispatchError, corrupt_projection, database_error};

pub(super) const WAIT_COLUMNS: &str = "wait.handle, wait.agent_id, wait.session_id,
    wait.event_type, wait.fields_json, wait.deadline_ms,
    wait.source_queue_item_id, wait.project_revision,
    wait.created_event_id, wait.status, wait.matched_event_id,
    wait.terminal_event_id, wait.updated_at, wait.where_json,
    wait.from_cursor, wait.created_cursor, wait.arms_json, wait.mode,
    wait.source_run_id";

pub(super) fn load_wait(
    connection: &Connection,
    handle: &str,
) -> Result<Option<Wait>, DispatchError> {
    let sql = format!("SELECT {WAIT_COLUMNS} FROM waits AS wait WHERE wait.handle = ?1");
    let stored = connection
        .query_row(&sql, params![handle], StoredWait::from_row)
        .optional()
        .map_err(|database| database_error("read wait", database))?;
    stored.map(StoredWait::into_model).transpose()
}

pub(in crate::sqlite) fn load_waits(connection: &Connection) -> Result<Vec<Wait>, DispatchError> {
    let sql = format!(
        "SELECT {WAIT_COLUMNS}
         FROM waits AS wait
         JOIN journal_entries AS created
           ON created.event_id = wait.created_event_id
         ORDER BY created.cursor ASC, wait.handle ASC"
    );
    read_waits(connection, &sql, [])
}

pub(in crate::sqlite) fn load_waits_for_session(
    connection: &Connection,
    session_id: &str,
) -> Result<Vec<Wait>, DispatchError> {
    let sql = format!(
        "SELECT {WAIT_COLUMNS}
         FROM waits AS wait
         JOIN journal_entries AS created
           ON created.event_id = wait.created_event_id
         WHERE wait.session_id = ?1
         ORDER BY created.cursor ASC, wait.handle ASC"
    );
    read_waits(connection, &sql, params![session_id])
}

fn read_waits(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<Wait>, DispatchError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|database| database_error("prepare wait read", database))?;
    let rows = statement
        .query_map(parameters, StoredWait::from_row)
        .map_err(|database| database_error("read waits", database))?;
    let mut waits = Vec::new();
    for row in rows {
        let stored = row.map_err(|database| database_error("read wait", database))?;
        waits.push(stored.into_model()?);
    }
    Ok(waits)
}

pub(super) struct StoredWait {
    handle: String,
    agent_id: String,
    session_id: String,
    event_type: String,
    fields_json: String,
    deadline_ms: Option<i64>,
    source_queue_item_id: String,
    project_revision: Option<String>,
    created_event_id: String,
    status: String,
    matched_event_id: Option<String>,
    terminal_event_id: Option<String>,
    updated_at: i64,
    where_json: String,
    from_cursor: i64,
    created_cursor: i64,
    arms_json: String,
    mode: String,
    source_run_id: Option<String>,
}

impl StoredWait {
    pub(super) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(StoredWait {
            handle: row.get(0)?,
            agent_id: row.get(1)?,
            session_id: row.get(2)?,
            event_type: row.get(3)?,
            fields_json: row.get(4)?,
            deadline_ms: row.get(5)?,
            source_queue_item_id: row.get(6)?,
            project_revision: row.get(7)?,
            created_event_id: row.get(8)?,
            status: row.get(9)?,
            matched_event_id: row.get(10)?,
            terminal_event_id: row.get(11)?,
            updated_at: row.get(12)?,
            where_json: row.get(13)?,
            from_cursor: row.get(14)?,
            created_cursor: row.get(15)?,
            arms_json: row.get(16)?,
            mode: row.get(17)?,
            source_run_id: row.get(18)?,
        })
    }

    pub(super) fn into_model(self) -> Result<Wait, DispatchError> {
        let session_id = SessionId::from_str(&self.session_id)
            .map_err(|_error| corrupt_projection("waits", "session_id"))?;
        let source_queue_item_id = QueueItemId::from_str(&self.source_queue_item_id)
            .map_err(|_error| corrupt_projection("waits", "source_queue_item_id"))?;
        let fields = match serde_json::from_str(&self.fields_json) {
            Ok(Value::Object(fields)) => fields,
            _ => return Err(corrupt_projection("waits", "fields_json")),
        };
        let filter = match serde_json::from_str(&self.where_json) {
            Ok(Value::Object(filter)) => filter,
            _ => return Err(corrupt_projection("waits", "where_json")),
        };
        let status = match self.status.as_str() {
            "active" => WaitStatus::Active,
            "matched" => WaitStatus::Matched,
            "timed_out" => WaitStatus::TimedOut,
            "cancelled" => WaitStatus::Cancelled,
            _ => return Err(corrupt_projection("waits", "status")),
        };
        Ok(Wait {
            handle: self.handle,
            agent_id: self.agent_id,
            session_id,
            event_type: self.event_type,
            fields,
            filter,
            deadline_ms: self.deadline_ms,
            source_queue_item_id,
            project_revision: self.project_revision,
            created_event_id: self.created_event_id,
            status,
            matched_event_id: self.matched_event_id,
            terminal_event_id: self.terminal_event_id,
            updated_at: self.updated_at,
            from_cursor: u64::try_from(self.from_cursor)
                .map_err(|_error| corrupt_projection("waits", "from_cursor"))?,
            created_cursor: u64::try_from(self.created_cursor)
                .map_err(|_error| corrupt_projection("waits", "created_cursor"))?,
            arms: match serde_json::from_str::<Vec<WaitArm>>(&self.arms_json) {
                Ok(arms) if !arms.is_empty() => arms,
                _ => return Err(corrupt_projection("waits", "arms_json")),
            },
            mode: match self.mode.as_str() {
                "any" => WaitMode::Any,
                "all" => WaitMode::All,
                _ => return Err(corrupt_projection("waits", "mode")),
            },
            source_run_id: self.source_run_id,
        })
    }
}

pub(super) const DEFERRED_PUBLICATION_COLUMNS: &str = "publication.handle,
    publication.event_type, publication.payload_json, publication.publish_at_ms,
    publication.source_agent_id, publication.source_session_id,
    publication.source_run_id, publication.source_queue_item_id,
    publication.position, publication.created_event_id, publication.status,
    publication.published_event_id, publication.terminal_event_id,
    publication.updated_at";

pub(super) fn load_deferred_publication(
    connection: &Connection,
    handle: &str,
) -> Result<Option<DeferredPublication>, DispatchError> {
    let sql = format!(
        "SELECT {DEFERRED_PUBLICATION_COLUMNS}
         FROM deferred_publications AS publication
         WHERE publication.handle = ?1"
    );
    let stored = connection
        .query_row(&sql, params![handle], StoredDeferredPublication::from_row)
        .optional()
        .map_err(|database| database_error("read deferred publication", database))?;
    stored
        .map(StoredDeferredPublication::into_model)
        .transpose()
}

pub(super) fn load_deferred_publications(
    connection: &Connection,
) -> Result<Vec<DeferredPublication>, DispatchError> {
    let sql = format!(
        "SELECT {DEFERRED_PUBLICATION_COLUMNS}
         FROM deferred_publications AS publication
         JOIN journal_entries AS created
           ON created.event_id = publication.created_event_id
         ORDER BY publication.publish_at_ms ASC, created.cursor ASC,
                  publication.handle ASC"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|database| database_error("prepare deferred publication read", database))?;
    let rows = statement
        .query_map([], StoredDeferredPublication::from_row)
        .map_err(|database| database_error("read deferred publications", database))?;
    let mut publications = Vec::new();
    for row in rows {
        let stored =
            row.map_err(|database| database_error("read deferred publication", database))?;
        publications.push(stored.into_model()?);
    }
    Ok(publications)
}

pub(super) struct StoredDeferredPublication {
    handle: String,
    event_type: String,
    payload_json: String,
    publish_at_ms: i64,
    source_agent_id: String,
    source_session_id: Option<String>,
    source_run_id: Option<String>,
    source_queue_item_id: String,
    position: i64,
    created_event_id: String,
    status: String,
    published_event_id: Option<String>,
    terminal_event_id: Option<String>,
    updated_at: i64,
}

impl StoredDeferredPublication {
    pub(super) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(StoredDeferredPublication {
            handle: row.get(0)?,
            event_type: row.get(1)?,
            payload_json: row.get(2)?,
            publish_at_ms: row.get(3)?,
            source_agent_id: row.get(4)?,
            source_session_id: row.get(5)?,
            source_run_id: row.get(6)?,
            source_queue_item_id: row.get(7)?,
            position: row.get(8)?,
            created_event_id: row.get(9)?,
            status: row.get(10)?,
            published_event_id: row.get(11)?,
            terminal_event_id: row.get(12)?,
            updated_at: row.get(13)?,
        })
    }

    pub(super) fn into_model(self) -> Result<DeferredPublication, DispatchError> {
        let payload = match serde_json::from_str(&self.payload_json) {
            Ok(Value::Object(payload)) => payload,
            _ => return Err(corrupt_projection("deferred_publications", "payload_json")),
        };
        let source_session_id = self
            .source_session_id
            .map(|value| SessionId::from_str(&value))
            .transpose()
            .map_err(|_error| corrupt_projection("deferred_publications", "source_session_id"))?;
        let source_run_id = self
            .source_run_id
            .map(|value| RunId::from_str(&value))
            .transpose()
            .map_err(|_error| corrupt_projection("deferred_publications", "source_run_id"))?;
        let source_queue_item_id =
            QueueItemId::from_str(&self.source_queue_item_id).map_err(|_error| {
                corrupt_projection("deferred_publications", "source_queue_item_id")
            })?;
        let position = u64::try_from(self.position)
            .map_err(|_error| corrupt_projection("deferred_publications", "position"))?;
        let status = match self.status.as_str() {
            "pending" => DeferredPublicationStatus::Pending,
            "claimed" => DeferredPublicationStatus::Claimed,
            "published" => DeferredPublicationStatus::Published,
            "cancelled" => DeferredPublicationStatus::Cancelled,
            _ => return Err(corrupt_projection("deferred_publications", "status")),
        };
        Ok(DeferredPublication {
            handle: self.handle,
            event_type: self.event_type,
            payload,
            publish_at_ms: self.publish_at_ms,
            source_agent_id: self.source_agent_id,
            source_session_id,
            source_run_id,
            source_queue_item_id,
            position,
            created_event_id: self.created_event_id,
            status,
            published_event_id: self.published_event_id,
            terminal_event_id: self.terminal_event_id,
            updated_at: self.updated_at,
        })
    }
}
