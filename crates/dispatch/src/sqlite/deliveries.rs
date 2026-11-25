//! Persists and projects `runtime.delivery.*` workspace landing facts.
//!
//! Each staged workspace run records `runtime.delivery.prepared` before the
//! agent edits files, followed by `merged`, `conflicted`, or `aborted`. Live
//! writes and projection rebuilds share `index_delivery`, so restart recovery
//! can reliably find every delivery left `prepared` by a crashed process.

use std::str::FromStr;

use ansi_journal::Event;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Map, Value};

use super::journal::append_runtime_event;
use super::{
    Dispatch, DispatchError, corrupt_projection, database_error, invalid_lifecycle,
    optional_payload_string, required_payload_string, required_runtime_id,
    validate_optional_runtime_id,
};
use crate::dispatch::{
    Delivery, DeliveryAborted, DeliveryConflicted, DeliveryMerged, DeliveryPrepared,
    DeliveryStatus, RuntimeEventIdentity,
};
use crate::event_types::{
    DELIVERY_ABORTED, DELIVERY_CONFLICTED, DELIVERY_MERGED, DELIVERY_PREPARED,
};
use crate::identity::{QueueItemId, RunId, SessionId};

const DELIVERY_COLUMNS: &str = "delivery.delivery_id, delivery.queue_item_id, delivery.event_id,
    delivery.target_agent, delivery.session_id, delivery.run_id,
    delivery.stage_id, delivery.stage_path, delivery.base_path,
    delivery.landing_policy, delivery.status, delivery.commit_sha,
    delivery.branch, delivery.files_json, delivery.conflict_paths_json,
    delivery.error, delivery.updated_at";

impl Dispatch {
    /// Returns one workspace delivery by its identifier.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when the projection row cannot be decoded.
    pub fn delivery(&self, delivery_id: &str) -> Result<Option<Delivery>, DispatchError> {
        load_delivery(&self.connection, delivery_id)
    }

    /// Returns all durable workspace deliveries in journal preparation order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be decoded.
    pub fn list_deliveries(&self) -> Result<Vec<Delivery>, DispatchError> {
        let sql = format!(
            "SELECT {DELIVERY_COLUMNS}
             FROM deliveries AS delivery
             JOIN journal_entries AS prepared
               ON prepared.event_id = delivery.prepared_event_id
             ORDER BY prepared.cursor ASC, delivery.delivery_id ASC"
        );
        read_deliveries(&self.connection, &sql, [])
    }

    /// Returns durable workspace deliveries currently in `status`, in journal
    /// preparation order.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] when a projection row cannot be decoded.
    pub fn list_deliveries_by_status(
        &self,
        status: DeliveryStatus,
    ) -> Result<Vec<Delivery>, DispatchError> {
        let sql = format!(
            "SELECT {DELIVERY_COLUMNS}
             FROM deliveries AS delivery
             JOIN journal_entries AS prepared
               ON prepared.event_id = delivery.prepared_event_id
             WHERE delivery.status = ?1
             ORDER BY prepared.cursor ASC, delivery.delivery_id ASC"
        );
        read_deliveries(&self.connection, &sql, params![status.to_string()])
    }

