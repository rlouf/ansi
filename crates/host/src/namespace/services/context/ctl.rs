//! Handles `/context/ctl` JSONL commands (`compact`, `restore`, `pin`, `unpin`),
//! committing durable `ansi.context.*` session events through the runtime actor
//! mailbox before updating the session's live context overlay.

use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Mutex};

use ansi_agent::{
    ContextErrorKind, ContextState, ContextValidationError, PromptComponent, prepare_compaction,
    validate_pin, validate_restore, validate_unpin,
};
use ansi_journal::DraftEvent;
use ansi_ninep::Control;
use ansi_substrate::Object;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::event_types::{CONTEXT_COMPACTED, CONTEXT_PINNED, CONTEXT_RESTORED, CONTEXT_UNPINNED};
use crate::runtime::AgentEventSink;

use super::{ContextBackend, ContextInner, ContextRunMeta, ensure_hydrated, invalidate_documents};

const MAX_CTL_LINE_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum CtlCommand {
    Compact {
        components: Vec<String>,
        summary: String,
    },
    Restore {
        object_id: String,
    },
    Pin {
        object_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
    Unpin {
        object_id: String,
    },
}

struct CtlSnapshot {
    session_id: String,
    meta: ContextRunMeta,
    backend: Option<ContextBackend>,
    components: Vec<PromptComponent>,
    state: ContextState,
}

impl CtlSnapshot {
    fn capture(
        inner: &Arc<Mutex<ContextInner>>,
        require_prepared: Option<&str>,
    ) -> io::Result<Self> {
        let guard = inner.lock().map_err(super::super::poison)?;
        let components = match (guard.prepared.as_ref(), require_prepared) {
            (Some(prepared), _) => prepared.components.clone(),
            (None, Some(message)) => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
            }
            (None, None) => Vec::new(),
        };
        Ok(Self {
            session_id: guard.session_id.clone(),
            meta: guard.meta.clone(),
            backend: guard.backend.clone(),
            components,
            state: guard.context_state.clone(),
        })
    }
}

pub(super) struct ContextControl {
    pub(super) inner: Arc<Mutex<ContextInner>>,
    pub(super) ctl_lock: Arc<Mutex<()>>,
}

impl ContextControl {
    pub(super) fn execute(&self, command: CtlCommand) -> io::Result<Value> {
        let _guard = self.ctl_lock.lock().map_err(super::super::poison)?;
        ensure_hydrated(&self.inner)?;
        match command {
            CtlCommand::Compact {
                components,
                summary,
            } => handle_compact(&self.inner, &components, &summary),
            CtlCommand::Restore { object_id } => handle_restore(&self.inner, &object_id),
            CtlCommand::Pin { object_id, reason } => {
                handle_pin(&self.inner, &object_id, reason.as_deref())
            }
            CtlCommand::Unpin { object_id } => handle_unpin(&self.inner, &object_id),
        }
    }
}

impl Control for ContextControl {
    fn write(&self, line: &[u8]) -> io::Result<Vec<u8>> {
        if line.len() > MAX_CTL_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("context/ctl line exceeds maximum size of {MAX_CTL_LINE_BYTES} bytes"),
            ));
        }
        let command: CtlCommand = serde_json::from_slice(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()))?;
        let reply = self.execute(command)?;
        Ok(crate::documents::line(&reply))
    }
}

