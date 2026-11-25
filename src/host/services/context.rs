//! Exposes session-local working-memory inspection and agent-driven context
//! compaction, pinning, and object paging under `/context/`.
//!
//! Instead of adding model-side context tools or hiding compaction inside an
//! opaque harness pass, `/context/` surfaces the last prepared prompt
//! (`current.json`), active pins (`pins.json`), a JSONL control file (`ctl`),
//! and a non-listable, session-confined object store (`objects/<b3:...>`).
//! Every durable mutation flows through the runtime actor's mailbox and takes
//! effect on the very next model call in the same turn as well as across turns
//! and forks.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::{Arc, Mutex};

use ansi_agent::{
    AgentInvocation, ContextState, PromptBuild, PromptComponent, TIMELINE_TAIL_LIMIT,
    estimated_component_tokens, harness_pin_info, matching_agent_pin, validate_b3_object_id,
};
use ansi_ninep::{Entry, Listing, View};
use ansi_substrate::Object;
use serde_json::{Value, json};

use crate::host::context_state::{session_allowed_objects_after, session_context_state};
use crate::host::journal_read::SharedReaders;
use crate::host::runtime::AgentEventSink;

mod ctl;
use ctl::ContextControl;

const HELP: &str = "ANSI context namespace (/context)\n\n\
Inspect and manage this session's working memory without mutating the underlying journal.\n\n\
Files:\n\
  /context/help              This guide.\n\
  /context/current.json      Last prepared model prompt: components (with b3:... object_id and estimated_tokens), active compactions, history selection, and token summary.\n\
  /context/pins.json         Active harness pins (created_by: \"harness\", inviolable) and agent pins (created_by: \"agent\").\n\
  /context/ctl               Control file: write one JSON command per line and read one JSON reply on the same open handle (max 64 KiB/line).\n\
  /context/objects/<b3:...>  Non-listable directory serving immutable trace objects belonging to this session.\n\n\
Control commands (write to /context/ctl):\n\
  {\"op\":\"compact\",\"components\":[\"b3:...\"],\"summary\":\"...\"}\n\
      Replace completed non-pinned components with a derived compacted_context summary (max 16 KiB).\n\
      Reply: {\"ok\":true,\"op\":\"compact\",\"object_id\":\"b3:...\",\"replaced\":[\"b3:...\"]}\n\
      Notes: Harness pins cannot be compacted. Tool-call exchanges must keep assistant tool_calls paired with all matching tool_results, or compact a single tool_result on its own. Chained compactions are supported.\n\
  {\"op\":\"restore\",\"object_id\":\"b3:...\"}\n\
      Uncompact a derived compaction by its b3:... object_id (restore tip-first for chained compactions).\n\
      Reply: {\"ok\":true,\"op\":\"restore\",\"object_id\":\"b3:...\",\"restored\":[\"b3:...\"]}\n\
  {\"op\":\"pin\",\"object_id\":\"b3:...\",\"reason\":\"...\"}\n\
      Pin a component so automatic transforms (StructuralTrim, DropOldest) never trim or drop it (`reason` optional, max 512 chars).\n\
      Reply: {\"ok\":true,\"op\":\"pin\",\"object_id\":\"b3:...\"}\n\
  {\"op\":\"unpin\",\"object_id\":\"b3:...\"}\n\
      Remove an agent-authored pin (harness pins cannot be unpinned).\n\
      Reply: {\"ok\":true,\"op\":\"unpin\",\"object_id\":\"b3:...\"}\n\n\
Shell helper (`context --help` for full examples):\n\
  context status\n\
  context pins\n\
  context show <object_id>\n\
  context pin <object_id> [--reason TEXT]\n\
  context unpin <object_id>\n\
  context compact <object_id>... --summary TEXT|-\n\
  context restore <object_id>\n";

/// Connects `/context/ctl` mutations to the runtime actor's mailbox and
/// `/context/objects/` lookups to the read-only journal reader pool.
#[derive(Clone)]
pub(in crate::host) struct ContextBackend {
    pub(in crate::host) sink: AgentEventSink,
    pub(in crate::host) readers: Arc<SharedReaders>,
}

/// Active run metadata stamped onto durable `ansi.context.*` session events.
#[derive(Clone, Debug, Default)]
pub(in crate::host) struct ContextRunMeta {
    pub(in crate::host) run_id: Option<String>,
    pub(in crate::host) turn_id: Option<String>,
}

/// Holds the session-local `/context/` state shared by `help`, `current.json`,
/// `pins.json`, `ctl`, and `objects/`.
pub(in crate::host) struct ContextView {
    inner: Arc<Mutex<ContextInner>>,
    ctl_lock: Arc<Mutex<()>>,
}