    /// Records `runtime.delivery.prepared` before an isolated agent runs.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] for invalid fields, identity collisions, or
    /// storage errors.
    pub fn record_delivery_prepared(
        &mut self,
        identity: RuntimeEventIdentity,
        prepared: &DeliveryPrepared,
    ) -> Result<Event, DispatchError> {
        validate_non_empty(&prepared.delivery_id, "delivery_id")?;
        validate_non_empty(&prepared.event_id, "event_id")?;
        validate_non_empty(&prepared.target_agent, "target_agent")?;
        validate_non_empty(&prepared.stage_id, "stage_id")?;
        validate_non_empty(&prepared.stage_path, "stage_path")?;
        validate_non_empty(&prepared.base_path, "base_path")?;
        validate_non_empty(&prepared.landing_policy, "landing_policy")?;
        let mut payload = Map::new();
        payload.insert(
            "delivery_id".to_owned(),
            Value::String(prepared.delivery_id.clone()),
        );
        payload.insert(
            "queue_item_id".to_owned(),
            Value::String(prepared.queue_item_id.as_str().to_owned()),
        );
        payload.insert(
            "event_id".to_owned(),
            Value::String(prepared.event_id.clone()),
        );
        payload.insert(
            "target_agent".to_owned(),
            Value::String(prepared.target_agent.clone()),
        );
        payload.insert(
            "session_id".to_owned(),
            prepared
                .session_id
                .as_ref()
                .map(|id| Value::String(id.as_str().to_owned()))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "run_id".to_owned(),
            prepared
                .run_id
                .as_ref()
                .map(|id| Value::String(id.as_str().to_owned()))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "stage_id".to_owned(),
            Value::String(prepared.stage_id.clone()),
        );
        payload.insert(
            "stage_path".to_owned(),
            Value::String(prepared.stage_path.clone()),
        );
        payload.insert(
            "base_path".to_owned(),
            Value::String(prepared.base_path.clone()),
        );
        payload.insert(
            "landing_policy".to_owned(),
            Value::String(prepared.landing_policy.clone()),
        );
        payload.insert(
            "branch".to_owned(),
            prepared
                .branch
                .as_ref()
                .map(|branch| Value::String(branch.clone()))
                .unwrap_or(Value::Null),
        );
        payload.insert("status".to_owned(), Value::String("prepared".to_owned()));

        let event = Event {
            id: identity.id().to_owned(),
            event_type: DELIVERY_PREPARED.to_owned(),
            source: "ansi".to_owned(),
            payload,
            idempotency_key: Some(format!("delivery:{}:prepared", prepared.delivery_id)),
            caused_by: Some(prepared.event_id.clone()),
            session_id: prepared.session_id.as_ref().map(ToString::to_string),
            run_id: prepared.run_id.as_ref().map(ToString::to_string),
            turn_id: None,
            timestamp_ms: identity.timestamp_ms(),
            cursor: None,
        };
        self.append_delivery_event(event)
    }

    /// Records `runtime.delivery.merged` once a prepared delivery lands cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the delivery does not exist, is not
    /// `prepared`, or storage fails.
    pub fn record_delivery_merged(
        &mut self,
        identity: RuntimeEventIdentity,
        merged: &DeliveryMerged,
    ) -> Result<Event, DispatchError> {
        validate_non_empty(&merged.delivery_id, "delivery_id")?;
        let existing = load_delivery(&self.connection, &merged.delivery_id)?.ok_or(
            DispatchError::InvalidCoordinationInput {
                field: "delivery_id",
            },
        )?;
        let mut payload = terminal_base_payload(&existing, DeliveryStatus::Merged);
        payload.insert(
            "commit_sha".to_owned(),
            merged
                .commit_sha
                .as_ref()
                .map(|sha| Value::String(sha.clone()))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "branch".to_owned(),
            merged
                .branch
                .as_ref()
                .or(existing.branch.as_ref())
                .map(|branch| Value::String(branch.clone()))
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "files".to_owned(),
            Value::Array(
                merged
                    .files
                    .iter()
                    .map(|path| Value::String(path.clone()))
                    .collect(),
            ),
        );
        let event = terminal_delivery_event(
            identity,
            DELIVERY_MERGED,
            &existing,
            payload,
            DeliveryStatus::Merged,
        );
        self.append_delivery_event(event)
    }

    /// Records `runtime.delivery.conflicted` when a prepared delivery hits a
    /// write-scope violation or merge conflict.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the delivery does not exist, is not
    /// `prepared`, or storage fails.
    pub fn record_delivery_conflicted(
        &mut self,
        identity: RuntimeEventIdentity,
        conflicted: &DeliveryConflicted,
    ) -> Result<Event, DispatchError> {
        validate_non_empty(&conflicted.delivery_id, "delivery_id")?;
        validate_non_empty(&conflicted.error, "error")?;
        let existing = load_delivery(&self.connection, &conflicted.delivery_id)?.ok_or(
            DispatchError::InvalidCoordinationInput {
                field: "delivery_id",
            },
        )?;
        let mut payload = terminal_base_payload(&existing, DeliveryStatus::Conflicted);
        payload.insert(
            "conflict_paths".to_owned(),
            Value::Array(
                conflicted
                    .conflict_paths
                    .iter()
                    .map(|path| Value::String(path.clone()))
                    .collect(),
            ),
        );
        payload.insert("error".to_owned(), Value::String(conflicted.error.clone()));
        let event = terminal_delivery_event(
            identity,
            DELIVERY_CONFLICTED,
            &existing,
            payload,
            DeliveryStatus::Conflicted,
        );
        self.append_delivery_event(event)
    }

