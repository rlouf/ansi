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

const USER_MESSAGE_EVENT: &str = ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED;
/// Marks the first event of a forked session; its payload names the parent.
pub(crate) const FORK_EVENT: &str = "ansi.session.forked";
/// The fact that names a session, or clears its name with a null payload.
pub(crate) const NAME_EVENT: &str = "ansi.session.named";
pub(crate) const SHELL_BINDING_EVENT: &str = "ansi.shell.bound";
pub(crate) const SHELL_COMMAND_EVENT: &str = "ansi.shell.command";
const AGENT_EVENT_PREFIX: &str = "ansi.";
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
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(session_id.to_owned()),
        ..EventFilter::default()
    })?;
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
mod tests;
