//! Builds the journal events an attempt's start, failure, or completion appends.
//!
//! Keeping the payload shapes here means every writer emits the same fields that
//! projection indexing and replay read back.

use std::collections::HashSet;

use ansi_journal::Event;
use jiff::Timestamp;
use serde_json::{Map, Value};

use crate::dispatch::{
    Attempt, AttemptCompletion, AttemptControl, QueueItem, RuntimeEventIdentity, WaitArm, WaitMode,
};
use crate::identity::{
    AttemptId, RunId, queue_item_attempt_idempotency_key, queue_item_idempotency_key,
};
use crate::sqlite::DispatchError;
use crate::sqlite::routing::queue_item_payload;
use crate::state::{
    AttemptFailureCode, AttemptStatus, FailureClass, QueueItemStatus, RetryPolicy,
    classify_attempt_failure_code,
};

pub(super) fn claimed_queue_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    queue_item: &QueueItem,
    attempt_number: u32,
    run_id: &RunId,
) -> Event {
    let mut payload = queue_item_payload(queue_item, QueueItemStatus::Claimed);
    payload.insert("attempt_number".to_owned(), Value::from(attempt_number));
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.queue_item.claimed".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(queue_item_attempt_idempotency_key(
            &queue_item.event_id,
            &queue_item.target_agent,
            QueueItemStatus::Claimed,
            attempt_number,
        )),
        caused_by: Some(queue_item.event_id.clone()),
        session_id: queue_item.session_id.as_ref().map(ToString::to_string),
        run_id: Some(run_id.to_string()),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(super) struct AttemptStartFields<'a> {
    pub(super) attempt_id: &'a AttemptId,
    pub(super) attempt_number: u32,
    pub(super) run_id: &'a RunId,
    pub(super) worker_name: &'a str,
    pub(super) started_at: &'a str,
}