    /// Records `runtime.delivery.aborted` when a prepared delivery is discarded
    /// after failure, cancellation, or crash recovery.
    ///
    /// # Errors
    ///
    /// Returns [`DispatchError`] if the delivery does not exist, is not
    /// `prepared`, or storage fails.
    pub fn record_delivery_aborted(
        &mut self,
        identity: RuntimeEventIdentity,
        aborted: &DeliveryAborted,
    ) -> Result<Event, DispatchError> {
        validate_non_empty(&aborted.delivery_id, "delivery_id")?;
        validate_non_empty(&aborted.reason, "reason")?;
        let existing = load_delivery(&self.connection, &aborted.delivery_id)?.ok_or(
            DispatchError::InvalidCoordinationInput {
                field: "delivery_id",
            },
        )?;
        let mut payload = terminal_base_payload(&existing, DeliveryStatus::Aborted);
        payload.insert("error".to_owned(), Value::String(aborted.reason.clone()));
        let event = terminal_delivery_event(
            identity,
            DELIVERY_ABORTED,
            &existing,
            payload,
            DeliveryStatus::Aborted,
        );
        self.append_delivery_event(event)
    }

    fn append_delivery_event(&mut self, event: Event) -> Result<Event, DispatchError> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|database| database_error("begin delivery fact", database))?;
        let retained = append_runtime_event(&transaction, event)?.event;
        transaction
            .commit()
            .map_err(|database| database_error("commit delivery fact", database))?;
        Ok(retained)
    }
}

fn validate_non_empty(value: &str, field: &'static str) -> Result<(), DispatchError> {
    if value.is_empty() {
        return Err(DispatchError::InvalidCoordinationInput { field });
    }
    Ok(())
}

fn terminal_base_payload(existing: &Delivery, status: DeliveryStatus) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert(
        "delivery_id".to_owned(),
        Value::String(existing.delivery_id.clone()),
    );
    payload.insert(
        "queue_item_id".to_owned(),
        Value::String(existing.queue_item_id.as_str().to_owned()),
    );
    payload.insert(
        "event_id".to_owned(),
        Value::String(existing.event_id.clone()),
    );
    payload.insert(
        "target_agent".to_owned(),
        Value::String(existing.target_agent.clone()),
    );
    payload.insert(
        "stage_id".to_owned(),
        Value::String(existing.stage_id.clone()),
    );
    payload.insert(
        "stage_path".to_owned(),
        Value::String(existing.stage_path.clone()),
    );
    payload.insert("status".to_owned(), Value::String(status.to_string()));
    payload
}