fn handle_compact(
    inner: &Arc<Mutex<ContextInner>>,
    target_ids: &[String],
    summary: &str,
) -> io::Result<Value> {
    let snap = CtlSnapshot::capture(
        inner,
        Some("context is not prepared yet; wait for a model prompt before compacting"),
    )?;
    let resolved_ids = resolve_component_selectors(&snap.components, target_ids)?;
    let prepared = prepare_compaction(&snap.components, &snap.state, &resolved_ids, summary)
        .map_err(validation_io_error)?;

    let mut payload = serde_json::Map::new();
    payload.insert(
        "object_id".to_owned(),
        Value::String(prepared.compaction.object_id.clone()),
    );
    payload.insert(
        "replaced_object_ids".to_owned(),
        json!(prepared.compaction.replaced_object_ids),
    );
    payload.insert(
        "summary".to_owned(),
        Value::String(prepared.compaction.summary.clone()),
    );
    if let Some(call_id) = &prepared.compaction.tool_call_id {
        payload.insert("tool_call_id".to_owned(), Value::String(call_id.clone()));
    }
    if let Some(backend) = &snap.backend {
        backend
            .sink
            .record_trace(&prepared.trace)
            .map_err(super::super::poison)?;
        record_context_event(
            &backend.sink,
            &snap.session_id,
            &snap.meta,
            CONTEXT_COMPACTED,
            payload,
        )?;
    }

    let mut guard = inner.lock().map_err(super::super::poison)?;
    let cache_in_memory = guard.backend.is_none();
    for addressed in &prepared.trace.objects {
        guard.allowed_objects.insert(addressed.id.clone());
        if cache_in_memory {
            guard
                .memory_objects
                .insert(addressed.id.clone(), addressed.object.clone());
        }
    }
    guard
        .context_state
        .compactions
        .retain(|existing| existing.object_id != prepared.compaction.object_id);
    guard
        .context_state
        .compactions
        .push(prepared.compaction.clone());
    if let Some(snapshot) = guard.prepared.as_mut() {
        let replaced_set: BTreeSet<&str> = prepared
            .compaction
            .replaced_object_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut elided = Vec::new();
        let mut next = Vec::with_capacity(snapshot.components.len());
        let mut inserted = false;
        for component in std::mem::take(&mut snapshot.components) {
            if component
                .object_id
                .as_deref()
                .is_some_and(|id| replaced_set.contains(id))
            {
                if !inserted {
                    next.push(prepared.component.clone());
                    inserted = true;
                }
                elided.push(component);
            } else {
                next.push(component);
            }
        }
        snapshot.components = next;
        snapshot
            .elided_by_compaction
            .insert(prepared.compaction.object_id.clone(), elided);
    }
    invalidate_documents(&mut guard);

    Ok(json!({
        "ok": true,
        "op": "compact",
        "object_id": prepared.compaction.object_id,
        "replaced": prepared.compaction.replaced_object_ids,
    }))
}