pub(super) fn started_attempt_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    queue_item: &QueueItem,
    fields: &AttemptStartFields<'_>,
) -> Event {
    let mut payload = Map::new();
    payload.insert(
        "attempt_id".to_owned(),
        Value::String(fields.attempt_id.to_string()),
    );
    payload.insert(
        "queue_item_id".to_owned(),
        Value::String(queue_item.id.to_string()),
    );
    payload.insert(
        "event_id".to_owned(),
        Value::String(queue_item.event_id.clone()),
    );
    payload.insert(
        "attempt_number".to_owned(),
        Value::from(fields.attempt_number),
    );
    payload.insert(
        "target_agent".to_owned(),
        Value::String(queue_item.target_agent.clone()),
    );
    payload.insert("status".to_owned(), Value::String("running".to_owned()));
    payload.insert(
        "started_at".to_owned(),
        Value::String(fields.started_at.to_owned()),
    );
    payload.insert("finished_at".to_owned(), Value::Null);
    payload.insert("error".to_owned(), Value::Null);
    payload.insert(
        "session_id".to_owned(),
        queue_item
            .session_id
            .as_ref()
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "run_id".to_owned(),
        Value::String(fields.run_id.to_string()),
    );
    payload.insert(
        "worker_name".to_owned(),
        Value::String(fields.worker_name.to_owned()),
    );
    if let Some(project_revision) = &queue_item.project_revision {
        payload.insert(
            "project_revision".to_owned(),
            Value::String(project_revision.clone()),
        );
    }
    Event {
        id: identity.id().to_owned(),
        event_type: crate::event_types::ATTEMPT_STARTED.to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!(
            "attempt:{}:{}:started",
            queue_item.id, fields.attempt_number
        )),
        caused_by: Some(queue_item.event_id.clone()),
        session_id: queue_item.session_id.as_ref().map(ToString::to_string),
        run_id: Some(fields.run_id.to_string()),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

/// How many arms one wait may have.
pub(in crate::sqlite) const MAX_WAIT_ARMS: usize = 16;

pub(super) fn completion_controls(
    completion: &AttemptCompletion,
) -> Result<(Timestamp, Vec<AttemptControl>), DispatchError> {
    let completed_at = parse_completion_timestamp(&completion.finished_at, "finished_at")?;
    validate_optional_completion_string(&completion.metadata, "final_answer")?;
    validate_optional_completion_array(&completion.metadata, "tool_calls")?;
    if let Some(value) = completion.metadata.get("usage")
        && !value.is_object()
    {
        return Err(invalid_completion("usage"));
    }
    let mut controls = completion.controls.clone();
    let mut positions = HashSet::new();
    for control in &controls {
        let position = control.position();
        if !positions.insert(position) {
            return Err(invalid_completion("control.position"));
        }
        match control {
            AttemptControl::Publish {
                handle,
                event_type,
                payload: _payload,
                at,
                position: _position,
            } => {
                validate_completion_control_string(handle, "publish_event_requests.handle")?;
                validate_completion_control_string(
                    event_type,
                    "publish_event_requests.event_type",
                )?;
                if let Some(at) = at {
                    validate_completion_control_string(at, "publish_event_requests.at")?;
                    parse_completion_timestamp(at, "publish_event_requests.at")?;
                }
            }
            AttemptControl::Wait {
                handle,
                arms,
                mode: _mode,
                deadline,
                position: _position,
            } => {
                validate_completion_control_string(handle, "wait_requests.handle")?;
                if arms.is_empty() || arms.len() > MAX_WAIT_ARMS {
                    return Err(invalid_completion("wait_requests.arms"));
                }
                for arm in arms {
                    validate_completion_control_string(
                        &arm.event_type,
                        "wait_requests.event_type",
                    )?;
                    crate::routing::validate_payload_filter(&arm.filter)
                        .map_err(|_error| invalid_completion("wait_requests.where"))?;
                }
                if let Some(deadline) = deadline {
                    validate_completion_control_string(deadline, "wait_requests.deadline")?;
                    parse_completion_timestamp(deadline, "wait_requests.deadline")?;
                }
            }
            AttemptControl::Cancel {
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position: _position,
            } => {
                validate_completion_control_string(handle, "cancel_requests.handle")?;
                if let Some(reason) = reason {
                    validate_completion_control_string(reason, "cancel_requests.reason")?;
                }
                validate_completion_control_string(
                    source_agent_id,
                    "cancel_requests.source_agent_id",
                )?;
                validate_completion_control_string(
                    source_session_id,
                    "cancel_requests.source_session_id",
                )?;
            }
            AttemptControl::Watch {
                handle,
                arm,
                position: _position,
            } => {
                validate_completion_control_string(handle, "mailbox_requests.handle")?;
                validate_completion_control_string(&arm.event_type, "mailbox_requests.event_type")?;
                if arm.event_type.starts_with("runtime.") || arm.is_mailbox() {
                    return Err(invalid_completion("mailbox_requests.event_type"));
                }
                crate::routing::validate_payload_filter(&arm.filter)
                    .map_err(|_error| invalid_completion("mailbox_requests.where"))?;
            }
            AttemptControl::Unwatch {
                handle,
                position: _position,
            } => {
                validate_completion_control_string(handle, "mailbox_requests.handle")?;
            }
            AttemptControl::Ack {
                event_ids,
                through,
                position: _position,
            } => {
                if event_ids.is_empty() && through.is_none() {
                    return Err(invalid_completion("mailbox_requests.event_ids"));
                }
                for event_id in event_ids.iter().chain(through) {
                    validate_completion_control_string(event_id, "mailbox_requests.event_ids")?;
                }
            }
        }
    }
    controls.sort_by_key(AttemptControl::position);
    Ok((completed_at, controls))
}

pub(super) fn completion_result(
    completion: &AttemptCompletion,
    controls: &[AttemptControl],
) -> Result<Map<String, Value>, DispatchError> {
    for field in [
        "publish_event_requests",
        "wait_requests",
        "cancel_requests",
        "mailbox_requests",
        "content_promotions",
    ] {
        if completion.metadata.contains_key(field) {
            return Err(invalid_completion(field));
        }
    }

    let mut publish_requests = Vec::new();
    let mut wait_requests = Vec::new();
    let mut cancel_requests = Vec::new();
    let mut mailbox_requests = Vec::new();
    for control in controls {
        match control {
            AttemptControl::Publish {
                handle,
                event_type,
                payload,
                at,
                position,
            } => {
                publish_requests.push(json_object([
                    ("handle", Value::String(handle.clone())),
                    ("event_type", Value::String(event_type.clone())),
                    ("payload", Value::Object(payload.clone())),
                    (
                        "at",
                        at.as_ref()
                            .map(|value| Value::String(value.clone()))
                            .unwrap_or(Value::Null),
                    ),
                    ("position", Value::from(*position)),
                ]));
            }
            AttemptControl::Wait {
                handle,
                arms,
                mode,
                deadline,
                position,
            } => {
                let mut request = Map::new();
                request.insert("handle".to_owned(), Value::String(handle.clone()));
                insert_wait_arms(&mut request, arms, *mode);
                request.insert(
                    "deadline".to_owned(),
                    deadline
                        .as_ref()
                        .map(|value| Value::String(value.clone()))
                        .unwrap_or(Value::Null),
                );
                request.insert("position".to_owned(), Value::from(*position));
                wait_requests.push(Value::Object(request));
            }
            AttemptControl::Cancel {
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position,
            } => {
                cancel_requests.push(json_object([
                    ("handle", Value::String(handle.clone())),
                    (
                        "reason",
                        reason
                            .as_ref()
                            .map(|value| Value::String(value.clone()))
                            .unwrap_or(Value::Null),
                    ),
                    ("source_agent_id", Value::String(source_agent_id.clone())),
                    (
                        "source_session_id",
                        Value::String(source_session_id.clone()),
                    ),
                    ("position", Value::from(*position)),
                ]));
            }
            AttemptControl::Watch {
                handle,
                arm,
                position,
            } => {
                let mut request = Map::new();
                request.insert("op".to_owned(), Value::String("watch".to_owned()));
                request.insert("handle".to_owned(), Value::String(handle.clone()));
                insert_watch_arm(&mut request, arm);
                request.insert("position".to_owned(), Value::from(*position));
                mailbox_requests.push(Value::Object(request));
            }
            AttemptControl::Unwatch { handle, position } => {
                mailbox_requests.push(json_object([
                    ("op", Value::String("unwatch".to_owned())),
                    ("handle", Value::String(handle.clone())),
                    ("position", Value::from(*position)),
                ]));
            }
            AttemptControl::Ack {
                event_ids,
                through,
                position,
            } => {
                let mut request = Map::new();
                request.insert("op".to_owned(), Value::String("ack".to_owned()));
                insert_acked(&mut request, event_ids, through.as_deref());
                request.insert("position".to_owned(), Value::from(*position));
                mailbox_requests.push(Value::Object(request));
            }
        }
    }

    let mut result = completion.metadata.clone();
    if !publish_requests.is_empty() {
        result.insert(
            "publish_event_requests".to_owned(),
            Value::Array(publish_requests),
        );
    }
    if !wait_requests.is_empty() {
        result.insert("wait_requests".to_owned(), Value::Array(wait_requests));
    }
    if !cancel_requests.is_empty() {
        result.insert("cancel_requests".to_owned(), Value::Array(cancel_requests));
    }
    if !mailbox_requests.is_empty() {
        result.insert(
            "mailbox_requests".to_owned(),
            Value::Array(mailbox_requests),
        );
    }
    Ok(result)
}

/// Writes what a watch listens for into a request or a creation payload.
fn insert_watch_arm(target: &mut Map<String, Value>, arm: &WaitArm) {
    target.insert(
        "event_type".to_owned(),
        Value::String(arm.event_type.clone()),
    );
    target.insert("fields".to_owned(), Value::Object(arm.fields.clone()));
    if !arm.filter.is_empty() {
        target.insert("where".to_owned(), Value::Object(arm.filter.clone()));
    }
}

/// Writes which messages an acknowledgement consumes.
fn insert_acked(target: &mut Map<String, Value>, event_ids: &[String], through: Option<&str>) {
    target.insert(
        "event_ids".to_owned(),
        Value::Array(event_ids.iter().cloned().map(Value::String).collect()),
    );
    if let Some(through) = through {
        target.insert("through".to_owned(), Value::String(through.to_owned()));
    }
}

/// Writes what a wait listens for into a request or a creation payload.
///
/// The first arm sits at the top as `event_type`, `fields` and `where`, the
/// shape a wait on one event type has always had; `where` is absent for an
/// arm without a clause. A wait with several arms, or one that needs every
/// arm, also lists all of them under `arms` and names its `mode`.
fn insert_wait_arms(target: &mut Map<String, Value>, arms: &[WaitArm], mode: WaitMode) {
    let Some(first) = arms.first() else {
        return;
    };
    target.insert(
        "event_type".to_owned(),
        Value::String(first.event_type.clone()),
    );
    target.insert("fields".to_owned(), Value::Object(first.fields.clone()));
    if !first.filter.is_empty() {
        target.insert("where".to_owned(), Value::Object(first.filter.clone()));
    }
    if arms.len() > 1 || mode == WaitMode::All || first.from_cursor.is_some() {
        let listed = arms
            .iter()
            .map(|arm| serde_json::to_value(arm).expect("an arm is plain JSON"))
            .collect();
        target.insert("arms".to_owned(), Value::Array(listed));
        target.insert("mode".to_owned(), Value::String(mode.as_str().to_owned()));
    }
}

fn json_object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let mut object = Map::new();
    for (key, value) in fields {
        object.insert(key.to_owned(), value);
    }
    Value::Object(object)
}

