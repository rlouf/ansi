//! Builds the journal events a wait or deferred publication appends as it
//! matches, times out, publishes, or is cancelled.
//!
//! Writers and replay agree on these payloads because they are shaped only here.

use ansi_journal::Event;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Map, Value};

use crate::dispatch::{DeferredPublication, RuntimeEventIdentity, Wait, WaitMode};
use crate::identity::{queue_item_id, queue_item_idempotency_key};
use crate::sqlite::{DispatchError, corrupt_projection};
use crate::state::QueueItemStatus;

/// One event that satisfies a wait, and which of its arms.
#[derive(Clone, Debug)]
pub(in crate::sqlite) struct Mail {
    pub(in crate::sqlite) event: Event,
    pub(in crate::sqlite) arms: Vec<usize>,
}

/// Whether the wait was authored as a set: several arms, or every arm
/// required. A set's facts name arms; a wait on one event type keeps the
/// payloads it always had.
fn is_set(wait: &Wait) -> bool {
    wait.arms.len() > 1 || wait.mode == WaitMode::All
}

/// Lists `mail` for a payload: each event with its id, type and payload,
/// and for a set the arms it satisfies.
fn listed_messages(wait: &Wait, mail: &[Mail]) -> Value {
    Value::Array(
        mail.iter()
            .map(|message| {
                let mut listed = Map::from_iter([
                    (
                        "event_id".to_owned(),
                        Value::String(message.event.id.clone()),
                    ),
                    (
                        "event_type".to_owned(),
                        Value::String(message.event.event_type.clone()),
                    ),
                    (
                        "payload".to_owned(),
                        Value::Object(message.event.payload.clone()),
                    ),
                ]);
                if is_set(wait) {
                    listed.insert("arms".to_owned(), Value::from(message.arms.clone()));
                }
                Value::Object(listed)
            })
            .collect(),
    )
}