fn handle_restore(inner: &Arc<Mutex<ContextInner>>, object_id: &str) -> io::Result<Value> {
    let snap = CtlSnapshot::capture(inner, None)?;
    let resolved_id = resolve_restore_selector(&snap.state, object_id)?;
    let compaction = validate_restore(&snap.state, &resolved_id).map_err(validation_io_error)?;
    let payload = serde_json::json!({
        "object_id": compaction.object_id,
        "restored_object_ids": compaction.replaced_object_ids,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    if let Some(backend) = &snap.backend {
        record_context_event(
            &backend.sink,
            &snap.session_id,
            &snap.meta,
            CONTEXT_RESTORED,
            payload,
        )?;
    }

    // If the compaction came from an earlier turn, reconstruct its original
    // components from the trace store so current.json stays consistent right away.
    let reconstructed = match &snap.backend {
        Some(backend) => {
            let ids = compaction.replaced_object_ids.clone();
            backend.readers.read(move |dispatch| {
                let mut components = Vec::with_capacity(ids.len());
                for id in ids {
                    let Some(object) = dispatch.trace_object(&id).map_err(io::Error::other)? else {
                        return Ok(None);
                    };
                    components.push(component_from_object(id, object));
                }
                Ok(Some(components))
            })?
        }
        None => None,
    };

    let mut guard = inner.lock().map_err(super::super::poison)?;
    guard
        .context_state
        .compactions
        .retain(|existing| existing.object_id != compaction.object_id);
    if let Some(snapshot) = guard.prepared.as_mut()
        && let Some(elided) = snapshot
            .elided_by_compaction
            .remove(&compaction.object_id)
            .or(reconstructed)
    {
        let mut next = Vec::with_capacity(snapshot.components.len() + elided.len());
        for component in std::mem::take(&mut snapshot.components) {
            if component.object_id.as_deref() == Some(compaction.object_id.as_str()) {
                next.extend(elided.clone());
            } else {
                next.push(component);
            }
        }
        snapshot.components = next;
    }
    invalidate_documents(&mut guard);

    Ok(json!({
        "ok": true,
        "op": "restore",
        "object_id": compaction.object_id,
        "restored": compaction.replaced_object_ids,
    }))
}

fn handle_pin(
    inner: &Arc<Mutex<ContextInner>>,
    object_id: &str,
    reason: Option<&str>,
) -> io::Result<Value> {
    let snap = CtlSnapshot::capture(
        inner,
        Some("context is not prepared yet; wait for a model prompt before pinning"),
    )?;
    let resolved_id = resolve_single_selector(&snap.components, object_id)?;
    let pin = validate_pin(&snap.components, &resolved_id, reason).map_err(validation_io_error)?;
    let mut payload = serde_json::Map::new();
    payload.insert("object_id".to_owned(), Value::String(pin.object_id.clone()));
    if let Some(reason) = &pin.reason {
        payload.insert("reason".to_owned(), Value::String(reason.clone()));
    }
    if let Some(backend) = &snap.backend {
        record_context_event(
            &backend.sink,
            &snap.session_id,
            &snap.meta,
            CONTEXT_PINNED,
            payload,
        )?;
    }

    let mut guard = inner.lock().map_err(super::super::poison)?;
    guard
        .context_state
        .pins
        .retain(|existing| existing.object_id != pin.object_id);
    guard.context_state.pins.push(pin.clone());
    invalidate_documents(&mut guard);

    Ok(json!({
        "ok": true,
        "op": "pin",
        "object_id": pin.object_id,
    }))
}

fn handle_unpin(inner: &Arc<Mutex<ContextInner>>, object_id: &str) -> io::Result<Value> {
    let snap = CtlSnapshot::capture(inner, None)?;
    let resolved_id = match resolve_single_selector(&snap.components, object_id) {
        Ok(id) => id,
        Err(_) => {
            let matches: Vec<&str> = snap
                .state
                .pins
                .iter()
                .map(|pin| pin.object_id.as_str())
                .filter(|id| *id == object_id || id.starts_with(object_id))
                .collect();
            match matches.as_slice() {
                [only] => (*only).to_owned(),
                _ => object_id.to_owned(),
            }
        }
    };
    let removed =
        validate_unpin(&snap.components, &snap.state, &resolved_id).map_err(validation_io_error)?;
    let payload = serde_json::json!({
        "object_id": removed.object_id,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    if let Some(backend) = &snap.backend {
        record_context_event(
            &backend.sink,
            &snap.session_id,
            &snap.meta,
            CONTEXT_UNPINNED,
            payload,
        )?;
    }

    let mut guard = inner.lock().map_err(super::super::poison)?;
    guard
        .context_state
        .pins
        .retain(|existing| existing.object_id != removed.object_id);
    invalidate_documents(&mut guard);

    Ok(json!({
        "ok": true,
        "op": "unpin",
        "object_id": removed.object_id,
    }))
}

/// Resolves component selectors for `compact`: full `b3:...` IDs, unique `b3:`
/// prefixes, 0-based indices (`"3"`), or inclusive ranges (`"2..5"` / `"2..=5"`).
fn resolve_component_selectors(
    components: &[PromptComponent],
    selectors: &[String],
) -> io::Result<Vec<String>> {
    let mut resolved = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in selectors {
        let selector = raw.trim();
        if let Some((start_str, end_str)) = parse_index_range(selector) {
            let start = start_str.parse::<usize>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid component range start in {selector:?}"),
                )
            })?;
            let end = end_str.parse::<usize>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid component range end in {selector:?}"),
                )
            })?;
            if start > end || end >= components.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "component range {selector:?} is out of bounds (0..{})",
                        components.len()
                    ),
                ));
            }
            for index in start..=end {
                let id = component_id_at(components, index)?;
                if seen.insert(id.clone()) {
                    resolved.push(id);
                }
            }
            continue;
        }
        let id = resolve_single_selector(components, selector)?;
        if seen.insert(id.clone()) {
            resolved.push(id);
        }
    }
    Ok(resolved)
}