pub(super) struct ContextInner {
    pub(super) session_id: String,
    pub(super) backend: Option<ContextBackend>,
    pub(super) meta: ContextRunMeta,
    pub(super) hydrated: bool,
    pub(super) context_state: ContextState,
    pub(super) prepared: Option<PreparedSnapshot>,
    pub(super) allowed_objects: BTreeSet<String>,
    pub(super) allowed_objects_cursor: Option<u64>,
    /// Used only when no durable backend is attached (unit-test namespaces);
    /// live runtimes read immutable trace objects on demand from SQLite.
    pub(super) memory_objects: BTreeMap<String, Object>,
}

pub(super) struct PreparedSnapshot {
    identity: Value,
    model_input: Value,
    history: Value,
    transform: Value,
    max_output: u64,
    pub(super) components: Vec<PromptComponent>,
    pub(super) elided_by_compaction: HashMap<String, Vec<PromptComponent>>,
    current_bytes: Vec<u8>,
    pins_bytes: Vec<u8>,
}

impl ContextView {
    /// Creates a session-local context directory view.
    pub(in crate::host) fn new(session_id: String, backend: Option<ContextBackend>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ContextInner {
                session_id,
                backend,
                meta: ContextRunMeta::default(),
                hydrated: false,
                context_state: ContextState::default(),
                prepared: None,
                allowed_objects: BTreeSet::new(),
                allowed_objects_cursor: None,
                memory_objects: BTreeMap::new(),
            })),
            ctl_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Attaches the runtime actor mailbox and journal reader pool.
    pub(in crate::host) fn set_backend(&self, backend: ContextBackend) -> io::Result<()> {
        let mut inner = self.inner.lock().map_err(super::poison)?;
        inner.backend = Some(backend);
        inner.memory_objects.clear();
        Ok(())
    }

    /// Installs the session's durable context state and active run metadata at
    /// the start of a turn.
    pub(in crate::host) fn begin_run(
        &self,
        state: ContextState,
        meta: ContextRunMeta,
    ) -> io::Result<()> {
        let mut inner = self.inner.lock().map_err(super::poison)?;
        inner.context_state = state;
        inner.meta = meta;
        inner.hydrated = true;
        refresh_documents(&mut inner)?;
        Ok(())
    }

    /// Returns the latest active compactions and agent-authored pins, hydrating
    /// from the journal once if needed.
    pub(in crate::host) fn context_state(&self) -> io::Result<ContextState> {
        ensure_hydrated(&self.inner)?;
        let inner = self.inner.lock().map_err(super::poison)?;
        Ok(inner.context_state.clone())
    }

    /// Replaces `current.json` and `pins.json` with one prepared prompt and
    /// registers every addressed trace object in this session's object allowlist.
    pub(in crate::host) fn publish(
        &self,
        prompt: &PromptBuild,
        invocation: &AgentInvocation,
    ) -> io::Result<()> {
        let mut history = Vec::new();
        for event in &invocation.timeline {
            history.push(json!({"id": event.get("id"), "type": event.get("type")}));
        }
        let tail_limit = invocation
            .timeline_tail_limit
            .unwrap_or(TIMELINE_TAIL_LIMIT);
        let mut start = invocation.timeline.len().saturating_sub(tail_limit);
        while start < invocation.timeline.len()
            && invocation.timeline[start]
                .get("type")
                .and_then(Value::as_str)
                == Some("tool_result")
        {
            start += 1;
        }
        let identity = json!({
            "status": "prepared",
            "session_id": invocation.session_id,
            "run_id": invocation.run_id,
            "turn_id": invocation.turn_id,
            "source_event_id": invocation.caused_by,
            "prompt_object_id": prompt.prompt_object_id,
        });
        let model_input = serde_json::to_value(&prompt.model_input).map_err(io::Error::other)?;
        let history_value = json!({
            "input_events": history,
            "tail_limit": tail_limit,
            "selected_start_index": start,
            "excluded_prefix_events": &history[..start],
            "projection": "Selected events are projected to messages; unmatched tool exchanges and non-message events may be omitted. Component event_index values are relative to the selected history or the current run, as indicated by historical.",
            "retrieval": "/agents/self/turns/",
        });
        let transform =
            serde_json::to_value(&invocation.prompt_transform).map_err(io::Error::other)?;

        let mut inner = self.inner.lock().map_err(super::poison)?;
        if invocation.run_id.is_some() {
            inner.meta.run_id = invocation.run_id.clone();
        }
        if invocation.turn_id.is_some() {
            inner.meta.turn_id = invocation.turn_id.clone();
        }
        let cache_in_memory = inner.backend.is_none();
        for addressed in &prompt.objects {
            inner.allowed_objects.insert(addressed.id.clone());
            if cache_in_memory {
                inner
                    .memory_objects
                    .insert(addressed.id.clone(), addressed.object.clone());
            }
            for link in &addressed.object.links {
                if validate_b3_object_id(link).is_ok() {
                    inner.allowed_objects.insert(link.clone());
                }
            }
        }
        inner
            .allowed_objects
            .insert(prompt.prompt_object_id.clone());

        let (current_bytes, pins_bytes) = render_documents(
            &identity,
            &model_input,
            &history_value,
            &transform,
            prompt.model_input.max_tokens,
            &prompt.components,
            &inner.context_state,
        )?;
        inner.prepared = Some(PreparedSnapshot {
            identity,
            model_input,
            history: history_value,
            transform,
            max_output: prompt.model_input.max_tokens,
            components: prompt.components.clone(),
            elided_by_compaction: HashMap::new(),
            current_bytes,
            pins_bytes,
        });
        Ok(())
    }
}

