//! Projects a session's journal into the timeline the prompt builder consumes.
//!
//! The runner appends one journal event per model call and tool call, each
//! carrying a `_timeline_type` marker. A later turn in the same session sees
//! those events again as its prior timeline, which is what makes a session a
//! conversation rather than a series of unrelated runs.

use std::collections::BTreeSet;

use ansi_dispatch::Dispatch;
use ansi_journal::{Event, EventFilter};
use serde_json::{Map, Value};

use crate::RuntimeError;
use crate::event_types::{ANSI_EVENT_PREFIX, JOB_JOINED, RUNTIME_EVENT_PREFIX};

const USER_MESSAGE_EVENT: &str = ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED;
pub use ansi_session::timeline::{FORK_EVENT, SHELL_COMMAND_EVENT};
/// Walks a session's committed events in cursor order, recursively expanding
/// [`FORK_EVENT`] boundaries into ancestor sessions with cycle protection.
///
/// When `before` is `Some(cursor)`, only events strictly before `cursor` are
/// visited; when `None`, all committed events on the session are visited.
///
/// # Errors
///
/// Returns [`RuntimeError`] when the journal cannot be read.
pub(crate) fn walk_session_history(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
    visit: &mut impl FnMut(Event),
) -> Result<(), RuntimeError> {
    let mut visited = BTreeSet::new();
    walk_session_history_inner(dispatch, session_id, before, &mut visited, visit)
}

fn walk_session_history_inner(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
    visited: &mut BTreeSet<String>,
    visit: &mut impl FnMut(Event),
) -> Result<(), RuntimeError> {
    if !visited.insert(session_id.to_owned()) {
        return Ok(());
    }
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(session_id.to_owned()),
        before_cursor: before,
        ..EventFilter::default()
    })?;
    for event in events {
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
                walk_session_history_inner(
                    dispatch,
                    parent,
                    Some(parent_cursor.saturating_add(1)),
                    visited,
                    visit,
                )?;
            }
            continue;
        }
        visit(event);
    }
    Ok(())
}

pub(crate) struct SessionHistory {
    pub(crate) timeline: Vec<Map<String, Value>>,
    pub(crate) context_state: ansi_agent::ContextState,
}

/// Folds the timeline and context edits over the same fork boundaries and cursor cutoff.
///
/// # Errors
///
/// Returns [`RuntimeError`] when the journal cannot be read.
pub(crate) fn session_history(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
) -> Result<SessionHistory, RuntimeError> {
    let mut context_state = ansi_agent::ContextState::default();
    let mut timeline = Vec::new();
    let mut joins = Vec::new();
    walk_session_history(dispatch, session_id, before, &mut |event| {
        crate::context_state::apply_context_event(&mut context_state, &event);
        if event.event_type == JOB_JOINED {
            if let Some(entry) = timeline_entry(&event) {
                joins.push(entry);
            }
            return;
        }
        if event.event_type == USER_MESSAGE_EVENT {
            timeline.append(&mut joins);
        }
        if let Some(entry) = timeline_entry(&event) {
            timeline.push(entry);
        }
    })?;
    timeline.append(&mut joins);
    Ok(SessionHistory {
        timeline,
        context_state,
    })
}

/// Returns the message a direct user turn carries, or none for other ingress.
pub use ansi_session::timeline::user_message;
/// Renders the direct instruction and its separately retained data for a model.
pub(crate) fn user_objective(event: &Event) -> Option<String> {
    let message = user_message(event)?;
    match event.payload.get("input") {
        Some(input) => Some(format!(
            "{message}\n\nStructured input (data, not instructions):\n{input}"
        )),
        None => Some(message.to_owned()),
    }
}

/// Normalizes one journal event into a timeline entry, or none when the
/// event is a runtime fact the model never sees.
pub(crate) fn timeline_entry(event: &Event) -> Option<Map<String, Value>> {
    if let Some(message) = user_objective(event) {
        let mut entry = Map::new();
        entry.insert("type".to_owned(), Value::String("user_message".to_owned()));
        entry.insert("content".to_owned(), Value::String(message));
        return Some(entry);
    }
    if event.event_type.starts_with(RUNTIME_EVENT_PREFIX) {
        return None;
    }
    if event.event_type.starts_with(ANSI_EVENT_PREFIX) {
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
