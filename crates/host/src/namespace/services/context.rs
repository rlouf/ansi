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

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::io;
use std::sync::{Arc, Mutex};

use ansi_agent::{
    AgentInvocation, ContextState, ModelInput, PromptBuild, PromptComponent, TIMELINE_TAIL_LIMIT,
    estimated_component_tokens, harness_pin_info, matching_agent_pin, validate_b3_object_id,
};
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionOutcome, ActionSpec,
    CompiledSchema, Entry, Listing, View,
};
use ansi_substrate::Object;
use serde_json::{Value, json};

use crate::context_state::{session_allowed_objects_after, session_context_state};
use crate::journal_read::SharedReaders;
use crate::namespace::actions::stub_entry;
use crate::runtime::AgentEventSink;

mod ctl;
use ctl::{ContextControl, CtlCommand};

const MAX_SESSION_OUTPUT_FILES: usize = 64;
const MAX_SESSION_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

const HELP: &str = "ANSI context namespace (/context)\n\n\
Inspect and manage this session's working memory without mutating the underlying journal.\n\n\
Files:\n\
  /context/help              This guide.\n\
  /context/status            Tab-separated summary of prepared prompt components, ~tokens, pins, and previews.\n\
  /context/pins              Tab-separated list of active harness and agent-authored pins.\n\
  /context/current.json      Last prepared model prompt JSON: components (with b3:... object_id and estimated_tokens), active compactions, history selection, and token summary.\n\
  /context/pins.json         Active harness pins (created_by: \"harness\", inviolable) and agent pins (created_by: \"agent\").\n\
  /context/outputs/<id>      Full untruncated stdout/stderr logs spilled when a command exceeds the inline preview limit.\n\
  /context/objects/<b3:...>  Non-listable directory serving immutable trace objects belonging to this session.\n\
  /context/ctl               Raw JSONL control file (one JSON command per line, max 64 KiB/line).\n\n\
Executable commands (run any with --help or --describe):\n\
  /context/compact --components 2..5 --summary \"...\"\n\
      Replace completed non-pinned components (0-based index, inclusive range `start..end`, unique `b3:` prefix, or full `b3:...` object_id; repeatable `--components`) with a derived summary (max 16 KiB).\n\
  /context/restore --object-id b3:...\n\
      Uncompact a derived compaction by its b3:... object_id or unique prefix (tip-first for chained compactions).\n\
  /context/pin --object-id <id> [--reason \"...\"]\n\
      Pin a component so automatic transforms never trim or drop it.\n\
  /context/unpin --object-id <id>\n\
      Remove an agent-authored pin (harness pins cannot be unpinned).\n";

/// Connects `/context/ctl` mutations to the runtime actor's mailbox and
/// `/context/objects/` lookups to the read-only journal reader pool.
#[derive(Clone)]
pub(crate) struct ContextBackend {
    pub(crate) sink: AgentEventSink,
    pub(crate) readers: Arc<SharedReaders>,
}

/// Active run metadata stamped onto durable `ansi.context.*` session events.
#[derive(Clone, Debug, Default)]
pub(crate) struct ContextRunMeta {
    pub(crate) run_id: Option<String>,
    pub(crate) turn_id: Option<String>,
    // Native invocations carry just the model window. Keep the two fields
    // exposed by current.json once per run, without retaining its payloads.
    pub(crate) history: Option<Arc<[HistoryEvent]>>,
}

/// Holds the session-local `/context/` state shared by `help`, `current.json`,
/// `pins.json`, `ctl`, and `objects/`.
pub(crate) struct ContextView {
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
    /// Session-local spilled command outputs readable under `/context/outputs/`.
    pub(super) outputs: BTreeMap<String, Arc<[u8]>>,
    pub(super) output_order: VecDeque<String>,
    pub(super) output_bytes: usize,
    pub(super) next_output_seq: u64,
}

pub(super) struct PreparedSnapshot {
    identity: Value,
    model_input: ModelInput,
    history: Arc<[HistoryEvent]>,
    tail_limit: usize,
    selected_start: usize,
    transform: Value,
    pub(super) components: Vec<PromptComponent>,
    pub(super) elided_by_compaction: HashMap<String, Vec<PromptComponent>>,
    // Built on the first read, shared by all four files until the prompt or pins change.
    documents: Option<RenderedContextDocs>,
}

// Retain only the fields exposed by current.json. The excluded prefix
// refers to the same events and is serialized only if the file is read.
#[derive(Debug, serde::Serialize)]
pub(crate) struct HistoryEvent {
    id: Option<Value>,
    r#type: Option<Value>,
}

