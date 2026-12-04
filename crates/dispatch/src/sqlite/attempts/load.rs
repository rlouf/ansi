//! Reads attempts back from the `attempts` projection.
//!
//! One column list and one row decoder keep every query's attempts identical.

use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::dispatch::{Attempt, QueueClaim};
use crate::identity::{AttemptId, QueueItemId, RunId, SessionId};
use crate::sqlite::{
    DispatchError, corrupt_projection, database_error, nonnegative_u32_projection,
};
use crate::state::AttemptStatus;

const ATTEMPT_COLUMNS: &str = "attempt.attempt_id, attempt.queue_item_id,
    attempt.event_id, attempt.attempt_number, attempt.target_agent,
    attempt.worker_name, attempt.status, attempt.started_at,
    attempt.finished_at, attempt.error, attempt.session_id, attempt.run_id,
    attempt.project_revision";

pub(in crate::sqlite) fn load_attempts(
    connection: &Connection,
) -> Result<Vec<Attempt>, DispatchError> {
    let sql = format!(
        "SELECT {ATTEMPT_COLUMNS}
         FROM attempts AS attempt
         JOIN queue_items AS queue
           ON queue.queue_item_id = attempt.queue_item_id
         ORDER BY queue.input_cursor ASC, attempt.attempt_number ASC,
                  attempt.attempt_id ASC"
    );
    read_attempts(connection, &sql, [])
}

pub(in crate::sqlite) fn load_attempts_for_queue_item(
    connection: &Connection,
    queue_item_id: &str,
) -> Result<Vec<Attempt>, DispatchError> {
    let sql = format!(
        "SELECT {ATTEMPT_COLUMNS}
         FROM attempts AS attempt
         WHERE attempt.queue_item_id = ?1
         ORDER BY attempt.attempt_number ASC, attempt.attempt_id ASC"
    );
    read_attempts(connection, &sql, params![queue_item_id])
}

pub(in crate::sqlite) fn load_attempts_for_session(
    connection: &Connection,
    session_id: &str,
) -> Result<Vec<Attempt>, DispatchError> {
    let sql = format!(
        "SELECT {ATTEMPT_COLUMNS}
         FROM attempts AS attempt
         JOIN queue_items AS queue
           ON queue.queue_item_id = attempt.queue_item_id
         WHERE attempt.session_id = ?1
         ORDER BY queue.input_cursor ASC, attempt.attempt_number ASC,
                  attempt.attempt_id ASC"
    );
    read_attempts(connection, &sql, params![session_id])
}

fn read_attempts(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<Attempt>, DispatchError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| database_error("prepare attempt read", error))?;
    let rows = statement
        .query_map(parameters, StoredAttempt::from_row)
        .map_err(|error| database_error("read attempts", error))?;
    let mut attempts = Vec::new();
    for row in rows {
        let stored = row.map_err(|error| database_error("read attempt", error))?;
        attempts.push(stored.into_model()?);
    }
    Ok(attempts)
}

pub(super) fn load_running_attempt_for_claim(
    connection: &Connection,
    claim: &QueueClaim,
) -> Result<Option<Attempt>, DispatchError> {
    let sql = format!(
        "SELECT {ATTEMPT_COLUMNS}
         FROM attempts AS attempt
         WHERE attempt.queue_item_id = ?1
           AND attempt.worker_name = ?2
           AND attempt.claim_token = ?3
           AND attempt.status = 'running'
         ORDER BY attempt.attempt_number DESC
         LIMIT 1"
    );
    let stored = connection
        .query_row(
            &sql,
            params![
                claim.queue_item_id.as_str(),
                &claim.worker_name,
                claim.token.as_str(),
            ],
            StoredAttempt::from_row,
        )
        .optional()
        .map_err(|database| database_error("read running attempt", database))?;
    stored.map(StoredAttempt::into_model).transpose()
}

pub(in crate::sqlite) fn load_latest_running_attempt(
    connection: &Connection,
    queue_item_id: &QueueItemId,
) -> Result<Option<Attempt>, DispatchError> {
    let sql = format!(
        "SELECT {ATTEMPT_COLUMNS}
         FROM attempts AS attempt
         WHERE attempt.queue_item_id = ?1
           AND attempt.status = 'running'
         ORDER BY attempt.attempt_number DESC
         LIMIT 1"
    );
    let stored = connection
        .query_row(
            &sql,
            params![queue_item_id.as_str()],
            StoredAttempt::from_row,
        )
        .optional()
        .map_err(|database| database_error("read latest running attempt", database))?;
    stored.map(StoredAttempt::into_model).transpose()
}

struct StoredAttempt {
    attempt_id: String,
    queue_item_id: String,
    event_id: String,
    attempt_number: i64,
    target_agent: String,
    worker_name: Option<String>,
    status: String,
    started_at: String,
    finished_at: Option<String>,
    error: Option<String>,
    session_id: Option<String>,
    run_id: Option<String>,
    project_revision: Option<String>,
}

impl StoredAttempt {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(StoredAttempt {
            attempt_id: row.get(0)?,
            queue_item_id: row.get(1)?,
            event_id: row.get(2)?,
            attempt_number: row.get(3)?,
            target_agent: row.get(4)?,
            worker_name: row.get(5)?,
            status: row.get(6)?,
            started_at: row.get(7)?,
            finished_at: row.get(8)?,
            error: row.get(9)?,
            session_id: row.get(10)?,
            run_id: row.get(11)?,
            project_revision: row.get(12)?,
        })
    }

    fn into_model(self) -> Result<Attempt, DispatchError> {
        let id = AttemptId::from_str(&self.attempt_id)
            .map_err(|_error| corrupt_projection("attempts", "attempt_id"))?;
        let queue_item_id = QueueItemId::from_str(&self.queue_item_id)
            .map_err(|_error| corrupt_projection("attempts", "queue_item_id"))?;
        let attempt_number =
            nonnegative_u32_projection(self.attempt_number, "attempts", "attempt_number")?;
        if attempt_number == 0 {
            return Err(corrupt_projection("attempts", "attempt_number"));
        }
        let status = AttemptStatus::from_str(&self.status)
            .map_err(|_error| corrupt_projection("attempts", "status"))?;
        let session_id = self
            .session_id
            .map(|id| SessionId::from_str(&id))
            .transpose()
            .map_err(|_error| corrupt_projection("attempts", "session_id"))?;
        let run_id = self
            .run_id
            .map(|id| RunId::from_str(&id))
            .transpose()
            .map_err(|_error| corrupt_projection("attempts", "run_id"))?;
        Ok(Attempt {
            id,
            queue_item_id,
            event_id: self.event_id,
            attempt_number,
            target_agent: self.target_agent,
            worker_name: self.worker_name,
            status,
            started_at: self.started_at,
            finished_at: self.finished_at,
            error: self.error,
            session_id,
            run_id,
            project_revision: self.project_revision,
        })
    }
}
