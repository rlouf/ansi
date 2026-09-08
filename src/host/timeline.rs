//! Projects a session's journal into the timeline the prompt builder consumes.
//!
//! The runner appends one journal event per model call and tool call, each
//! carrying a `_timeline_type` marker. A later turn in the same session sees
//! those events again as its prior timeline, which is what makes a session a
//! conversation rather than a series of unrelated runs.

use ansi_dispatch::Dispatch;
use ansi_journal::{Event, EventFilter};
use serde_json::{Map, Value};

use crate::host::RuntimeError;

const USER_MESSAGE_EVENT: &str = "session.message.requested";
/// Marks the first event of a forked session; its payload names the parent.
pub(crate) const FORK_EVENT: &str = "ansi.session.forked";
/// Records a shell command the person ran and showed to the model.
pub(crate) const SHELL_EVENT: &str = "ansi.shell.captured";
/// The fact that names a session, or clears its name with a null payload.
pub(crate) const NAME_EVENT: &str = "ansi.session.named";
pub(crate) const SHELL_BINDING_EVENT: &str = "ansi.shell.bound";
pub(crate) const SHELL_COMMAND_EVENT: &str = "ansi.shell.command";
const AGENT_EVENT_PREFIX: &str = "zeta.";
const ANSI_EVENT_PREFIX: &str = "ansi.";
const RUNTIME_EVENT_PREFIX: &str = "runtime.";

/// Returns the normalized timeline of every event on a session before `before`.
///
/// # Errors
///
/// Returns [`RuntimeError`] when the journal cannot be read.
pub(crate) fn session_timeline(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
) -> Result<Vec<Map<String, Value>>, RuntimeError> {
    let events = dispatch
        .list_events(&EventFilter {
            session_id: Some(session_id.to_owned()),
            ..EventFilter::default()
        })
        .map_err(|error| RuntimeError::new(error.to_string()))?;
    let mut timeline = Vec::new();
    let mut joins = Vec::new();
    for event in events {
        let precedes = match (event.cursor, before) {
            (Some(cursor), Some(before)) => cursor < before,
            (None, Some(_)) | (Some(_), None) | (None, None) => false,
        };
        if !precedes {
            continue;
        }
        if event.event_type == "ansi.job.joined" {
            if let Some(entry) = timeline_entry(&event) {
                joins.push(entry);
            }
            continue;
        }
        if event.event_type == USER_MESSAGE_EVENT {
            timeline.append(&mut joins);
        }
        if event.event_type == FORK_EVENT {
            let parent = event
                .payload
                .get("parent_session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let parent_cursor = event
                .payload
                .get("parent_cursor")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if !parent.is_empty() && parent != session_id {
                let inherited =
                    session_timeline(dispatch, parent, Some(parent_cursor.saturating_add(1)))?;
                timeline.extend(inherited);
            }
            continue;
        }
        if let Some(entry) = timeline_entry(&event) {
            timeline.push(entry);
        }
    }
    timeline.append(&mut joins);
    Ok(timeline)
}

/// Returns the message a direct user turn carries, or none for other ingress.
pub(crate) fn user_message(event: &Event) -> Option<&str> {
    if event.event_type != USER_MESSAGE_EVENT {
        return None;
    }
    event.payload.get("message").and_then(Value::as_str)
}

/// Normalizes one journal event into a timeline entry, or none when the
/// event is a runtime fact the model never sees.
pub(crate) fn timeline_entry(event: &Event) -> Option<Map<String, Value>> {
    if let Some(message) = user_message(event) {
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::String("user_message".to_owned()));
        entry.insert("content".to_owned(), Value::String(message.to_owned()));
        return Some(entry);
    }
    if event.event_type.starts_with(RUNTIME_EVENT_PREFIX) {
        return None;
    }
    if event.event_type.starts_with(AGENT_EVENT_PREFIX)
        || event.event_type.starts_with(ANSI_EVENT_PREFIX)
    {
        let timeline_type = event.payload.get("_timeline_type")?.as_str()?;
        let mut entry = event.payload.clone();
        entry.insert("type".to_owned(), Value::String(timeline_type.to_owned()));
        return Some(entry);
    }
    let mut entry = Map::new();
    entry.insert("type".to_owned(), Value::String("user_message".to_owned()));
    entry.insert(
        "content".to_owned(),
        Value::String(format!(
            "Event {} from {}:\n{}",
            event.event_type,
            event.source,
            Value::Object(event.payload.clone())
        )),
    );
    Some(entry)
}

#[cfg(test)]
mod tests {
    use ansi_journal::DraftEvent;
    use serde_json::json;

    use super::*;

    fn event(id: &str, event_type: &str, payload: Value, cursor: u64) -> Event {
        let mut event = Event::from_draft(
            id,
            1_000,
            DraftEvent {
                event_type: event_type.to_owned(),
                source: "test".to_owned(),
                payload: payload.as_object().cloned().unwrap_or_default(),
                idempotency_key: None,
                caused_by: None,
                session_id: Some("session-1".to_owned()),
                run_id: None,
                turn_id: None,
            },
        );
        event.cursor = Some(cursor);
        event
    }

    #[test]
    fn user_messages_and_agent_events_become_timeline_entries() {
        let user = event(
            "evt-1",
            "session.message.requested",
            json!({"message": "hello", "agent_id": "interactive"}),
            1,
        );
        let model = event(
            "evt-2",
            "zeta.model_call.completed",
            json!({"content": "hi", "_timeline_type": "model", "prompt_object_id": "b3:1"}),
            2,
        );
        let fact = event("evt-3", "runtime.attempt.completed", json!({}), 3);
        let external = event("evt-4", "inbox.received", json!({"subject": "x"}), 4);

        assert_eq!(
            timeline_entry(&user).unwrap(),
            json!({"type": "user_message", "content": "hello"})
                .as_object()
                .cloned()
                .unwrap()
        );
        let model_entry = timeline_entry(&model).unwrap();
        assert_eq!(model_entry["type"], "model");
        assert_eq!(model_entry["content"], "hi");
        assert!(timeline_entry(&fact).is_none());
        let external_entry = timeline_entry(&external).unwrap();
        assert_eq!(external_entry["type"], "user_message");
        assert!(
            external_entry["content"]
                .as_str()
                .unwrap()
                .contains("inbox.received")
        );
    }

    #[test]
    fn session_timeline_stops_before_the_triggering_event() {
        let mut dispatch = Dispatch::open_in_memory().expect("in-memory dispatch");
        for (index, message) in ["first", "second", "third"].iter().enumerate() {
            let event = Event::from_draft(
                &format!("evt-{index}"),
                1_000 + index as i64,
                DraftEvent {
                    event_type: "session.message.requested".to_owned(),
                    source: "user".to_owned(),
                    payload: json!({"message": message}).as_object().cloned().unwrap(),
                    idempotency_key: None,
                    caused_by: None,
                    session_id: Some("session-1".to_owned()),
                    run_id: None,
                    turn_id: None,
                },
            );
            dispatch
                .append_trusted_event(event)
                .expect("event is appended");
        }
        let third = dispatch
            .list_events(&EventFilter::default())
            .expect("events")
            .into_iter()
            .find(|event| event.id == "evt-2")
            .expect("third event");

        let timeline = session_timeline(&dispatch, "session-1", third.cursor).expect("timeline");

        assert_eq!(timeline.len(), 2);
        assert_eq!(timeline[0]["content"], "first");
        assert_eq!(timeline[1]["content"], "second");
    }
}