impl Listing for ContextView {
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        for (known, entry) in self.entries()? {
            if known == name {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(vec![
            ("help".to_owned(), Entry::View(Arc::new(HelpView))),
            (
                "current.json".to_owned(),
                Entry::View(Arc::new(Document {
                    inner: Arc::clone(&self.inner),
                    kind: DocumentKind::Current,
                })),
            ),
            (
                "pins.json".to_owned(),
                Entry::View(Arc::new(Document {
                    inner: Arc::clone(&self.inner),
                    kind: DocumentKind::Pins,
                })),
            ),
            (
                "ctl".to_owned(),
                Entry::Control(Arc::new(ContextControl {
                    inner: Arc::clone(&self.inner),
                    ctl_lock: Arc::clone(&self.ctl_lock),
                })),
            ),
            (
                "objects".to_owned(),
                Entry::Directory(Arc::new(ObjectsDir {
                    inner: Arc::clone(&self.inner),
                })),
            ),
        ])
    }
}

struct HelpView;

impl View for HelpView {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(HELP.as_bytes().to_vec())
    }
}

enum DocumentKind {
    Current,
    Pins,
}

struct Document {
    inner: Arc<Mutex<ContextInner>>,
    kind: DocumentKind,
}

impl View for Document {
    fn read(&self) -> io::Result<Vec<u8>> {
        let inner = self.inner.lock().map_err(super::poison)?;
        let Some(prepared) = inner.prepared.as_ref() else {
            return Ok(super::super::documents::line(
                &json!({"status": "not_prepared"}),
            ));
        };
        match self.kind {
            DocumentKind::Current => Ok(prepared.current_bytes.clone()),
            DocumentKind::Pins => Ok(prepared.pins_bytes.clone()),
        }
    }
}

struct ObjectsDir {
    inner: Arc<Mutex<ContextInner>>,
}

impl Listing for ObjectsDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(Vec::new())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        if validate_b3_object_id(name).is_err() {
            return Ok(None);
        }
        let (memory_hit, allowed_now, last_cursor, session_id, backend) = {
            let inner = self.inner.lock().map_err(super::poison)?;
            (
                inner.memory_objects.get(name).cloned(),
                inner.allowed_objects.contains(name),
                inner.allowed_objects_cursor,
                inner.session_id.clone(),
                inner.backend.clone(),
            )
        };
        if let Some(object) = memory_hit {
            let bytes = serialize_object(&object)?;
            return Ok(Some(Entry::View(Arc::new(StaticView(bytes)))));
        }
        let Some(backend) = backend else {
            return Ok(None);
        };
        let is_allowed = if allowed_now {
            true
        } else {
            let session = session_id.clone();
            let (newly_allowed, next_cursor) = backend.readers.read(move |dispatch| {
                let mut found = BTreeSet::new();
                let cursor = session_allowed_objects_after(
                    dispatch,
                    &session,
                    last_cursor,
                    None,
                    &mut found,
                )
                .map_err(io::Error::other)?;
                Ok((found, cursor))
            })?;
            let mut inner = self.inner.lock().map_err(super::poison)?;
            inner.allowed_objects.extend(newly_allowed);
            inner.allowed_objects_cursor = Some(
                inner
                    .allowed_objects_cursor
                    .map_or(next_cursor, |prev| prev.max(next_cursor)),
            );
            inner.allowed_objects.contains(name)
        };
        if !is_allowed {
            return Ok(None);
        }
        let id = name.to_owned();
        let object = backend
            .readers
            .read(move |dispatch| dispatch.trace_object(&id).map_err(io::Error::other))?;
        let Some(object) = object else {
            return Ok(None);
        };
        let bytes = serialize_object(&object)?;
        Ok(Some(Entry::View(Arc::new(StaticView(bytes)))))
    }
}