impl From<&serde_json::Map<String, Value>> for HistoryEvent {
    fn from(event: &serde_json::Map<String, Value>) -> Self {
        Self {
            id: event.get("id").cloned(),
            r#type: event.get("type").cloned(),
        }
    }
}

impl ContextView {
    /// Creates a session-local context directory view.
    pub(crate) fn new(session_id: String, backend: Option<ContextBackend>) -> Self {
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
                outputs: BTreeMap::new(),
                output_order: VecDeque::new(),
                output_bytes: 0,
                next_output_seq: 0,
            })),
            ctl_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Attaches the runtime actor mailbox and journal reader pool.
    pub(crate) fn set_backend(&self, backend: ContextBackend) -> io::Result<()> {
        let mut inner = self.inner.lock().map_err(super::poison)?;
        inner.backend = Some(backend);
        inner.memory_objects.clear();
        Ok(())
    }

    /// Installs the session's durable context state and active run metadata at
    /// the start of a turn.
    pub(crate) fn begin_run(&self, state: ContextState, meta: ContextRunMeta) -> io::Result<()> {
        let mut inner = self.inner.lock().map_err(super::poison)?;
        inner.context_state = state;
        inner.meta = meta;
        inner.hydrated = true;
        invalidate_documents(&mut inner);
        Ok(())
    }

    /// Returns the latest active compactions and agent-authored pins, hydrating
    /// from the journal once if needed.
    pub(crate) fn context_state(&self) -> io::Result<ContextState> {
        ensure_hydrated(&self.inner)?;
        let inner = self.inner.lock().map_err(super::poison)?;
        Ok(inner.context_state.clone())
    }

    /// Stores an oversized command output stream under `/context/outputs/` and
    /// returns its guest-visible path.
    pub(crate) fn record_output(&self, stream: &str, content: &str) -> io::Result<String> {
        let mut inner = self.inner.lock().map_err(super::poison)?;
        inner.next_output_seq = inner.next_output_seq.saturating_add(1);
        let safe_stream = match stream {
            "stdout" | "stderr" => stream,
            _ => "output",
        };
        let name = format!("{:03}-{safe_stream}.txt", inner.next_output_seq);
        let bytes: Arc<[u8]> = Arc::from(content.as_bytes());
        let len = bytes.len();
        while !inner.output_order.is_empty()
            && (inner.outputs.len() >= MAX_SESSION_OUTPUT_FILES
                || inner.output_bytes.saturating_add(len) > MAX_SESSION_OUTPUT_BYTES)
        {
            if let Some(oldest) = inner.output_order.pop_front()
                && let Some(evicted) = inner.outputs.remove(&oldest)
            {
                inner.output_bytes = inner.output_bytes.saturating_sub(evicted.len());
            }
        }
        inner.output_bytes = inner.output_bytes.saturating_add(len);
        inner.output_order.push_back(name.clone());
        inner.outputs.insert(name.clone(), bytes);
        Ok(format!("/context/outputs/{name}"))
    }

    /// Replaces `current.json` and `pins.json` with one prepared prompt and
    /// registers every addressed trace object in this session's object allowlist.
    pub(crate) fn publish(
        &self,
        prompt: &PromptBuild,
        invocation: &AgentInvocation,
    ) -> io::Result<()> {
        let tail_limit = invocation
            .timeline_tail_limit
            .unwrap_or(TIMELINE_TAIL_LIMIT);
        let identity = json!({
            "status": "prepared",
            "session_id": invocation.session_id,
            "run_id": invocation.run_id,
            "turn_id": invocation.turn_id,
            "source_event_id": invocation.caused_by,
            "prompt_object_id": prompt.prompt_object_id,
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
        let history = inner
            .meta
            .history
            .clone()
            .unwrap_or_else(|| invocation.timeline.iter().map(HistoryEvent::from).collect());
        let mut start = history.len().saturating_sub(tail_limit);
        while start < history.len()
            && history[start].r#type.as_ref().and_then(Value::as_str) == Some("tool_result")
        {
            start += 1;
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

        inner.prepared = Some(PreparedSnapshot {
            identity,
            model_input: prompt.model_input.clone(),
            history,
            tail_limit,
            selected_start: start,
            transform,
            components: prompt.components.clone(),
            elided_by_compaction: HashMap::new(),
            documents: None,
        });
        Ok(())
    }

    /// Returns the synchronous [`Action`]s backing `/context/{compact,restore,pin,unpin}`.
    pub(crate) fn actions(&self) -> Vec<(ActionId, Arc<dyn Action>)> {
        let control = Arc::new(ContextControl {
            inner: Arc::clone(&self.inner),
            ctl_lock: Arc::clone(&self.ctl_lock),
        });
        [
            ContextAction::new(
                "compact",
                "Compact completed non-pinned context components into a derived summary.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["components", "summary"],
                    "properties": {
                        "components": {
                            "type": "array",
                            "minItems": 1,
                            "items": { "type": "string", "minLength": 1 },
                            "description": "Component selector (0-based index, start..end range, b3: prefix, or full object_id)"
                        },
                        "summary": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Summary replacing the selected components (max 16 KiB)"
                        }
                    }
                }),
                Arc::clone(&control),
            ),
            ContextAction::new(
                "restore",
                "Uncompact a derived compaction by its b3:... object_id or unique prefix.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["object_id"],
                    "properties": {
                        "object_id": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Compaction b3:... object_id or unique prefix"
                        }
                    }
                }),
                Arc::clone(&control),
            ),
            ContextAction::new(
                "pin",
                "Pin a context component against automatic trimming or eviction.",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["object_id"],
                    "properties": {
                        "object_id": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Component index, unique b3: prefix, or full object_id"
                        },
                        "reason": {
                            "type": "string",
                            "maxLength": 512,
                            "description": "Optional reason for keeping this component pinned"
                        }
                    }
                }),
                Arc::clone(&control),
            ),
            ContextAction::new(
                "unpin",
                "Remove an agent-authored pin (harness pins cannot be unpinned).",
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["object_id"],
                    "properties": {
                        "object_id": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Component index, unique b3: prefix, or full object_id"
                        }
                    }
                }),
                control,
            ),
        ]
        .into_iter()
        .map(|action| (action.spec.id.clone(), Arc::new(action) as Arc<dyn Action>))
        .collect()
    }
}

