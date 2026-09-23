//! Reads effects back from the `effects` projection.
//!
//! One column list and one row decoder keep every query's effects identical.

use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;

use super::{effect_status_is_terminal, parse_effect_semantics, parse_effect_status};
use crate::dispatch::Effect;
use crate::identity::QueueItemId;
use crate::sqlite::{DispatchError, corrupt_projection, database_error};

pub(super) fn load_effect(
    connection: &Connection,
    key: &str,
) -> Result<Option<Effect>, DispatchError> {
    let sql = format!(
        "SELECT {EFFECT_COLUMNS}
         FROM effects AS effect
         WHERE effect.effect_key = ?1"
    );
    let stored = connection
        .query_row(&sql, params![key], StoredEffect::from_row)
        .optional()
        .map_err(|database| database_error("read effect", database))?;
    stored.map(StoredEffect::into_model).transpose()
}

pub(super) const EFFECT_COLUMNS: &str = "effect.effect_key, effect.operation,
    effect.semantics, effect.scope, effect.queue_item_id,
    effect.params_json, effect.status, effect.result_json,
    effect.planned_event_id, effect.terminal_event_id, effect.updated_at,
    effect.delivery_attempts, effect.available_at";

pub(super) fn load_effects(connection: &Connection) -> Result<Vec<Effect>, DispatchError> {
    let sql = format!(
        "SELECT {EFFECT_COLUMNS}
         FROM effects AS effect
         JOIN journal_entries AS planned
           ON planned.event_id = effect.planned_event_id
         ORDER BY planned.cursor ASC, effect.effect_key ASC"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|database| database_error("prepare effect read", database))?;
    let rows = statement
        .query_map([], StoredEffect::from_row)
        .map_err(|database| database_error("read effects", database))?;
    let mut effects = Vec::new();
    for row in rows {
        let stored = row.map_err(|database| database_error("read effect", database))?;
        effects.push(stored.into_model()?);
    }
    Ok(effects)
}

pub(super) struct StoredEffect {
    key: String,
    operation: String,
    semantics: String,
    scope: String,
    queue_item_id: Option<String>,
    params_json: String,
    status: String,
    result_json: Option<String>,
    planned_event_id: String,
    terminal_event_id: Option<String>,
    updated_at: i64,
    delivery_attempts: i64,
    available_at: Option<i64>,
}

impl StoredEffect {
    pub(super) fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(StoredEffect {
            key: row.get(0)?,
            operation: row.get(1)?,
            semantics: row.get(2)?,
            scope: row.get(3)?,
            queue_item_id: row.get(4)?,
            params_json: row.get(5)?,
            status: row.get(6)?,
            result_json: row.get(7)?,
            planned_event_id: row.get(8)?,
            terminal_event_id: row.get(9)?,
            updated_at: row.get(10)?,
            delivery_attempts: row.get(11)?,
            available_at: row.get(12)?,
        })
    }

    pub(super) fn into_model(self) -> Result<Effect, DispatchError> {
        let Some(semantics) = parse_effect_semantics(&self.semantics) else {
            return Err(corrupt_projection("effects", "semantics"));
        };
        let queue_item_id = self
            .queue_item_id
            .map(|value| QueueItemId::from_str(&value))
            .transpose()
            .map_err(|_error| corrupt_projection("effects", "queue_item_id"))?;
        let params = match serde_json::from_str(&self.params_json) {
            Ok(Value::Object(params)) => params,
            _ => return Err(corrupt_projection("effects", "params_json")),
        };
        let Some(status) = parse_effect_status(&self.status) else {
            return Err(corrupt_projection("effects", "status"));
        };
        let result = self
            .result_json
            .map(|value| match serde_json::from_str(&value) {
                Ok(Value::Object(result)) => Ok(result),
                _ => Err(corrupt_projection("effects", "result_json")),
            })
            .transpose()?;
        if effect_status_is_terminal(status) != result.is_some() {
            return Err(corrupt_projection("effects", "result_json"));
        }
        let delivery_attempts = u32::try_from(self.delivery_attempts)
            .map_err(|_error| corrupt_projection("effects", "delivery_attempts"))?;
        Ok(Effect {
            key: self.key,
            operation: self.operation,
            semantics,
            scope: self.scope,
            queue_item_id,
            params,
            status,
            result,
            planned_event_id: self.planned_event_id,
            terminal_event_id: self.terminal_event_id,
            updated_at: self.updated_at,
            delivery_attempts,
            available_at: self.available_at,
        })
    }
}