fn parse_index_range(selector: &str) -> Option<(&str, &str)> {
    if let Some((start, end)) = selector.split_once("..=") {
        return Some((start, end));
    }
    selector.split_once("..")
}

fn component_id_at(components: &[PromptComponent], index: usize) -> io::Result<String> {
    let component = components.get(index).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "component index {index} is out of bounds (0..{})",
                components.len()
            ),
        )
    })?;
    component.object_id.clone().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("component at index {index} has no object_id"),
        )
    })
}

fn resolve_single_selector(components: &[PromptComponent], selector: &str) -> io::Result<String> {
    let trimmed = selector.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        let index = trimmed.parse::<usize>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid component index {trimmed:?}"),
            )
        })?;
        return component_id_at(components, index);
    }
    if trimmed.starts_with("b3:") && trimmed.len() < 67 {
        let mut matches = components
            .iter()
            .filter_map(|component| component.object_id.as_deref())
            .filter(|id| id.starts_with(trimmed));
        let first = matches.next();
        if let Some(id) = first {
            if matches.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("component prefix {trimmed:?} is ambiguous"),
                ));
            }
            return Ok(id.to_owned());
        }
    }
    Ok(trimmed.to_owned())
}

fn resolve_restore_selector(state: &ContextState, selector: &str) -> io::Result<String> {
    let trimmed = selector.trim();
    if trimmed.starts_with("b3:") && trimmed.len() < 67 {
        let mut matches = state
            .compactions
            .iter()
            .map(|compaction| compaction.object_id.as_str())
            .filter(|id| id.starts_with(trimmed));
        if let Some(id) = matches.next() {
            if matches.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("compaction prefix {trimmed:?} is ambiguous"),
                ));
            }
            return Ok(id.to_owned());
        }
    }
    Ok(trimmed.to_owned())
}

fn record_context_event(
    sink: &AgentEventSink,
    session_id: &str,
    meta: &ContextRunMeta,
    event_type: &str,
    payload: serde_json::Map<String, Value>,
) -> io::Result<()> {
    let event_id = format!("{event_type}:{}", Uuid::new_v4());
    let draft = DraftEvent {
        event_type: event_type.to_owned(),
        source: "ansi:context".to_owned(),
        payload,
        idempotency_key: Some(event_id.clone()),
        caused_by: None,
        session_id: Some(session_id.to_owned()),
        run_id: meta.run_id.clone(),
        turn_id: meta.turn_id.clone(),
    };
    sink.record(&event_id, &draft)
        .map_err(super::super::poison)?;
    Ok(())
}

fn component_from_object(object_id: String, object: Object) -> PromptComponent {
    let message = object
        .data
        .get("message")
        .and_then(Value::as_object)
        .cloned();
    let representation = object
        .data
        .get("representation")
        .and_then(Value::as_str)
        .unwrap_or("full")
        .to_owned();
    let source_object_id = object
        .data
        .get("source_object_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    PromptComponent {
        kind: object.kind,
        data: object.data,
        message,
        representation,
        source_object_id,
        links: object.links,
        object_id: Some(object_id),
        historical: false,
    }
}

fn validation_io_error(error: ContextValidationError) -> io::Error {
    let kind = match error.kind {
        ContextErrorKind::InvalidInput => io::ErrorKind::InvalidInput,
        ContextErrorKind::PermissionDenied => io::ErrorKind::PermissionDenied,
    };
    io::Error::new(kind, error.message)
}