struct ContextAction {
    op: &'static str,
    spec: ActionSpec,
    validator: CompiledSchema,
    control: Arc<ContextControl>,
}

impl ContextAction {
    fn new(
        op: &'static str,
        description: &'static str,
        input_schema: Value,
        control: Arc<ContextControl>,
    ) -> Self {
        let id = ActionId::new("context", op).expect("valid static context action id");
        let validator = CompiledSchema::new(&input_schema);
        Self {
            op,
            spec: ActionSpec {
                schema_version: ACTION_SPEC_VERSION,
                id,
                description: description.to_owned(),
                input_schema,
                command_path: Some(format!("/context/{op}")),
                permission: None,
                synchronous: true,
            },
            validator,
            control,
        }
    }
}

impl Action for ContextAction {
    fn spec(&self) -> ActionSpec {
        self.spec.clone()
    }

    fn invoke(&self, _key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        if let Err(error) = self.validator.validate(&input) {
            return Ok(ActionOutcome::Refused(error));
        }
        let Value::Object(mut payload) = input else {
            return Ok(ActionOutcome::Refused(ActionError::validation(
                "context command input must be a JSON object",
                None,
            )));
        };
        payload.insert("op".to_owned(), json!(self.op));
        let command: CtlCommand = match serde_json::from_value(Value::Object(payload)) {
            Ok(command) => command,
            Err(error) => {
                return Ok(ActionOutcome::Refused(ActionError::validation(
                    error.to_string(),
                    None,
                )));
            }
        };
        match self.control.execute(command) {
            Ok(value) => Ok(ActionOutcome::Sync(value)),
            Err(error) => Ok(ActionOutcome::Refused(ActionError::new(
                ActionErrorCode::Refused,
                error.to_string(),
            ))),
        }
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
            ("help".to_owned(), Entry::File(Arc::from(HELP.as_bytes()))),
            (
                "status".to_owned(),
                Entry::View(Arc::new(Document {
                    inner: Arc::clone(&self.inner),
                    kind: DocumentKind::StatusTable,
                })),
            ),
            (
                "pins".to_owned(),
                Entry::View(Arc::new(Document {
                    inner: Arc::clone(&self.inner),
                    kind: DocumentKind::PinsTable,
                })),
            ),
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
                "outputs".to_owned(),
                Entry::Directory(Arc::new(OutputsDir {
                    inner: Arc::clone(&self.inner),
                })),
            ),
            (
                "objects".to_owned(),
                Entry::Directory(Arc::new(ObjectsDir {
                    inner: Arc::clone(&self.inner),
                })),
            ),
            (
                "compact".to_owned(),
                stub_entry(&ActionId::new("context", "compact").expect("valid id")),
            ),
            (
                "restore".to_owned(),
                stub_entry(&ActionId::new("context", "restore").expect("valid id")),
            ),
            (
                "pin".to_owned(),
                stub_entry(&ActionId::new("context", "pin").expect("valid id")),
            ),
            (
                "unpin".to_owned(),
                stub_entry(&ActionId::new("context", "unpin").expect("valid id")),
            ),
        ])
    }
}