fn validate_optional_completion_array(
    result: &Map<String, Value>,
    field: &'static str,
) -> Result<(), DispatchError> {
    match result.get(field) {
        Some(Value::Array(_)) | None => Ok(()),
        Some(_value) => Err(invalid_completion(field)),
    }
}

fn validate_optional_completion_string(
    result: &Map<String, Value>,
    field: &'static str,
) -> Result<(), DispatchError> {
    match result.get(field) {
        Some(Value::String(_)) | None => Ok(()),
        Some(_value) => Err(invalid_completion(field)),
    }
}

fn validate_completion_control_string(
    value: &str,
    field: &'static str,
) -> Result<(), DispatchError> {
    if value.is_empty() {
        return Err(invalid_completion(field));
    }
    Ok(())
}

fn parse_completion_timestamp(
    value: &str,
    field: &'static str,
) -> Result<Timestamp, DispatchError> {
    value
        .parse::<Timestamp>()
        .map_err(|_error| invalid_completion(field))
}

fn invalid_completion(field: &'static str) -> DispatchError {
    DispatchError::InvalidCompletion { field }
}

pub(super) fn completed_attempt_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    attempt: &Attempt,
    completion: &AttemptCompletion,
    result: &Map<String, Value>,
) -> Event {
    let mut payload = attempt_payload(attempt, AttemptStatus::Completed);
    payload.insert(
        "finished_at".to_owned(),
        Value::String(completion.finished_at.clone()),
    );
    payload.insert("result".to_owned(), Value::Object(result.clone()));
    let summary = result.get("summary").or_else(|| result.get("final_answer"));
    if let Some(Value::String(summary)) = summary {
        payload.insert("summary".to_owned(), Value::String(summary.clone()));
    }
    for key in ["tool_calls", "usage"] {
        if let Some(value) = result.get(key) {
            payload.insert(key.to_owned(), value.clone());
        }
    }
    Event {
        id: identity.id().to_owned(),
        event_type: crate::event_types::ATTEMPT_COMPLETED.to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(crate::identity::attempt_idempotency_key(
            &attempt.queue_item_id,
            attempt.attempt_number,
            AttemptStatus::Completed,
        )),
        caused_by: Some(input.id.clone()),
        session_id: attempt.session_id.as_ref().map(ToString::to_string),
        run_id: attempt.run_id.as_ref().map(ToString::to_string),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(super) fn completion_control_event(
    identity: &RuntimeEventIdentity,
    control: &AttemptControl,
    completed_at: Timestamp,
    input: &Event,
    queue_item: &QueueItem,
    attempt: &Attempt,
    completed_attempt: &Event,
) -> Result<Event, DispatchError> {
    let session_id = attempt.session_id.as_ref().map(ToString::to_string);
    let run_id = attempt.run_id.as_ref().map(ToString::to_string);
    match control {
        AttemptControl::Publish {
            position,
            handle,
            event_type,
            payload,
            at,
        } => {
            let immediate = match at {
                Some(at) => {
                    parse_completion_timestamp(at, "publish_event_requests.at")? <= completed_at
                }
                None => true,
            };
            if immediate {
                return Ok(Event {
                    id: identity.id().to_owned(),
                    event_type: event_type.clone(),
                    source: format!("agent:{}", attempt.target_agent),
                    payload: payload.clone(),
                    idempotency_key: Some(format!("agent.publish:{}:{position}", queue_item.id)),
                    caused_by: Some(completed_attempt.id.clone()),
                    session_id,
                    run_id,
                    turn_id: input.turn_id.clone(),
                    timestamp_ms: identity.timestamp_ms(),
                    cursor: None,
                });
            }
            let mut deferred = Map::new();
            deferred.insert("handle".to_owned(), Value::String(handle.clone()));
            deferred.insert("event_type".to_owned(), Value::String(event_type.clone()));
            deferred.insert("payload".to_owned(), Value::Object(payload.clone()));
            deferred.insert(
                "publish_at".to_owned(),
                at.as_ref()
                    .map(|at| Value::String(at.clone()))
                    .unwrap_or(Value::Null),
            );
            deferred.insert(
                "source_agent_id".to_owned(),
                Value::String(attempt.target_agent.clone()),
            );
            deferred.insert(
                "source_session_id".to_owned(),
                session_id.clone().map(Value::String).unwrap_or(Value::Null),
            );
            deferred.insert(
                "source_queue_item_id".to_owned(),
                Value::String(queue_item.id.to_string()),
            );
            deferred.insert("position".to_owned(), Value::from(*position));
            Ok(Event {
                id: identity.id().to_owned(),
                event_type: "runtime.deferred_publication.created".to_owned(),
                source: "ansi".to_owned(),
                payload: deferred,
                idempotency_key: Some(format!("agent.defer:{}:{position}", queue_item.id)),
                caused_by: Some(completed_attempt.id.clone()),
                session_id,
                run_id,
                turn_id: input.turn_id.clone(),
                timestamp_ms: identity.timestamp_ms(),
                cursor: None,
            })
        }
        AttemptControl::Wait {
            position,
            handle,
            arms,
            mode,
            deadline,
        } => {
            let mut wait = Map::new();
            wait.insert("handle".to_owned(), Value::String(handle.clone()));
            wait.insert(
                "agent_id".to_owned(),
                Value::String(attempt.target_agent.clone()),
            );
            wait.insert(
                "session_id".to_owned(),
                session_id.clone().map(Value::String).unwrap_or(Value::Null),
            );
            insert_wait_arms(&mut wait, arms, *mode);
            wait.insert(
                "deadline".to_owned(),
                deadline
                    .as_ref()
                    .map(|value| Value::String(value.clone()))
                    .unwrap_or(Value::Null),
            );
            wait.insert(
                "source_queue_item_id".to_owned(),
                Value::String(queue_item.id.to_string()),
            );
            // The wait listens from where its turn took its input, so an
            // event that arrived while the turn ran is not missed.
            wait.insert(
                "from_cursor".to_owned(),
                Value::from(queue_item.input_cursor),
            );
            wait.insert(
                "project_revision".to_owned(),
                queue_item
                    .project_revision
                    .as_ref()
                    .map(|value| Value::String(value.clone()))
                    .unwrap_or(Value::Null),
            );
            Ok(Event {
                id: identity.id().to_owned(),
                event_type: "runtime.wait.created".to_owned(),
                source: "ansi".to_owned(),
                payload: wait,
                idempotency_key: Some(format!("agent.wait:{}:{position}", queue_item.id)),
                caused_by: Some(completed_attempt.id.clone()),
                session_id,
                run_id,
                turn_id: input.turn_id.clone(),
                timestamp_ms: identity.timestamp_ms(),
                cursor: None,
            })
        }
        AttemptControl::Watch {
            handle,
            arm,
            position,
        } => {
            let mut watch = Map::new();
            watch.insert("handle".to_owned(), Value::String(handle.clone()));
            watch.insert(
                "agent_id".to_owned(),
                Value::String(attempt.target_agent.clone()),
            );
            watch.insert(
                "session_id".to_owned(),
                session_id.clone().map(Value::String).unwrap_or(Value::Null),
            );
            insert_watch_arm(&mut watch, arm);
            watch.insert(
                "source_queue_item_id".to_owned(),
                Value::String(queue_item.id.to_string()),
            );
            // Like a wait, a watch listens from where its turn took its
            // input: what arrived while the turn ran is mail.
            watch.insert(
                "from_cursor".to_owned(),
                Value::from(queue_item.input_cursor),
            );
            Ok(Event {
                id: identity.id().to_owned(),
                event_type: "runtime.watch.added".to_owned(),
                source: "ansi".to_owned(),
                payload: watch,
                idempotency_key: Some(format!("agent.watch:{}:{position}", queue_item.id)),
                caused_by: Some(completed_attempt.id.clone()),
                session_id,
                run_id,
                turn_id: input.turn_id.clone(),
                timestamp_ms: identity.timestamp_ms(),
                cursor: None,
            })
        }
        AttemptControl::Unwatch { handle, position } => {
            let mut removed = Map::new();
            removed.insert("handle".to_owned(), Value::String(handle.clone()));
            removed.insert(
                "session_id".to_owned(),
                session_id.clone().map(Value::String).unwrap_or(Value::Null),
            );
            removed.insert(
                "source_queue_item_id".to_owned(),
                Value::String(queue_item.id.to_string()),
            );
            Ok(Event {
                id: identity.id().to_owned(),
                event_type: "runtime.watch.removed".to_owned(),
                source: "ansi".to_owned(),
                payload: removed,
                idempotency_key: Some(format!("agent.unwatch:{}:{position}", queue_item.id)),
                caused_by: Some(completed_attempt.id.clone()),
                session_id,
                run_id,
                turn_id: input.turn_id.clone(),
                timestamp_ms: identity.timestamp_ms(),
                cursor: None,
            })
        }
        AttemptControl::Ack {
            event_ids,
            through,
            position,
        } => {
            let mut consumed = Map::new();
            consumed.insert(
                "session_id".to_owned(),
                session_id.clone().map(Value::String).unwrap_or(Value::Null),
            );
            insert_acked(&mut consumed, event_ids, through.as_deref());
            consumed.insert(
                "source_queue_item_id".to_owned(),
                Value::String(queue_item.id.to_string()),
            );
            Ok(Event {
                id: identity.id().to_owned(),
                event_type: "runtime.mailbox.consumed".to_owned(),
                source: "ansi".to_owned(),
                payload: consumed,
                idempotency_key: Some(format!("agent.ack:{}:{position}", queue_item.id)),
                caused_by: Some(completed_attempt.id.clone()),
                session_id,
                run_id,
                turn_id: input.turn_id.clone(),
                timestamp_ms: identity.timestamp_ms(),
                cursor: None,
            })
        }
        AttemptControl::Cancel { .. } => Err(invalid_completion("control")),
    }
}

pub(super) fn completed_queue_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    queue_item: &QueueItem,
    attempt: &Attempt,
    result: &Map<String, Value>,
) -> Event {
    let mut payload = queue_item_payload(queue_item, QueueItemStatus::Completed);
    payload.insert("result".to_owned(), Value::Object(result.clone()));
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.queue_item.completed".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(queue_item_idempotency_key(
            &queue_item.event_id,
            &queue_item.target_agent,
            QueueItemStatus::Completed,
        )),
        caused_by: Some(input.id.clone()),
        session_id: queue_item.session_id.as_ref().map(ToString::to_string),
        run_id: attempt.run_id.as_ref().map(ToString::to_string),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(in crate::sqlite) struct AttemptFailureFields<'a> {
    pub(in crate::sqlite) finished_at: &'a str,
    pub(in crate::sqlite) error: &'a str,
    pub(in crate::sqlite) error_code: AttemptFailureCode,
    pub(in crate::sqlite) retry_policy: RetryPolicy,
    pub(in crate::sqlite) now_ms: i64,
}

