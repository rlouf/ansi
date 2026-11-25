//! Projects a session's durable context overlay and session-scoped trace object
//! allowlist from the immutable journal.
//!
//! Agent-driven compaction and pin mutations are recorded as `ansi.context.*`
//! session facts rather than mutating history. Replaying those facts in cursor
//! order—following `FORK_EVENT` cursor boundaries into ancestor sessions—rebuilds
//! the exact active `ContextState` across turns, restarts, and forks, while
//! constraining `/context/objects/<id>` strictly to objects derived from this
//! session's own trace.

use std::collections::{BTreeSet, VecDeque};

use ansi_agent::{ContextCompaction, ContextPin, ContextState};
use ansi_dispatch::Dispatch;
use ansi_journal::EventFilter;
use serde_json::Value;

use crate::host::RuntimeError;
use crate::host::event_types::{
    CONTEXT_COMPACTED, CONTEXT_PINNED, CONTEXT_RESTORED, CONTEXT_UNPINNED, MODEL_CALL_COMPLETED,
};
use crate::host::timeline::FORK_EVENT;

/// Reconstructs a session's active compactions and agent-authored pins from the
/// journal, including inherited state before a fork boundary.
///
/// When `before` is `Some(cursor)`, only events strictly before `cursor` are
/// included; when `None`, all committed events on the session are folded.
///
/// # Errors
///
/// Returns [`RuntimeError`] when the journal cannot be read.
pub(in crate::host) fn session_context_state(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
) -> Result<ContextState, RuntimeError> {
    let mut visited = BTreeSet::new();
    session_context_state_inner(dispatch, session_id, before, &mut visited)
}

fn session_context_state_inner(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
    visited: &mut BTreeSet<String>,
) -> Result<ContextState, RuntimeError> {
    if !visited.insert(session_id.to_owned()) {
        return Ok(ContextState::default());
    }
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(session_id.to_owned()),
        ..EventFilter::default()
    })?;
    let mut state = ContextState::default();
    for event in events {
        if let Some(limit) = before
            && !event.cursor.is_some_and(|cursor| cursor < limit)
        {
            continue;
        }
        match event.event_type.as_str() {
            FORK_EVENT => {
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
                    state = session_context_state_inner(
                        dispatch,
                        parent,
                        Some(parent_cursor.saturating_add(1)),
                        visited,
                    )?;
                }
            }
            CONTEXT_COMPACTED => {
                let Some(object_id) = event.payload.get("object_id").and_then(Value::as_str) else {
                    continue;
                };
                let Some(summary) = event.payload.get("summary").and_then(Value::as_str) else {
                    continue;
                };
                let replaced_object_ids = string_array(event.payload.get("replaced_object_ids"));
                if replaced_object_ids.is_empty() {
                    continue;
                }
                let match_keys = string_array(event.payload.get("match_keys"));
                let tool_call_id = event
                    .payload
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                state
                    .compactions
                    .retain(|existing| existing.object_id != object_id);
                state.compactions.push(ContextCompaction {
                    object_id: object_id.to_owned(),
                    replaced_object_ids,
                    match_keys,
                    summary: summary.to_owned(),
                    tool_call_id,
                });
            }
            CONTEXT_RESTORED => {
                if let Some(object_id) = event.payload.get("object_id").and_then(Value::as_str) {
                    state
                        .compactions
                        .retain(|existing| existing.object_id != object_id);
                }
            }
            CONTEXT_PINNED => {
                let Some(object_id) = event.payload.get("object_id").and_then(Value::as_str) else {
                    continue;
                };
                let match_key = event
                    .payload
                    .get("match_key")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let reason = event
                    .payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                state.pins.retain(|existing| {
                    existing.object_id != object_id
                        && match_key
                            .as_deref()
                            .is_none_or(|key| existing.match_key.as_deref() != Some(key))
                });
                state.pins.push(ContextPin {
                    object_id: object_id.to_owned(),
                    match_key,
                    reason,
                });
            }
            CONTEXT_UNPINNED => {
                if let Some(object_id) = event.payload.get("object_id").and_then(Value::as_str) {
                    state
                        .pins
                        .retain(|existing| existing.object_id != object_id);
                }
            }
            _ => {}
        }
    }
    Ok(state)
}

