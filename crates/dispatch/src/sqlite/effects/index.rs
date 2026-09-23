//! Projects effect lifecycle events into the `effects` table.
//!
//! Live writes and projection rebuilds share this path and its transition
//! checks, so replay cannot accept an effect history a live write would refuse.

use std::str::FromStr;

use ansi_journal::Event;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value};

use super::{
    effect_idempotency_key, effect_semantics_str, effect_status_is_terminal, effect_status_str,
    parse_effect_semantics, parse_effect_status,
};
use crate::dispatch::{EffectDeliverySemantics, EffectStatus};
use crate::identity::QueueItemId;
use crate::sqlite::{
    DispatchError, database_error, invalid_lifecycle, optional_payload_string,
    required_payload_object, required_payload_string, required_runtime_id,
};

pub(in crate::sqlite) fn index_effect(
    connection: &Connection,
    event: &Event,
) -> Result<(), DispatchError> {
    let status = lifecycle_effect_status(event)?;
    let key = required_runtime_id(event, "effect_key")?;
    let operation = required_runtime_id(event, "operation")?;
    let semantics = required_runtime_id(event, "semantics")?;
    let Some(semantics) = parse_effect_semantics(&semantics) else {
        return Err(invalid_lifecycle(event, "semantics"));
    };
    let scope = required_runtime_id(event, "scope")?;
    let queue_item_id = optional_payload_string(event, "queue_item_id")?;
    if let Some(queue_item_id) = &queue_item_id {
        QueueItemId::from_str(queue_item_id)
            .map_err(|_error| invalid_lifecycle(event, "queue_item_id"))?;
    }
    let params = required_payload_object(event, "params")?;
    let params_json =
        serde_json::to_string(&params).map_err(|_error| invalid_lifecycle(event, "params"))?;
    let result = optional_payload_object(event, "result")?;
    let delivery_attempt = optional_payload_u32(event, "delivery_attempt")?;
    let retry_at = optional_payload_i64(event, "retry_at")?;
    let caused_by = event
        .caused_by
        .as_deref()
        .filter(|caused_by| !caused_by.is_empty())
        .ok_or_else(|| invalid_lifecycle(event, "caused_by"))?;
    let expected_idempotency_key = effect_idempotency_key(status, &key, delivery_attempt);
    if event.idempotency_key.as_deref() != Some(expected_idempotency_key.as_str()) {
        return Err(invalid_lifecycle(event, "idempotency_key"));
    }
    validate_effect_result(event, status, semantics, result.as_ref())?;

    if status == EffectStatus::Planned {
        if delivery_attempt.is_some() || retry_at.is_some() {
            return Err(invalid_lifecycle(event, "delivery_attempt"));
        }
        connection
            .execute(
                "INSERT INTO effects (
                    effect_key, operation, semantics, scope, queue_item_id,
                    params_json, status, result_json, caused_by,
                    planned_event_id, terminal_event_id, updated_at,
                    delivery_attempts, available_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'planned', NULL,
                           ?7, ?8, NULL, ?9, 0, ?9)",
                params![
                    key,
                    operation,
                    effect_semantics_str(semantics),
                    scope,
                    queue_item_id,
                    params_json,
                    caused_by,
                    &event.id,
                    event.timestamp_ms,
                ],
            )
            .map_err(|database| database_error("project effect planning", database))?;
        return Ok(());
    }

    let stored = connection
        .query_row(
            "SELECT operation, semantics, scope, queue_item_id,
                    params_json, status, caused_by, delivery_attempts
             FROM effects WHERE effect_key = ?1",
            params![key],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|database| database_error("read effect transition", database))?;
    let Some((
        stored_operation,
        stored_semantics,
        stored_scope,
        stored_queue_item_id,
        stored_params_json,
        stored_status,
        stored_caused_by,
        stored_delivery_attempts,
    )) = stored
    else {
        return Err(invalid_lifecycle(event, "effect_key"));
    };
    if stored_operation != operation
        || stored_semantics != effect_semantics_str(semantics)
        || stored_scope != scope
        || stored_queue_item_id != queue_item_id
        || stored_params_json != params_json
        || stored_caused_by != caused_by
    {
        return Err(invalid_lifecycle(event, "effect_identity"));
    }
    let Some(previous) = parse_effect_status(&stored_status) else {
        return Err(invalid_lifecycle(event, "status"));
    };
    validate_effect_transition(event, previous, status)?;
    let stored_delivery_attempts = u32::try_from(stored_delivery_attempts)
        .map_err(|_error| invalid_lifecycle(event, "delivery_attempt"))?;
    let next_delivery_attempts = if status == EffectStatus::Started {
        match delivery_attempt {
            Some(delivery_attempt) => {
                if delivery_attempt != stored_delivery_attempts.saturating_add(1) {
                    return Err(invalid_lifecycle(event, "delivery_attempt"));
                }
                delivery_attempt
            }
            None => stored_delivery_attempts,
        }
    } else {
        if delivery_attempt.is_some_and(|value| value != stored_delivery_attempts) {
            return Err(invalid_lifecycle(event, "delivery_attempt"));
        }
        stored_delivery_attempts
    };
    if status != EffectStatus::Failed && retry_at.is_some() {
        return Err(invalid_lifecycle(event, "retry_at"));
    }
    let result_json = result
        .map(|result| serde_json::to_string(&result))
        .transpose()
        .map_err(|_error| invalid_lifecycle(event, "result"))?;
    let terminal_event_id = effect_status_is_terminal(status).then_some(event.id.as_str());
    connection
        .execute(
            "UPDATE effects
             SET status = ?1, result_json = ?2,
                 terminal_event_id = ?3, updated_at = ?4,
                 delivery_attempts = ?5, available_at = ?6
             WHERE effect_key = ?7",
            params![
                effect_status_str(status),
                result_json,
                terminal_event_id,
                event.timestamp_ms,
                next_delivery_attempts,
                retry_at,
                key,
            ],
        )
        .map_err(|database| database_error("project effect transition", database))?;
    Ok(())
}