fn terminal_delivery_event(
    identity: RuntimeEventIdentity,
    event_type: &str,
    existing: &Delivery,
    payload: Map<String, Value>,
    status: DeliveryStatus,
) -> Event {
    Event {
        id: identity.id().to_owned(),
        event_type: event_type.to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!("delivery:{}:{status}", existing.delivery_id)),
        caused_by: Some(existing.event_id.clone()),
        session_id: existing.session_id.as_ref().map(ToString::to_string),
        run_id: existing.run_id.as_ref().map(ToString::to_string),
        turn_id: None,
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(super) fn index_delivery(connection: &Connection, event: &Event) -> Result<(), DispatchError> {
    let status = lifecycle_delivery_status(event)?;
    let delivery_id = required_runtime_id(event, "delivery_id")?;
    let previous = connection
        .query_row(
            "SELECT status FROM deliveries WHERE delivery_id = ?1",
            params![&delivery_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| database_error("read delivery status", error))?;
    let previous_status = previous
        .as_deref()
        .map(DeliveryStatus::from_str)
        .transpose()
        .map_err(|_error| corrupt_projection("deliveries", "status"))?;
    if !DeliveryStatus::can_transition(previous_status, status) {
        return Err(invalid_lifecycle(event, "status"));
    }

    match status {
        DeliveryStatus::Prepared => {
            let queue_item_id = required_runtime_id(event, "queue_item_id")?;
            let queue_item_id = QueueItemId::from_str(&queue_item_id)
                .map_err(|_error| invalid_lifecycle(event, "queue_item_id"))?;
            let input_event_id = required_runtime_id(event, "event_id")?;
            let target_agent = required_payload_string(event, "target_agent", false)?;
            let session_id = optional_payload_string(event, "session_id")?;
            validate_optional_runtime_id(event, "session_id", session_id.as_deref())?;
            let run_id = optional_payload_string(event, "run_id")?;
            validate_optional_runtime_id(event, "run_id", run_id.as_deref())?;
            let stage_id = required_payload_string(event, "stage_id", false)?;
            let stage_path = required_payload_string(event, "stage_path", false)?;
            let base_path = required_payload_string(event, "base_path", false)?;
            let landing_policy = required_payload_string(event, "landing_policy", false)?;
            let branch = optional_payload_string(event, "branch")?;
            connection
                .execute(
                    "INSERT INTO deliveries (
                        delivery_id, queue_item_id, event_id, target_agent,
                        session_id, run_id, stage_id, stage_path, base_path,
                        landing_policy, status, branch, prepared_event_id,
                        updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'prepared', ?11, ?12, ?13)",
                    params![
                        delivery_id,
                        queue_item_id.as_str(),
                        input_event_id,
                        target_agent,
                        session_id,
                        run_id,
                        stage_id,
                        stage_path,
                        base_path,
                        landing_policy,
                        branch,
                        event.id,
                        event.timestamp_ms,
                    ],
                )
                .map_err(|error| database_error("insert prepared delivery", error))?;
        }
        DeliveryStatus::Merged => {
            let commit_sha = optional_payload_string(event, "commit_sha")?;
            let branch = optional_payload_string(event, "branch")?;
            let files = optional_string_list(event, "files")?;
            let files_json = serde_json::to_string(&files)
                .map_err(|_error| invalid_lifecycle(event, "files"))?;
            connection
                .execute(
                    "UPDATE deliveries
                     SET status = 'merged',
                         commit_sha = ?1,
                         branch = COALESCE(?2, branch),
                         files_json = ?3,
                         terminal_event_id = ?4,
                         updated_at = ?5
                     WHERE delivery_id = ?6",
                    params![
                        commit_sha,
                        branch,
                        files_json,
                        event.id,
                        event.timestamp_ms,
                        delivery_id,
                    ],
                )
                .map_err(|error| database_error("update merged delivery", error))?;
        }
        DeliveryStatus::Conflicted => {
            let conflict_paths = optional_string_list(event, "conflict_paths")?;
            let conflict_paths_json = serde_json::to_string(&conflict_paths)
                .map_err(|_error| invalid_lifecycle(event, "conflict_paths"))?;
            let error_text = required_payload_string(event, "error", false)?;
            connection
                .execute(
                    "UPDATE deliveries
                     SET status = 'conflicted',
                         conflict_paths_json = ?1,
                         error = ?2,
                         terminal_event_id = ?3,
                         updated_at = ?4
                     WHERE delivery_id = ?5",
                    params![
                        conflict_paths_json,
                        error_text,
                        event.id,
                        event.timestamp_ms,
                        delivery_id,
                    ],
                )
                .map_err(|error| database_error("update conflicted delivery", error))?;
        }
        DeliveryStatus::Aborted => {
            let error_text = required_payload_string(event, "error", false)?;
            connection
                .execute(
                    "UPDATE deliveries
                     SET status = 'aborted',
                         error = ?1,
                         terminal_event_id = ?2,
                         updated_at = ?3
                     WHERE delivery_id = ?4",
                    params![error_text, event.id, event.timestamp_ms, delivery_id],
                )
                .map_err(|error| database_error("update aborted delivery", error))?;
        }
    }
    Ok(())
}

fn lifecycle_delivery_status(event: &Event) -> Result<DeliveryStatus, DispatchError> {
    let suffix = event.event_type.rsplit('.').next().unwrap_or_default();
    let expected = DeliveryStatus::from_str(suffix)
        .map_err(|_error| invalid_lifecycle(event, "event_type"))?;
    let actual = match event.payload.get("status") {
        Some(Value::String(status)) => {
            DeliveryStatus::from_str(status).map_err(|_error| invalid_lifecycle(event, "status"))?
        }
        Some(_) => return Err(invalid_lifecycle(event, "status")),
        None => expected,
    };
    if actual != expected {
        return Err(invalid_lifecycle(event, "status"));
    }
    Ok(actual)
}

fn optional_string_list(event: &Event, field: &'static str) -> Result<Vec<String>, DispatchError> {
    let Some(value) = event.payload.get(field) else {
        return Ok(Vec::new());
    };
    let Value::Array(items) = value else {
        return Err(invalid_lifecycle(event, field));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(text) = item else {
            return Err(invalid_lifecycle(event, field));
        };
        out.push(text.clone());
    }
    Ok(out)
}

fn load_delivery(
    connection: &Connection,
    delivery_id: &str,
) -> Result<Option<Delivery>, DispatchError> {
    let sql = format!(
        "SELECT {DELIVERY_COLUMNS}
         FROM deliveries AS delivery
         WHERE delivery.delivery_id = ?1"
    );
    let stored = connection
        .query_row(&sql, params![delivery_id], StoredDelivery::from_row)
        .optional()
        .map_err(|error| database_error("read delivery", error))?;
    stored.map(StoredDelivery::into_model).transpose()
}

fn read_deliveries(
    connection: &Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<Delivery>, DispatchError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| database_error("prepare delivery read", error))?;
    let rows = statement
        .query_map(parameters, StoredDelivery::from_row)
        .map_err(|error| database_error("read deliveries", error))?;
    let mut deliveries = Vec::new();
    for row in rows {
        let stored = row.map_err(|error| database_error("read delivery row", error))?;
        deliveries.push(stored.into_model()?);
    }
    Ok(deliveries)
}