pub(in crate::sqlite) fn failed_attempt_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    attempt: &Attempt,
    failure: &AttemptFailureFields<'_>,
) -> Event {
    let mut payload = attempt_payload(attempt, AttemptStatus::Failed);
    payload.insert(
        "finished_at".to_owned(),
        Value::String(failure.finished_at.to_owned()),
    );
    payload.insert("error".to_owned(), Value::String(failure.error.to_owned()));
    payload.insert(
        "error_code".to_owned(),
        Value::String(failure.error_code.to_string()),
    );
    Event {
        id: identity.id().to_owned(),
        event_type: crate::event_types::ATTEMPT_FAILED.to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(crate::identity::attempt_idempotency_key(
            &attempt.queue_item_id,
            attempt.attempt_number,
            AttemptStatus::Failed,
        )),
        caused_by: Some(input.id.clone()),
        session_id: attempt.session_id.as_ref().map(ToString::to_string),
        run_id: attempt.run_id.as_ref().map(ToString::to_string),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(in crate::sqlite) fn failed_queue_disposition_event(
    identity: &RuntimeEventIdentity,
    input: &Event,
    queue_item: &QueueItem,
    attempt: &Attempt,
    failure: &AttemptFailureFields<'_>,
) -> Result<Event, DispatchError> {
    let failure_class = classify_attempt_failure_code(failure.error_code);
    let retry = failure_class == FailureClass::Retryable
        && failure
            .retry_policy
            .permits_retry_after(attempt.attempt_number);
    let (event_type, idempotency_key, payload) = if retry {
        let delay_ms = failure
            .retry_policy
            .delay_ms(attempt.attempt_number)
            .map_err(|_error| DispatchError::InvalidCoordinationInput {
                field: "retry_policy",
            })?;
        let delay_ms =
            i64::try_from(delay_ms).map_err(|_error| DispatchError::InvalidCoordinationInput {
                field: "retry_policy",
            })?;
        let not_before = failure.now_ms.checked_add(delay_ms).ok_or(
            DispatchError::InvalidCoordinationInput {
                field: "not_before",
            },
        )?;
        let next_attempt = attempt.attempt_number.checked_add(1).ok_or(
            DispatchError::InvalidCoordinationInput {
                field: "attempt_number",
            },
        )?;
        let mut payload = queue_item_payload(queue_item, QueueItemStatus::Available);
        payload.insert("not_before".to_owned(), Value::from(not_before));
        (
            "runtime.queue_item.available",
            queue_item_attempt_idempotency_key(
                &queue_item.event_id,
                &queue_item.target_agent,
                QueueItemStatus::Available,
                next_attempt,
            ),
            payload,
        )
    } else {
        let reason = if failure_class == FailureClass::Permanent {
            "permanent"
        } else {
            "exhausted"
        };
        let mut payload = queue_item_payload(queue_item, QueueItemStatus::DeadLettered);
        payload.insert("reason".to_owned(), Value::String(reason.to_owned()));
        payload.insert(
            "attempt_count".to_owned(),
            Value::from(attempt.attempt_number),
        );
        payload.insert(
            "last_attempt_id".to_owned(),
            Value::String(attempt.id.to_string()),
        );
        payload.insert(
            "dead_lettered_at".to_owned(),
            Value::String(failure.finished_at.to_owned()),
        );
        let mut last_error = Map::new();
        last_error.insert(
            "code".to_owned(),
            Value::String(failure.error_code.to_string()),
        );
        last_error.insert(
            "message".to_owned(),
            Value::String(failure.error.to_owned()),
        );
        payload.insert("last_error".to_owned(), Value::Object(last_error));
        (
            "runtime.queue_item.dead_lettered",
            queue_item_attempt_idempotency_key(
                &queue_item.event_id,
                &queue_item.target_agent,
                QueueItemStatus::DeadLettered,
                attempt.attempt_number,
            ),
            payload,
        )
    };
    Ok(Event {
        id: identity.id().to_owned(),
        event_type: event_type.to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(idempotency_key),
        caused_by: Some(input.id.clone()),
        session_id: queue_item.session_id.as_ref().map(ToString::to_string),
        run_id: attempt.run_id.as_ref().map(ToString::to_string),
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    })
}

pub(in crate::sqlite) fn attempt_payload(
    attempt: &Attempt,
    status: AttemptStatus,
) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert(
        "attempt_id".to_owned(),
        Value::String(attempt.id.to_string()),
    );
    payload.insert(
        "queue_item_id".to_owned(),
        Value::String(attempt.queue_item_id.to_string()),
    );
    payload.insert(
        "event_id".to_owned(),
        Value::String(attempt.event_id.clone()),
    );
    payload.insert(
        "attempt_number".to_owned(),
        Value::from(attempt.attempt_number),
    );
    payload.insert(
        "target_agent".to_owned(),
        Value::String(attempt.target_agent.clone()),
    );
    payload.insert("status".to_owned(), Value::String(status.to_string()));
    payload.insert(
        "started_at".to_owned(),
        Value::String(attempt.started_at.clone()),
    );
    payload.insert("finished_at".to_owned(), Value::Null);
    payload.insert("error".to_owned(), Value::Null);
    payload.insert(
        "session_id".to_owned(),
        attempt
            .session_id
            .as_ref()
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    payload.insert(
        "run_id".to_owned(),
        attempt
            .run_id
            .as_ref()
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    if let Some(worker_name) = &attempt.worker_name {
        payload.insert("worker_name".to_owned(), Value::String(worker_name.clone()));
    }
    if let Some(project_revision) = &attempt.project_revision {
        payload.insert(
            "project_revision".to_owned(),
            Value::String(project_revision.clone()),
        );
    }
    payload
}