/// Collects every `b3:...` trace object address reachable from this session's
/// own journal history (including fork ancestors up to `parent_cursor`).
///
/// # Errors
///
/// Returns [`RuntimeError`] when the journal or trace store cannot be read.
#[cfg(test)]
pub(in crate::host) fn session_allowed_objects(
    dispatch: &Dispatch,
    session_id: &str,
    before: Option<u64>,
) -> Result<BTreeSet<String>, RuntimeError> {
    let mut allowed = BTreeSet::new();
    let _cursor = session_allowed_objects_after(dispatch, session_id, None, before, &mut allowed)?;
    Ok(allowed)
}

/// Incrementally folds newly committed session events after `after_cursor` into
/// `allowed` and returns the highest cursor observed on `session_id`.
///
/// Repeated lookups of nonexistent IDs pay only a zero-row cursor check rather
/// than rescanning the full session journal and trace graph.
///
/// # Errors
///
/// Returns [`RuntimeError`] when the journal or trace store cannot be read.
pub(in crate::host) fn session_allowed_objects_after(
    dispatch: &Dispatch,
    session_id: &str,
    after_cursor: Option<u64>,
    before: Option<u64>,
    allowed: &mut BTreeSet<String>,
) -> Result<u64, RuntimeError> {
    let mut visited_sessions = BTreeSet::new();
    let mut seeds = BTreeSet::new();
    let max_cursor = collect_session_object_seeds(
        dispatch,
        session_id,
        after_cursor,
        before,
        &mut visited_sessions,
        &mut seeds,
    )?;

    let mut queue: VecDeque<String> = seeds
        .into_iter()
        .filter(|id| !allowed.contains(id))
        .collect();
    while let Some(id) = queue.pop_front() {
        if !allowed.insert(id.clone()) {
            continue;
        }
        let Some(object) = dispatch.trace_object(&id)? else {
            continue;
        };
        for link in &object.links {
            if is_b3_id(link) && !allowed.contains(link) {
                queue.push_back(link.clone());
            }
        }
        if let Some(source) = object.data.get("source_object_id").and_then(Value::as_str)
            && is_b3_id(source)
            && !allowed.contains(source)
        {
            queue.push_back(source.to_owned());
        }
        for replaced in string_array(object.data.get("replaced_object_ids")) {
            if is_b3_id(&replaced) && !allowed.contains(&replaced) {
                queue.push_back(replaced);
            }
        }
    }
    Ok(max_cursor)
}

fn collect_session_object_seeds(
    dispatch: &Dispatch,
    session_id: &str,
    after_cursor: Option<u64>,
    before: Option<u64>,
    visited_sessions: &mut BTreeSet<String>,
    seeds: &mut BTreeSet<String>,
) -> Result<u64, RuntimeError> {
    if !visited_sessions.insert(session_id.to_owned()) {
        return Ok(after_cursor.unwrap_or(0));
    }
    let events = dispatch.list_events(&EventFilter {
        session_id: Some(session_id.to_owned()),
        after_cursor,
        ..EventFilter::default()
    })?;
    let mut max_cursor = after_cursor.unwrap_or(0);
    for event in events {
        if let Some(limit) = before
            && !event.cursor.is_some_and(|cursor| cursor < limit)
        {
            continue;
        }
        if let Some(cursor) = event.cursor {
            max_cursor = max_cursor.max(cursor);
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
                let _parent_cursor = collect_session_object_seeds(
                    dispatch,
                    parent,
                    None,
                    Some(parent_cursor.saturating_add(1)),
                    visited_sessions,
                    seeds,
                )?;
            }
            continue;
        }
        if event.event_type == MODEL_CALL_COMPLETED
            && let Some(id) = event
                .payload
                .get("prompt_object_id")
                .and_then(Value::as_str)
            && is_b3_id(id)
        {
            seeds.insert(id.to_owned());
        }
        if event.event_type == CONTEXT_COMPACTED {
            if let Some(id) = event.payload.get("object_id").and_then(Value::as_str)
                && is_b3_id(id)
            {
                seeds.insert(id.to_owned());
            }
            for replaced in string_array(event.payload.get("replaced_object_ids")) {
                if is_b3_id(&replaced) {
                    seeds.insert(replaced);
                }
            }
        }
        if event.event_type == CONTEXT_PINNED
            && let Some(id) = event.payload.get("object_id").and_then(Value::as_str)
            && is_b3_id(id)
        {
            seeds.insert(id.to_owned());
        }
        for key in ["tool_call_object_id", "tool_result_object_id"] {
            if let Some(id) = event.payload.get(key).and_then(Value::as_str)
                && is_b3_id(id)
            {
                seeds.insert(id.to_owned());
            }
        }
    }
    Ok(max_cursor)
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn is_b3_id(id: &str) -> bool {
    ansi_agent::validate_b3_object_id(id).is_ok()
}