/// Builds the fact that `wait` was satisfied by `mail`, oldest first.
///
/// The first message is the one the wait matched on: its id, type and
/// payload sit at the top of the payload, where a wait resolved by a single
/// event has always had them. When more than one event had arrived, and
/// always for a set, every one is listed under `messages`; `messages_omitted`
/// counts those left out.
pub(super) fn wait_matched_event(
    identity: &RuntimeEventIdentity,
    wait: &Wait,
    mail: &[Mail],
    omitted: usize,
) -> Event {
    let input = &mail
        .first()
        .expect("a wait is matched by at least one event")
        .event;
    let mut payload = Map::new();
    payload.insert("handle".to_owned(), Value::String(wait.handle.clone()));
    payload.insert("agent_id".to_owned(), Value::String(wait.agent_id.clone()));
    payload.insert(
        "session_id".to_owned(),
        Value::String(wait.session_id.to_string()),
    );
    payload.insert(
        "matched_event_id".to_owned(),
        Value::String(input.id.clone()),
    );
    payload.insert(
        "event_type".to_owned(),
        Value::String(input.event_type.clone()),
    );
    payload.insert("payload".to_owned(), Value::Object(input.payload.clone()));
    if mail.len() > 1 || is_set(wait) {
        payload.insert("messages".to_owned(), listed_messages(wait, mail));
    }
    if omitted > 0 {
        payload.insert("messages_omitted".to_owned(), Value::from(omitted));
    }
    if let Some(project_revision) = &wait.project_revision {
        payload.insert(
            "project_revision".to_owned(),
            Value::String(project_revision.clone()),
        );
    }
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.wait.matched".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!("wait.matched:{}", wait.handle)),
        caused_by: Some(input.id.clone()),
        session_id: Some(wait.session_id.to_string()),
        run_id: None,
        turn_id: input.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

/// Builds the fact that the deadline of `wait` passed.
///
/// A set that timed out says what it got: `messages` lists the events that
/// had arrived for its arms, and `unsatisfied` the arms that had none.
pub(super) fn wait_timed_out_event(
    identity: &RuntimeEventIdentity,
    wait: &Wait,
    mail: &[Mail],
) -> Result<Event, DispatchError> {
    let deadline_ms = wait
        .deadline_ms
        .ok_or_else(|| corrupt_projection("waits", "deadline_ms"))?;
    let mut payload = Map::new();
    payload.insert("handle".to_owned(), Value::String(wait.handle.clone()));
    payload.insert("agent_id".to_owned(), Value::String(wait.agent_id.clone()));
    payload.insert(
        "session_id".to_owned(),
        Value::String(wait.session_id.to_string()),
    );
    payload.insert(
        "deadline".to_owned(),
        Value::String(format_wait_deadline(deadline_ms)?),
    );
    if is_set(wait) {
        if !mail.is_empty() {
            payload.insert("messages".to_owned(), listed_messages(wait, mail));
        }
        let unsatisfied = wait
            .arms
            .iter()
            .enumerate()
            .filter(|(index, _arm)| !mail.iter().any(|message| message.arms.contains(index)))
            .map(|(index, arm)| {
                let mut listed = match serde_json::to_value(arm) {
                    Ok(Value::Object(arm)) => arm,
                    _ => Map::new(),
                };
                listed.insert("arm".to_owned(), Value::from(index));
                Value::Object(listed)
            })
            .collect();
        payload.insert("unsatisfied".to_owned(), Value::Array(unsatisfied));
    }
    payload.insert(
        "project_revision".to_owned(),
        wait.project_revision
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    Ok(Event {
        id: identity.id().to_owned(),
        event_type: "runtime.wait.timed_out".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!("wait.timed_out:{}", wait.handle)),
        caused_by: Some(wait.created_event_id.clone()),
        session_id: Some(wait.session_id.to_string()),
        run_id: None,
        turn_id: None,
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    })
}

pub(super) fn wait_cancelled_event(
    identity: &RuntimeEventIdentity,
    wait: &Wait,
    reason: Option<&str>,
    source_agent_id: Option<&str>,
    source_session_id: Option<&str>,
) -> Event {
    let mut payload = Map::new();
    payload.insert("handle".to_owned(), Value::String(wait.handle.clone()));
    payload.insert("agent_id".to_owned(), Value::String(wait.agent_id.clone()));
    payload.insert(
        "session_id".to_owned(),
        Value::String(wait.session_id.to_string()),
    );
    if let Some(reason) = reason {
        payload.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    if let Some(source_agent_id) = source_agent_id {
        payload.insert(
            "cancelled_by_agent_id".to_owned(),
            Value::String(source_agent_id.to_owned()),
        );
    }
    if let Some(source_session_id) = source_session_id {
        payload.insert(
            "cancelled_by_session_id".to_owned(),
            Value::String(source_session_id.to_owned()),
        );
    }
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.wait.cancelled".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!("wait.cancelled:{}", wait.handle)),
        caused_by: Some(wait.created_event_id.clone()),
        session_id: Some(wait.session_id.to_string()),
        run_id: None,
        turn_id: None,
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

fn format_wait_deadline(deadline_ms: i64) -> Result<String, DispatchError> {
    let timestamp = Timestamp::from_millisecond(deadline_ms)
        .map_err(|_error| corrupt_projection("waits", "deadline_ms"))?;
    let datetime = timestamp.to_zoned_datetime(TimeZone::UTC).datetime();
    let year = datetime.year();
    let month = datetime.month();
    let day = datetime.day();
    let hour = datetime.hour();
    let minute = datetime.minute();
    let second = datetime.second();
    let microsecond = datetime.subsec_nanosecond() / 1_000;
    if microsecond == 0 {
        return Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00"
        ));
    }
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{microsecond:06}+00:00"
    ))
}