fn validate_effect_result(
    event: &Event,
    status: EffectStatus,
    semantics: EffectDeliverySemantics,
    result: Option<&Map<String, Value>>,
) -> Result<(), DispatchError> {
    if effect_status_is_terminal(status) != result.is_some() {
        return Err(invalid_lifecycle(event, "result"));
    }
    if status == EffectStatus::Ambiguous && semantics != EffectDeliverySemantics::UnsafeToRetry {
        return Err(invalid_lifecycle(event, "semantics"));
    }
    if status == EffectStatus::Failed && semantics == EffectDeliverySemantics::UnsafeToRetry {
        return Err(invalid_lifecycle(event, "status"));
    }
    Ok(())
}

fn validate_effect_transition(
    event: &Event,
    previous: EffectStatus,
    next: EffectStatus,
) -> Result<(), DispatchError> {
    let valid = matches!(
        (previous, next),
        (EffectStatus::Planned, EffectStatus::Started)
            | (EffectStatus::Failed, EffectStatus::Started)
            | (EffectStatus::Started, EffectStatus::Completed)
            | (EffectStatus::Started, EffectStatus::Failed)
            | (EffectStatus::Started, EffectStatus::Ambiguous)
    );
    if !valid {
        return Err(invalid_lifecycle(event, "status"));
    }
    Ok(())
}

fn optional_payload_object(
    event: &Event,
    field: &'static str,
) -> Result<Option<Map<String, Value>>, DispatchError> {
    match event.payload.get(field) {
        Some(Value::Object(value)) => Ok(Some(value.clone())),
        Some(Value::Null) | None => Ok(None),
        Some(_value) => Err(invalid_lifecycle(event, field)),
    }
}

fn optional_payload_i64(event: &Event, field: &'static str) -> Result<Option<i64>, DispatchError> {
    match event.payload.get(field) {
        Some(Value::Number(value)) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| invalid_lifecycle(event, field)),
        Some(Value::Null) | None => Ok(None),
        Some(_value) => Err(invalid_lifecycle(event, field)),
    }
}

fn optional_payload_u32(event: &Event, field: &'static str) -> Result<Option<u32>, DispatchError> {
    let Some(value) = optional_payload_i64(event, field)? else {
        return Ok(None);
    };
    let value = u32::try_from(value).map_err(|_error| invalid_lifecycle(event, field))?;
    if value == 0 {
        return Err(invalid_lifecycle(event, field));
    }
    Ok(Some(value))
}

fn lifecycle_effect_status(event: &Event) -> Result<EffectStatus, DispatchError> {
    let suffix = event.event_type.rsplit('.').next().unwrap_or_default();
    let Some(status) = parse_effect_status(suffix) else {
        return Err(invalid_lifecycle(event, "status"));
    };
    let supplied = required_payload_string(event, "status", false)?;
    if supplied != suffix {
        return Err(invalid_lifecycle(event, "status"));
    }
    Ok(status)
}