struct StaticView(Vec<u8>);

impl View for StaticView {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(self.0.clone())
    }
}

fn serialize_object(object: &Object) -> io::Result<Vec<u8>> {
    let value = serde_json::to_value(object).map_err(io::Error::other)?;
    Ok(super::super::documents::line(&value))
}

pub(super) fn ensure_hydrated(inner: &Arc<Mutex<ContextInner>>) -> io::Result<()> {
    let (hydrated, session_id, backend) = {
        let guard = inner.lock().map_err(super::poison)?;
        (
            guard.hydrated,
            guard.session_id.clone(),
            guard.backend.clone(),
        )
    };
    if hydrated {
        return Ok(());
    }
    let Some(backend) = backend else {
        let mut guard = inner.lock().map_err(super::poison)?;
        guard.hydrated = true;
        return Ok(());
    };
    let state = backend.readers.read(move |dispatch| {
        session_context_state(dispatch, &session_id, None).map_err(io::Error::other)
    })?;
    let mut guard = inner.lock().map_err(super::poison)?;
    if !guard.hydrated {
        guard.context_state = state;
        guard.hydrated = true;
        refresh_documents(&mut guard)?;
    }
    Ok(())
}

pub(super) fn refresh_documents(inner: &mut ContextInner) -> io::Result<()> {
    let state = inner.context_state.clone();
    let Some(prepared) = inner.prepared.as_mut() else {
        return Ok(());
    };
    let (current_bytes, pins_bytes) = render_documents(
        &prepared.identity,
        &prepared.model_input,
        &prepared.history,
        &prepared.transform,
        prepared.max_output,
        &prepared.components,
        &state,
    )?;
    prepared.current_bytes = current_bytes;
    prepared.pins_bytes = pins_bytes;
    Ok(())
}

fn render_documents(
    identity: &Value,
    model_input: &Value,
    history: &Value,
    transform: &Value,
    max_output: u64,
    components: &[PromptComponent],
    context_state: &ContextState,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut rendered_components = Vec::with_capacity(components.len());
    let mut estimated_input: usize = 0;
    let mut pins = Vec::new();
    let mut rendered_agent_pin_ids = BTreeSet::new();

    for component in components {
        let tokens = estimated_component_tokens(component).map_err(io::Error::other)?;
        estimated_input = estimated_input.saturating_add(tokens);
        let mut value = serde_json::to_value(component).map_err(io::Error::other)?;
        if let Some(map) = value.as_object_mut() {
            map.insert("estimated_tokens".to_owned(), json!(tokens));
        }
        rendered_components.push(value);

        if let Some(info) = harness_pin_info(component) {
            pins.push(json!({
                "component_object_id": component.object_id,
                "kind": component.kind,
                "created_by": "harness",
                "scope": "turn",
                "authority": info.authority,
                "reason": info.reason,
            }));
        } else if let Some(pin) =
            matching_agent_pin(component, context_state).map_err(io::Error::other)?
        {
            rendered_agent_pin_ids.insert(pin.object_id.clone());
            pins.push(json!({
                "component_object_id": component.object_id,
                "kind": component.kind,
                "created_by": "agent",
                "scope": "session",
                "authority": "agent",
                "reason": pin.reason,
            }));
        }
    }
    for pin in &context_state.pins {
        if rendered_agent_pin_ids.contains(&pin.object_id) {
            continue;
        }
        pins.push(json!({
            "component_object_id": pin.object_id,
            "kind": Value::Null,
            "created_by": "agent",
            "scope": "session",
            "authority": "agent",
            "reason": pin.reason,
        }));
    }

    let compactions: Vec<Value> = context_state
        .compactions
        .iter()
        .map(|compaction| {
            json!({
                "object_id": compaction.object_id,
                "replaced_object_ids": compaction.replaced_object_ids,
                "summary": compaction.summary,
            })
        })
        .collect();

    let mut current = identity.clone();
    current["schema"] = json!("ansi.context.current.v1");
    current["model_input"] = model_input.clone();
    current["components"] = Value::Array(rendered_components);
    current["compactions"] = Value::Array(compactions);
    current["history"] = history.clone();
    current["transform"] = transform.clone();
    current["tokens"] = json!({
        "input": null,
        "input_source": "unavailable_before_response",
        "estimated_input": estimated_input,
        "context_window": null,
        "max_output": max_output,
    });

    let mut pinned = identity.clone();
    pinned["schema"] = json!("ansi.context.pins.v1");
    pinned["pins"] = Value::Array(pins);

    Ok((
        super::super::documents::line(&current),
        super::super::documents::line(&pinned),
    ))
}

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod shell_tests;
#[cfg(test)]
mod tests;