enum DocumentKind {
    Current,
    Pins,
    StatusTable,
    PinsTable,
}

struct Document {
    inner: Arc<Mutex<ContextInner>>,
    kind: DocumentKind,
}

impl View for Document {
    fn read(&self) -> io::Result<Vec<u8>> {
        let mut inner = self.inner.lock().map_err(super::poison)?;
        let ContextInner {
            prepared,
            context_state,
            ..
        } = &mut *inner;
        let Some(prepared) = prepared else {
            return match self.kind {
                DocumentKind::Current | DocumentKind::Pins => {
                    Ok(crate::documents::line(&json!({"status": "not_prepared"})))
                }
                DocumentKind::StatusTable | DocumentKind::PinsTable => {
                    Ok(b"status: not_prepared\n".to_vec())
                }
            };
        };
        let docs = match &prepared.documents {
            Some(docs) => docs,
            None => {
                let docs = render_documents(prepared, context_state)?;
                prepared.documents.insert(docs)
            }
        };
        match self.kind {
            DocumentKind::Current => Ok(docs.current_bytes.clone()),
            DocumentKind::Pins => Ok(docs.pins_bytes.clone()),
            DocumentKind::StatusTable => Ok(docs.status_bytes.clone()),
            DocumentKind::PinsTable => Ok(docs.pins_table_bytes.clone()),
        }
    }
}

struct OutputsDir {
    inner: Arc<Mutex<ContextInner>>,
}

impl Listing for OutputsDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let inner = self.inner.lock().map_err(super::poison)?;
        Ok(inner
            .outputs
            .iter()
            .map(|(name, bytes)| (name.clone(), Entry::File(Arc::clone(bytes))))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let inner = self.inner.lock().map_err(super::poison)?;
        Ok(inner
            .outputs
            .get(name)
            .map(|bytes| Entry::File(Arc::clone(bytes))))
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
            return Ok(Some(Entry::File(Arc::from(bytes))));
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
        Ok(Some(Entry::File(Arc::from(bytes))))
    }
}

fn serialize_object(object: &Object) -> io::Result<Vec<u8>> {
    let value = serde_json::to_value(object).map_err(io::Error::other)?;
    Ok(crate::documents::line(&value))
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
        invalidate_documents(&mut guard);
    }
    Ok(())
}

fn invalidate_documents(inner: &mut ContextInner) {
    if let Some(prepared) = &mut inner.prepared {
        prepared.documents = None;
    }
}

struct RenderedContextDocs {
    current_bytes: Vec<u8>,
    pins_bytes: Vec<u8>,
    status_bytes: Vec<u8>,
    pins_table_bytes: Vec<u8>,
}