struct StoredDelivery {
    delivery_id: String,
    queue_item_id: String,
    event_id: String,
    target_agent: String,
    session_id: Option<String>,
    run_id: Option<String>,
    stage_id: String,
    stage_path: String,
    base_path: String,
    landing_policy: String,
    status: String,
    commit_sha: Option<String>,
    branch: Option<String>,
    files_json: String,
    conflict_paths_json: String,
    error: Option<String>,
    updated_at: i64,
}

impl StoredDelivery {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            delivery_id: row.get(0)?,
            queue_item_id: row.get(1)?,
            event_id: row.get(2)?,
            target_agent: row.get(3)?,
            session_id: row.get(4)?,
            run_id: row.get(5)?,
            stage_id: row.get(6)?,
            stage_path: row.get(7)?,
            base_path: row.get(8)?,
            landing_policy: row.get(9)?,
            status: row.get(10)?,
            commit_sha: row.get(11)?,
            branch: row.get(12)?,
            files_json: row.get(13)?,
            conflict_paths_json: row.get(14)?,
            error: row.get(15)?,
            updated_at: row.get(16)?,
        })
    }

    fn into_model(self) -> Result<Delivery, DispatchError> {
        let queue_item_id = QueueItemId::from_str(&self.queue_item_id)
            .map_err(|_error| corrupt_projection("deliveries", "queue_item_id"))?;
        let session_id = self
            .session_id
            .map(|id| SessionId::from_str(&id))
            .transpose()
            .map_err(|_error| corrupt_projection("deliveries", "session_id"))?;
        let run_id = self
            .run_id
            .map(|id| RunId::from_str(&id))
            .transpose()
            .map_err(|_error| corrupt_projection("deliveries", "run_id"))?;
        let status = DeliveryStatus::from_str(&self.status)
            .map_err(|_error| corrupt_projection("deliveries", "status"))?;
        let files: Vec<String> = serde_json::from_str(&self.files_json)
            .map_err(|_error| corrupt_projection("deliveries", "files_json"))?;
        let conflict_paths: Vec<String> = serde_json::from_str(&self.conflict_paths_json)
            .map_err(|_error| corrupt_projection("deliveries", "conflict_paths_json"))?;
        Ok(Delivery {
            delivery_id: self.delivery_id,
            queue_item_id,
            event_id: self.event_id,
            target_agent: self.target_agent,
            session_id,
            run_id,
            stage_id: self.stage_id,
            stage_path: self.stage_path,
            base_path: self.base_path,
            landing_policy: self.landing_policy,
            status,
            commit_sha: self.commit_sha,
            branch: self.branch,
            files,
            conflict_paths,
            error: self.error,
            updated_at: self.updated_at,
        })
    }
}