pub(super) fn wait_continuation_event(
    identity: &RuntimeEventIdentity,
    wait: &Wait,
    matched: &Event,
) -> Event {
    let queue_item_id = queue_item_id(&matched.id, &wait.agent_id);
    let mut payload = Map::new();
    payload.insert(
        "queue_item_id".to_owned(),
        Value::String(queue_item_id.to_string()),
    );
    payload.insert("event_id".to_owned(), Value::String(matched.id.clone()));
    payload.insert(
        "target_agent".to_owned(),
        Value::String(wait.agent_id.clone()),
    );
    payload.insert(
        "status".to_owned(),
        Value::String(QueueItemStatus::Available.to_string()),
    );
    if let Some(project_revision) = &wait.project_revision {
        payload.insert(
            "project_revision".to_owned(),
            Value::String(project_revision.clone()),
        );
    }
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.queue_item.available".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(queue_item_idempotency_key(
            &matched.id,
            &wait.agent_id,
            QueueItemStatus::Available,
        )),
        caused_by: Some(matched.id.clone()),
        session_id: Some(wait.session_id.to_string()),
        run_id: None,
        turn_id: matched.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(super) fn deferred_publication_event(
    identity: &RuntimeEventIdentity,
    publication: &DeferredPublication,
) -> Event {
    Event {
        id: identity.id().to_owned(),
        event_type: publication.event_type.clone(),
        source: format!("agent:{}", publication.source_agent_id),
        payload: publication.payload.clone(),
        idempotency_key: Some(format!(
            "agent.publish:{}:{}",
            publication.source_queue_item_id, publication.position
        )),
        caused_by: Some(publication.created_event_id.clone()),
        session_id: publication
            .source_session_id
            .as_ref()
            .map(ToString::to_string),
        run_id: publication.source_run_id.as_ref().map(ToString::to_string),
        turn_id: None,
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(super) fn deferred_publication_published_event(
    identity: &RuntimeEventIdentity,
    publication: &DeferredPublication,
    published: &Event,
) -> Event {
    let mut payload = Map::new();
    payload.insert(
        "handle".to_owned(),
        Value::String(publication.handle.clone()),
    );
    payload.insert(
        "source_agent_id".to_owned(),
        Value::String(publication.source_agent_id.clone()),
    );
    payload.insert(
        "source_queue_item_id".to_owned(),
        Value::String(publication.source_queue_item_id.to_string()),
    );
    payload.insert("position".to_owned(), Value::from(publication.position));
    payload.insert(
        "published_event_id".to_owned(),
        Value::String(published.id.clone()),
    );
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.deferred_publication.published".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!(
            "deferred_publication.published:{}",
            publication.handle
        )),
        caused_by: Some(published.id.clone()),
        session_id: publication
            .source_session_id
            .as_ref()
            .map(ToString::to_string),
        run_id: publication.source_run_id.as_ref().map(ToString::to_string),
        turn_id: published.turn_id.clone(),
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}

pub(super) fn deferred_publication_cancelled_event(
    identity: &RuntimeEventIdentity,
    publication: &DeferredPublication,
    reason: Option<&str>,
    source_agent_id: Option<&str>,
    source_session_id: Option<&str>,
) -> Event {
    let mut payload = Map::new();
    payload.insert(
        "handle".to_owned(),
        Value::String(publication.handle.clone()),
    );
    payload.insert(
        "source_agent_id".to_owned(),
        Value::String(publication.source_agent_id.clone()),
    );
    payload.insert(
        "source_queue_item_id".to_owned(),
        Value::String(publication.source_queue_item_id.to_string()),
    );
    payload.insert("position".to_owned(), Value::from(publication.position));
    if let Some(reason) = reason {
        payload.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    if let Some(source_agent_id) = source_agent_id {
        payload.insert(
            "cancelled_by_agent_id".to_owned(),
            Value::String(source_agent_id.to_owned()),
        );
    }
    if let Some(source_session_id) = source_session_id {
        payload.insert(
            "cancelled_by_session_id".to_owned(),
            Value::String(source_session_id.to_owned()),
        );
    }
    Event {
        id: identity.id().to_owned(),
        event_type: "runtime.deferred_publication.cancelled".to_owned(),
        source: "ansi".to_owned(),
        payload,
        idempotency_key: Some(format!(
            "deferred_publication.cancelled:{}",
            publication.handle
        )),
        caused_by: Some(publication.created_event_id.clone()),
        session_id: publication
            .source_session_id
            .as_ref()
            .map(ToString::to_string),
        run_id: publication.source_run_id.as_ref().map(ToString::to_string),
        turn_id: None,
        timestamp_ms: identity.timestamp_ms(),
        cursor: None,
    }
}