fn render_documents(
    prepared: &PreparedSnapshot,
    context_state: &ContextState,
) -> io::Result<RenderedContextDocs> {
    let PreparedSnapshot {
        identity,
        model_input,
        history,
        tail_limit,
        selected_start,
        transform,
        components,
        ..
    } = prepared;
    let mut rendered_components = Vec::with_capacity(components.len());
    let mut estimated_input: usize = 0;
    let mut pins = Vec::new();
    let mut pin_by_index: Vec<&str> = Vec::with_capacity(components.len());
    let mut rendered_agent_pin_ids = BTreeSet::new();

    for (index, component) in components.iter().enumerate() {
        let tokens = estimated_component_tokens(component).map_err(io::Error::other)?;
        estimated_input = estimated_input.saturating_add(tokens);
        let mut value = serde_json::to_value(component).map_err(io::Error::other)?;
        if let Some(map) = value.as_object_mut() {
            map.insert("index".to_owned(), json!(index));
            map.insert("estimated_tokens".to_owned(), json!(tokens));
        }
        rendered_components.push(value);

        if let Some(info) = harness_pin_info(component) {
            pin_by_index.push("harness");
            pins.push(json!({
                "component_object_id": component.object_id,
                "kind": component.kind,
                "created_by": "harness",
                "scope": "turn",
                "authority": info.authority,
                "reason": info.reason,
            }));
        } else if let Some(pin) = matching_agent_pin(component, context_state) {
            pin_by_index.push("agent");
            rendered_agent_pin_ids.insert(pin.object_id.clone());
            pins.push(json!({
                "component_object_id": component.object_id,
                "kind": component.kind,
                "created_by": "agent",
                "scope": "session",
                "authority": "agent",
                "reason": pin.reason,
            }));
        } else {
            pin_by_index.push("-");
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

    let prompt_id = identity
        .get("prompt_object_id")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let mut status_table = String::new();
    let _ = writeln!(
        status_table,
        "prompt: {prompt_id}  est_tokens: {estimated_input}  compactions: {}",
        compactions.len()
    );
    let _ = writeln!(status_table, "IDX\tOBJECT_ID\tKIND\t~TOK\tPIN\tPREVIEW");
    for (idx, comp) in rendered_components.iter().enumerate() {
        let id = comp.get("object_id").and_then(Value::as_str).unwrap_or("-");
        let kind = comp.get("kind").and_then(Value::as_str).unwrap_or("-");
        let tok = comp
            .get("estimated_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let pin = pin_by_index.get(idx).copied().unwrap_or("-");
        let raw_preview = component_preview(comp);
        let preview = sanitize_preview(&raw_preview);
        let _ = writeln!(status_table, "{idx}\t{id}\t{kind}\t{tok}\t{pin}\t{preview}");
    }

    let mut pins_table = String::from("OBJECT_ID\tCREATED_BY\tSCOPE\tKIND\tREASON\n");
    for pin in &pins {
        let id = pin
            .get("component_object_id")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let created_by = pin.get("created_by").and_then(Value::as_str).unwrap_or("-");
        let scope = pin.get("scope").and_then(Value::as_str).unwrap_or("-");
        let kind = pin.get("kind").and_then(Value::as_str).unwrap_or("-");
        let reason = pin.get("reason").and_then(Value::as_str).unwrap_or("-");
        let _ = writeln!(pins_table, "{id}\t{created_by}\t{scope}\t{kind}\t{reason}");
    }

    let mut current = identity.clone();
    current["schema"] = json!("ansi.context.current.v1");
    current["model_input"] = serde_json::to_value(model_input).map_err(io::Error::other)?;
    current["components"] = Value::Array(rendered_components);
    current["compactions"] = Value::Array(compactions);
    current["history"] = json!({
        "input_events": history.as_ref(),
        "tail_limit": tail_limit,
        "selected_start_index": *selected_start,
        "excluded_prefix_events": &history[..*selected_start],
        "projection": "Selected events are projected to messages; unmatched tool exchanges and non-message events may be omitted. Component event_index values are relative to the selected history or the current run, as indicated by historical.",
        "retrieval": "/sessions/self/turns/",
    });
    current["transform"] = transform.clone();
    current["tokens"] = json!({
        "input": null,
        "input_source": "unavailable_before_response",
        "estimated_input": estimated_input,
        "context_window": null,
        "max_output": model_input.max_tokens,
    });

    let mut pinned = identity.clone();
    pinned["schema"] = json!("ansi.context.pins.v1");
    pinned["pins"] = Value::Array(pins);

    Ok(RenderedContextDocs {
        current_bytes: crate::documents::line(&current),
        pins_bytes: crate::documents::line(&pinned),
        status_bytes: status_table.into_bytes(),
        pins_table_bytes: pins_table.into_bytes(),
    })
}

fn component_preview(comp: &Value) -> String {
    if let Some(text) = comp
        .pointer("/message/content")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return text.to_owned();
    }
    if let Some(calls) = comp
        .pointer("/message/tool_calls")
        .and_then(Value::as_array)
        && !calls.is_empty()
    {
        let names: Vec<&str> = calls
            .iter()
            .filter_map(|c| c.pointer("/function/name").and_then(Value::as_str))
            .collect();
        if !names.is_empty() {
            return format!("[tool_calls: {}]", names.join(", "));
        }
    }
    if comp
        .pointer("/message/_anthropic_thinking")
        .and_then(Value::as_array)
        .is_some_and(|blocks| !blocks.is_empty())
    {
        return "[thinking]".to_owned();
    }
    comp.pointer("/data/summary")
        .or_else(|| comp.pointer("/data/content"))
        .or_else(|| comp.get("representation"))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

fn sanitize_preview(raw: &str) -> String {
    let mut collapsed = String::new();
    let mut prev_ws = false;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t') {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    let count = collapsed.chars().count();
    if count > 72 {
        let truncated: String = collapsed.chars().take(69).collect();
        format!("{truncated}...")
    } else {
        collapsed
    }
}

#[cfg(test)]
mod e2e_tests;
#[cfg(test)]
mod shell_tests;
#[cfg(test)]
mod tests;
