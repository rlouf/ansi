//! Persists the REPL event graph through content-addressed SQLite objects.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::effect::EffectEvent;
use crate::provider::conversation::ConversationMessage;
use crate::provider::model::{ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage};
use crate::runtime::agent::{AgentState, UserActionTrace, UserShellInvocation};
use crate::runtime::context::ContextTransform;
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::{InvocationId, ModelInvocation, TurnTrace};
use crate::semantic::domain::ActionDomain;
use crate::semantic::refs::WorkspaceRevision;
use crate::store::content::{
    ContentStore, Derivation, ObjectId, StoreError, StoreTransaction, StoredObject,
};
use crate::surface::compiler::SchemaConstraintMode;

use crate::repl::log::{ReplLogEntry, SessionEventId, SessionInput, SessionLog};
use crate::repl::{ReplBackendError, ReplOutput};

const FORMAT_VERSION: &str = "3";
const FORMAT_SETTING: &str = "ansi.session_store.version";
const WORKSPACE_NAMESPACE_DOMAIN: &str = "ansi 2026-08 session workspace namespace";

const ROOT_KIND: &str = "ansi.session_root";
const ROOT_SCHEMA: &str = "ansi.session_root.v3";
const EVENT_KIND: &str = "ansi.session_event";
const EVENT_SCHEMA: &str = "ansi.session_event.v1";
const METADATA_KIND: &str = "ansi.session_metadata";
const METADATA_SCHEMA: &str = "ansi.session_metadata.v1";
const JOURNAL_EVENT_KIND: &str = "ansi.agent_session_event";
const JOURNAL_EVENT_SCHEMA: &str = "ansi.agent_session_event.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoreVerificationReport {
    pub(crate) objects: usize,
    pub(crate) derivations: usize,
    pub(crate) refs: usize,
    pub(crate) index_entries: usize,
    pub(crate) workspaces: usize,
    pub(crate) sessions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoreRebuildReport {
    pub(crate) workspaces: usize,
    pub(crate) index_entries: usize,
}

pub(crate) struct ContentSessionStore {
    store: ContentStore,
    namespace: SessionNamespace,
    root: ObjectId,
    event_ids: Vec<ObjectId>,
    conversations: Vec<Vec<ObjectId>>,
    heads: BTreeMap<String, ObjectId>,
    metadata: BTreeMap<String, SessionMetadata>,
    metadata_heads: BTreeMap<String, ObjectId>,
    fully_loaded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSummary {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) preview: Option<String>,
    pub(crate) updated_at_millis: Option<i64>,
    pub(crate) last_event: Option<usize>,
    pub(crate) created_at_millis: Option<i64>,
    pub(crate) checkpoint_count: usize,
}

pub(crate) struct SessionSnapshot {
    pub(crate) summary: SessionSummary,
    pub(crate) log: SessionLog,
    pub(crate) checkpoints: Vec<SessionEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionDeletion {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) last_event: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionMetadata {
    session_id: String,
    name: Option<String>,
    preview: Option<String>,
    created_at_millis: i64,
    updated_at_millis: i64,
}

struct SessionMetadataCatalog {
    entries: BTreeMap<String, SessionMetadata>,
    heads: BTreeMap<String, ObjectId>,
}

#[derive(Clone, Copy)]
enum SessionLoad {
    Full,
    Catalog,
}

#[derive(Clone, Copy)]
enum SessionSelection<'a> {
    Active,
    Fresh { id: &'a str, name: Option<&'a str> },
    Named(&'a str),
}

struct SessionNamespace {
    workspace_root: PathBuf,
    root_setting: String,
    active_branch_setting: String,
    event_index: String,
    branch_prefix: String,
    metadata_prefix: String,
    checkpoint_prefix: String,
}

impl SessionNamespace {
    fn new(workspace_root: &Path) -> Self {
        let identity = workspace_root.to_string_lossy();
        let mut hasher = blake3::Hasher::new_derive_key(WORKSPACE_NAMESPACE_DOMAIN);
        hasher.update(identity.as_bytes());
        let identity = hasher.finalize().to_hex();
        let prefix = format!("ansi.workspace.{identity}");
        Self {
            workspace_root: workspace_root.to_path_buf(),
            root_setting: format!("{prefix}.root"),
            active_branch_setting: format!("{prefix}.active_branch"),
            event_index: format!("{prefix}.events"),
            branch_prefix: format!("session/{identity}/"),
            metadata_prefix: format!("session-metadata/{identity}/"),
            checkpoint_prefix: format!("checkpoint/{identity}/"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EventManifest {
    parent: Option<ObjectId>,
    turn: Option<u64>,
    input: ObjectId,
    output: Vec<ObjectId>,
    journal: Vec<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
enum JournalEventManifest {
    ModelInvocationPrepared(ObjectId),
    ModelInvocationFailed(ObjectId),
    EffectRecorded(ObjectId),
    ContextTransformed(ObjectId),
    MessageAppended(ObjectId),
    KnowledgeObserved(ObjectId),
    TraceAppended(ObjectId),
    TurnRecorded(ObjectId),
    UserActionRecorded(ObjectId),
    TurnStarted(usize),
    SkillCatalogObserved(ObjectId),
    SkillActivated(ObjectId),
    SkillResourceRead(ObjectId),
    StateChanged(AgentState),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TurnManifest {
    turn: usize,
    invocation_id: InvocationId,
    conversation: crate::provider::conversation::ConversationCursor,
    workspace_revision: Option<WorkspaceRevision>,
    action_domain: ObjectId,
    surface: Vec<ObjectId>,
    schema_mode: SchemaConstraintMode,
    request_metadata: ModelRequestMetadata,
    assistant_message_index: usize,
    actions: Vec<ObjectId>,
    observations: Vec<ObjectId>,
    executions: Vec<ObjectId>,
    usage: Option<ModelUsage>,
    timing: Option<ModelTiming>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExecutionManifest {
    tool_call_id: String,
    action: ObjectId,
    observations: Vec<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum UserActionManifest {
    Semantic {
        action: ObjectId,
        observations: Vec<ObjectId>,
        context_message_index: usize,
    },
    UserShell {
        invocation: UserShellInvocation,
        shell: PathBuf,
        exit_code: Option<i32>,
        observations: Vec<ObjectId>,
    },
}

struct TurnArtifacts {
    trace: TurnTrace,
    id: ObjectId,
    action_domain: ObjectId,
    executions: Vec<ExecutionArtifacts>,
}

struct ExecutionArtifacts {
    tool_call_id: String,
    action: ObjectId,
    observations: Vec<ObjectId>,
}

struct JournalEventArtifacts {
    id: ObjectId,
    message: Option<ObjectId>,
    turn: Option<TurnArtifacts>,
    invocation: Option<(InvocationId, ObjectId)>,
}

impl ContentSessionStore {
    pub(crate) fn open(
        path: &Path,
        workspace_root: &Path,
    ) -> Result<(Self, SessionLog), ReplBackendError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Full,
            SessionSelection::Active,
        )
    }

    pub(crate) fn open_fresh_named(
        path: &Path,
        workspace_root: &Path,
        session: &str,
        name: Option<&str>,
    ) -> Result<(Self, SessionLog), ReplBackendError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Catalog,
            SessionSelection::Fresh { id: session, name },
        )
    }

    pub(crate) fn open_named(
        path: &Path,
        workspace_root: &Path,
        session: &str,
    ) -> Result<(Self, SessionLog), ReplBackendError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Full,
            SessionSelection::Named(session),
        )
    }

    fn open_with(
        path: &Path,
        workspace_root: &Path,
        load: SessionLoad,
        selection: SessionSelection<'_>,
    ) -> Result<(Self, SessionLog), ReplBackendError> {
        let mut store = ContentStore::open(path).map_err(session_store_error)?;
        let namespace = SessionNamespace::new(workspace_root);
        validate_store_version(&store)?;
        let root = store
            .setting(&namespace.root_setting)
            .map_err(session_store_error)?;
        let root = match (root, &selection) {
            (Some(root), _selection) => load_root(&store, root)?,
            (None, SessionSelection::Named(session)) => {
                return Err(session_error(format!(
                    "session {session} does not exist in this workspace"
                )));
            }
            (None, SessionSelection::Active | SessionSelection::Fresh { id: _, name: _ }) => {
                initialize_scope(&mut store, &namespace)?
            }
        };
        let event_ids = store
            .index(&namespace.event_index)
            .map_err(session_store_error)?;
        let refs = store
            .refs(&namespace.branch_prefix)
            .map_err(session_store_error)?;
        let mut heads = BTreeMap::new();
        for (name, id) in refs {
            let Some(name) = name.strip_prefix(&namespace.branch_prefix) else {
                return Err(session_error("session ref has an invalid namespace"));
            };
            heads.insert(name.to_owned(), id);
        }
        let active_branch = match selection {
            SessionSelection::Active => store
                .setting(&namespace.active_branch_setting)
                .map_err(session_store_error)?
                .unwrap_or_else(|| "main".to_owned()),
            SessionSelection::Fresh { id, name: _ } => id.to_owned(),
            SessionSelection::Named(session) => {
                if !heads.contains_key(session) {
                    return Err(session_error(format!(
                        "session {session} does not exist in this workspace"
                    )));
                }
                session.to_owned()
            }
        };
        let (events, conversations) = load_events(&store, &event_ids, load)?;
        let mut branches = BTreeMap::new();
        for (name, head) in &heads {
            let head = if head == &root {
                None
            } else {
                Some(event_id_for_object(&event_ids, head)?)
            };
            branches.insert(name.clone(), head);
        }
        match selection {
            SessionSelection::Active if branches.is_empty() => {
                branches.insert(active_branch.clone(), None);
            }
            SessionSelection::Fresh { id: _, name: _ }
                if branches.insert(active_branch.clone(), None).is_some() =>
            {
                return Err(session_error(format!(
                    "generated session id {active_branch} already exists"
                )));
            }
            SessionSelection::Active
            | SessionSelection::Fresh { id: _, name: _ }
            | SessionSelection::Named(_) => {}
        }
        let metadata_catalog = load_metadata(&store, &namespace)?;
        let mut metadata = metadata_catalog.entries;
        let metadata_heads = metadata_catalog.heads;
        match selection {
            SessionSelection::Fresh { id, name } => {
                if let Some(name) = name {
                    ensure_unique_session_name(&metadata, name, None)?;
                }
                let name = name.map(str::to_owned);
                let now = Utc::now().timestamp_millis();
                metadata.insert(
                    id.to_owned(),
                    SessionMetadata {
                        session_id: id.to_owned(),
                        name,
                        preview: None,
                        created_at_millis: now,
                        updated_at_millis: now,
                    },
                );
            }
            SessionSelection::Active | SessionSelection::Named(_) => {}
        }
        let log = SessionLog {
            events,
            event_offset: match load {
                SessionLoad::Full => 0,
                SessionLoad::Catalog => event_ids.len(),
            },
            branches,
            active_branch,
        };
        log.validate()?;
        Ok((
            Self {
                store,
                namespace,
                root,
                event_ids,
                conversations,
                heads,
                metadata,
                metadata_heads,
                fully_loaded: match load {
                    SessionLoad::Full => true,
                    SessionLoad::Catalog => false,
                },
            },
            log,
        ))
    }

    pub(crate) const fn fully_loaded(&self) -> bool {
        self.fully_loaded
    }

    pub(crate) fn display_name(&self, session: &str) -> Option<&str> {
        let metadata = self.metadata.get(session)?;
        metadata.name.as_deref()
    }

    pub(crate) fn summaries(
        &self,
        log: &SessionLog,
    ) -> Result<Vec<SessionSummary>, ReplBackendError> {
        let mut summaries = build_session_summaries(
            &self.store,
            &self.namespace,
            &self.root,
            &self.event_ids,
            &self.heads,
            &self.metadata,
        )?;
        for (id, head) in &log.branches {
            let mut found = false;
            for summary in &summaries {
                if &summary.id == id {
                    found = true;
                    break;
                }
            }
            if found {
                continue;
            }
            let metadata = self.metadata.get(id);
            let (name, preview, created_at_millis, updated_at_millis) =
                session_metadata_fields(metadata);
            let checkpoint_count = self.checkpoint_count(id)?;
            summaries.push(SessionSummary {
                id: id.clone(),
                name,
                preview,
                updated_at_millis,
                created_at_millis,
                checkpoint_count,
                last_event: match head {
                    Some(head) => session_event_position(*head),
                    None => None,
                },
            });
        }
        sort_session_summaries(&mut summaries);
        Ok(summaries)
    }

    pub(crate) fn load_full_log(
        &mut self,
        active_branch: String,
    ) -> Result<SessionLog, ReplBackendError> {
        let (events, conversations) = load_events(&self.store, &self.event_ids, SessionLoad::Full)?;
        let mut branches = BTreeMap::new();
        for (name, head) in &self.heads {
            let head = if head == &self.root {
                None
            } else {
                Some(event_id_for_object(&self.event_ids, head)?)
            };
            branches.insert(name.clone(), head);
        }
        let log = SessionLog {
            events,
            event_offset: 0,
            branches,
            active_branch,
        };
        log.validate()?;
        self.conversations = conversations;
        self.fully_loaded = true;
        Ok(log)
    }

    pub(crate) fn persist(&mut self, log: &SessionLog) -> Result<(), ReplBackendError> {
        if log.event_offset > self.event_ids.len() {
            return Err(session_error("session log cannot discard persisted events"));
        }
        let persisted_events = self.event_ids.len() - log.event_offset;
        if log.events.len() < persisted_events {
            return Err(session_error("session log cannot discard persisted events"));
        }
        let mut event_ids = self.event_ids.clone();
        let mut conversations = self.conversations.clone();
        let mut metadata = self.metadata.clone();
        let has_new_events = log.events.len() > persisted_events;
        if has_new_events {
            update_session_metadata(
                &mut metadata,
                &log.active_branch,
                &log.events[persisted_events..],
            );
        }
        let transaction = self.store.transaction().map_err(session_store_error)?;
        for event in &log.events[persisted_events..] {
            let parent = parent_object_id(event.parent, &event_ids, &self.root)?;
            let input = put_typed(
                &transaction,
                "ansi.session_input",
                "ansi.session_input.v1",
                &event.input,
                Vec::new(),
            )?;
            let mut outputs = Vec::new();
            for output in &event.output {
                outputs.push(put_typed(
                    &transaction,
                    "ansi.repl_output",
                    "ansi.repl_output.v1",
                    output,
                    Vec::new(),
                )?);
            }
            let mut conversation = parent_conversation(event.parent, &conversations)?;
            let mut links = Vec::new();
            if event.parent.is_some() {
                links.push(parent.clone());
            }
            links.push(input.clone());
            links.extend(outputs.iter().cloned());
            let mut journal = Vec::new();
            let mut invocations = BTreeMap::new();
            for event in &event.agent_events {
                let artifacts = put_journal_event(&transaction, event)?;
                if let Some((invocation_id, object_id)) = &artifacts.invocation {
                    invocations.insert(invocation_id.clone(), object_id.clone());
                }
                if let Some(message) = &artifacts.message {
                    conversation.push(message.clone());
                }
                if let Some(turn) = &artifacts.turn {
                    let Some(invocation) = invocations.get(&turn.trace.invocation_id) else {
                        return Err(session_error(
                            "completed turn has no prepared model invocation",
                        ));
                    };
                    put_prompt_provenance(&transaction, &conversation, turn, invocation)?;
                }
                links.push(artifacts.id.clone());
                journal.push(artifacts.id);
            }
            let manifest = EventManifest {
                parent: event.parent.map(|_id| parent.clone()),
                turn: event.turn,
                input: input.clone(),
                output: outputs.clone(),
                journal,
            };
            let event_id = put_typed(
                &transaction,
                EVENT_KIND,
                EVENT_SCHEMA,
                &manifest,
                links.clone(),
            )?;
            let derivation = Derivation::new(
                "SessionAppend:v1",
                event_id.clone(),
                links,
                &json!({"turn": event.turn}),
            )
            .map_err(session_store_error)?;
            transaction
                .put_derivation(&derivation)
                .map_err(session_store_error)?;
            event_ids.push(event_id);
            conversations.push(conversation);
        }

        let mut heads = BTreeMap::new();
        for (name, head) in &log.branches {
            let head = parent_object_id(*head, &event_ids, &self.root)?;
            let expected = self.heads.get(name);
            if expected != Some(&head) {
                transaction
                    .move_ref(
                        &format!("{}{name}", self.namespace.branch_prefix),
                        expected,
                        &head,
                    )
                    .map_err(session_store_error)?;
            }
            heads.insert(name.clone(), head);
        }
        let mut metadata_heads = self.metadata_heads.clone();
        if has_new_events {
            let Some(session_metadata) = metadata.get(&log.active_branch) else {
                return Err(session_error("active session metadata is missing"));
            };
            let metadata_id = put_typed(
                &transaction,
                METADATA_KIND,
                METADATA_SCHEMA,
                session_metadata,
                Vec::new(),
            )?;
            let expected = self.metadata_heads.get(&log.active_branch);
            if expected != Some(&metadata_id) {
                transaction
                    .move_ref(
                        &format!("{}{}", self.namespace.metadata_prefix, log.active_branch),
                        expected,
                        &metadata_id,
                    )
                    .map_err(session_store_error)?;
            }
            metadata_heads.insert(log.active_branch.clone(), metadata_id);
        }
        let mut position = self.event_ids.len();
        for event_id in &event_ids[self.event_ids.len()..] {
            transaction
                .append_index(&self.namespace.event_index, position, event_id)
                .map_err(session_store_error)?;
            position = position.saturating_add(1);
        }
        transaction
            .set_setting(&self.namespace.active_branch_setting, &log.active_branch)
            .map_err(session_store_error)?;
        transaction
            .delete_refs(&format!(
                "{}{}/",
                self.namespace.checkpoint_prefix, log.active_branch
            ))
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)?;
        self.event_ids = event_ids;
        self.conversations = conversations;
        self.heads = heads;
        self.metadata = metadata;
        self.metadata_heads = metadata_heads;
        Ok(())
    }

    pub(crate) fn checkpoint(
        &mut self,
        session: &str,
        event: &SessionEvent,
    ) -> Result<(), ReplBackendError> {
        if !self.heads.contains_key(session) {
            let transaction = self.store.transaction().map_err(session_store_error)?;
            transaction
                .move_ref(
                    &format!("{}{session}", self.namespace.branch_prefix),
                    None,
                    &self.root,
                )
                .map_err(session_store_error)?;
            transaction
                .set_setting(&self.namespace.active_branch_setting, session)
                .map_err(session_store_error)?;
            transaction.commit().map_err(session_store_error)?;
            self.heads.insert(session.to_owned(), self.root.clone());
        }
        let (suffix, object) = match event {
            SessionEvent::ModelInvocationPrepared(invocation) => (
                format!("0-invocation/{}", invocation.id().as_str()),
                put_model_invocation_checkpoint(&mut self.store, invocation)?,
            ),
            SessionEvent::EffectRecorded(event) => {
                let stage = match event {
                    EffectEvent::Planned {
                        id: _id,
                        target: _target,
                        retry_policy: _retry_policy,
                    } => "0-planned",
                    EffectEvent::Started { id: _id } => "1-started",
                    EffectEvent::Completed {
                        id: _id,
                        outcome: _outcome,
                    } => "2-terminal",
                    EffectEvent::Failed {
                        id: _id,
                        error: _error,
                    } => "2-terminal",
                    EffectEvent::Ambiguous { id: _id } => "2-terminal",
                };
                (
                    format!("1-effect/{}/{stage}", event.id().as_str()),
                    put_effect_checkpoint(&mut self.store, event)?,
                )
            }
            SessionEvent::ModelInvocationFailed(_failure) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::ContextTransformed(_transform) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::MessageAppended(_message) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::KnowledgeObserved(_observation) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::TraceAppended(_trace) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::TurnRecorded(_turn) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::UserActionRecorded(_action) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::TurnStarted(_turn) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::SkillCatalogObserved(_catalog) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::SkillActivated(_activation) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::SkillResourceRead(_resource) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::StateChanged(_state) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
        };
        let name = format!("{}{session}/{suffix}", self.namespace.checkpoint_prefix);
        let expected = self.store.ref_target(&name).map_err(session_store_error)?;
        if expected.as_ref() == Some(&object) {
            return Ok(());
        }
        let transaction = self.store.transaction().map_err(session_store_error)?;
        transaction
            .move_ref(&name, expected.as_ref(), &object)
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)
    }

    pub(crate) fn checkpoints(&self, session: &str) -> Result<Vec<SessionEvent>, ReplBackendError> {
        let prefix = format!("{}{session}/", self.namespace.checkpoint_prefix);
        let refs = self.store.refs(&prefix).map_err(session_store_error)?;
        let mut events = Vec::new();
        for (name, id) in refs {
            if name.contains("/0-invocation/") {
                events.push(SessionEvent::ModelInvocationPrepared(get_model_invocation(
                    &self.store,
                    &id,
                )?));
            } else if name.contains("/1-effect/") {
                events.push(SessionEvent::EffectRecorded(get_typed(
                    &self.store,
                    &id,
                    "ansi.effect_event",
                    "ansi.effect_event.v1",
                )?));
            } else {
                return Err(session_error(format!(
                    "unknown runtime checkpoint ref {name}"
                )));
            }
        }
        Ok(events)
    }

    fn checkpoint_count(&self, session: &str) -> Result<usize, ReplBackendError> {
        let prefix = format!("{}{session}/", self.namespace.checkpoint_prefix);
        let refs = self.store.refs(&prefix).map_err(session_store_error)?;
        Ok(refs.len())
    }
}

fn put_model_invocation_checkpoint(
    store: &mut ContentStore,
    invocation: &ModelInvocation,
) -> Result<ObjectId, ReplBackendError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let id = put_model_invocation(&transaction, invocation)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(id)
}

fn put_effect_checkpoint(
    store: &mut ContentStore,
    event: &EffectEvent,
) -> Result<ObjectId, ReplBackendError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let id = put_typed(
        &transaction,
        "ansi.effect_event",
        "ansi.effect_event.v1",
        event,
        Vec::new(),
    )?;
    transaction.commit().map_err(session_store_error)?;
    Ok(id)
}

pub(crate) fn list_sessions(
    path: &Path,
    workspace_root: &Path,
) -> Result<Vec<SessionSummary>, ReplBackendError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let namespace = SessionNamespace::new(workspace_root);
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let root = load_root(&store, root)?;
    let event_ids = store
        .index(&namespace.event_index)
        .map_err(session_store_error)?;
    let heads = load_heads(&store, &namespace)?;
    let metadata = load_metadata(&store, &namespace)?.entries;
    build_session_summaries(&store, &namespace, &root, &event_ids, &heads, &metadata)
}

pub(crate) fn inspect_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
) -> Result<SessionSnapshot, ReplBackendError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let (store, log) = ContentSessionStore::open_named(path, workspace_root, session)?;
    let summaries = store.summaries(&log)?;
    let Some(summary) = summaries.into_iter().find(|summary| summary.id == session) else {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    };
    let checkpoints = store.checkpoints(session)?;
    Ok(SessionSnapshot {
        summary,
        log,
        checkpoints,
    })
}

pub(crate) fn verify_store(path: &Path) -> Result<StoreVerificationReport, ReplBackendError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session store {} does not exist",
            path.display()
        )));
    }
    let store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let content = store.verify().map_err(session_store_error)?;
    let roots = store.settings(".root").map_err(session_store_error)?;
    let mut workspaces = Vec::new();
    for (_setting, root) in &roots {
        let root = root.parse().map_err(session_store_error)?;
        let root = get_typed::<serde_json::Value>(&store, &root, ROOT_KIND, ROOT_SCHEMA)?;
        let Some(workspace) = root
            .get("workspace_root")
            .and_then(serde_json::Value::as_str)
        else {
            return Err(session_error("session root has no workspace path"));
        };
        workspaces.push(PathBuf::from(workspace));
    }
    drop(store);

    let mut sessions = 0_usize;
    for workspace in &workspaces {
        let (store, log) = ContentSessionStore::open(path, workspace)?;
        log.validate()?;
        sessions = sessions.saturating_add(store.heads.len());
        for entry in &log.events {
            for event in &entry.agent_events {
                let SessionEvent::ModelInvocationPrepared(invocation) = event else {
                    continue;
                };
                if !invocation.request.has_valid_payload_hash() {
                    return Err(session_error(format!(
                        "invocation {} has an invalid provider payload hash",
                        invocation.id().as_str()
                    )));
                }
            }
        }
    }
    Ok(StoreVerificationReport {
        objects: content.objects,
        derivations: content.derivations,
        refs: content.refs,
        index_entries: content.index_entries,
        workspaces: workspaces.len(),
        sessions,
    })
}

pub(crate) fn rebuild_store(path: &Path) -> Result<StoreRebuildReport, ReplBackendError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session store {} does not exist",
            path.display()
        )));
    }
    let mut store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let roots = store.settings(".root").map_err(session_store_error)?;
    let mut rebuilt = Vec::new();
    for (setting, root) in roots {
        let root = root.parse().map_err(session_store_error)?;
        let value = get_typed::<serde_json::Value>(&store, &root, ROOT_KIND, ROOT_SCHEMA)?;
        let Some(workspace) = value
            .get("workspace_root")
            .and_then(serde_json::Value::as_str)
        else {
            return Err(session_error("session root has no workspace path"));
        };
        let namespace = SessionNamespace::new(Path::new(workspace));
        if namespace.root_setting != setting {
            return Err(session_error(format!(
                "workspace root setting {setting} does not match its stored path"
            )));
        }
        let heads = load_heads(&store, &namespace)?;
        let ids = rebuild_event_index(&store, &heads)?;
        rebuilt.push((namespace.event_index, ids));
    }
    let transaction = store.transaction().map_err(session_store_error)?;
    let mut entries = 0_usize;
    for (namespace, ids) in &rebuilt {
        transaction
            .replace_index(namespace, ids)
            .map_err(session_store_error)?;
        entries = entries.saturating_add(ids.len());
    }
    transaction.commit().map_err(session_store_error)?;
    Ok(StoreRebuildReport {
        workspaces: rebuilt.len(),
        index_entries: entries,
    })
}

fn rebuild_event_index(
    store: &ContentStore,
    heads: &BTreeMap<String, ObjectId>,
) -> Result<Vec<ObjectId>, ReplBackendError> {
    let mut events = BTreeMap::new();
    let mut pending = Vec::new();
    for head in heads.values() {
        pending.push(head.clone());
    }
    while let Some(id) = pending.pop() {
        if events.contains_key(&id) {
            continue;
        }
        let manifest = get_typed::<EventManifest>(store, &id, EVENT_KIND, EVENT_SCHEMA)?;
        if let Some(parent) = &manifest.parent {
            pending.push(parent.clone());
        }
        events.insert(id, manifest.parent);
    }

    let mut ordered = Vec::new();
    while !events.is_empty() {
        let mut ready = Vec::new();
        for (id, parent) in &events {
            let ready_parent = match parent {
                Some(parent) => ordered.contains(parent),
                None => true,
            };
            if ready_parent {
                ready.push(id.clone());
            }
        }
        if ready.is_empty() {
            return Err(session_error("session event graph contains a cycle"));
        }
        for id in ready {
            events.remove(&id);
            ordered.push(id);
        }
    }
    Ok(ordered)
}

pub(crate) fn rename_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
    name: &str,
) -> Result<(), ReplBackendError> {
    validate_session_name(name)?;
    if !path.exists() {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let mut store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let namespace = SessionNamespace::new(workspace_root);
    let heads = load_heads(&store, &namespace)?;
    if !heads.contains_key(session) {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let metadata_catalog = load_metadata(&store, &namespace)?;
    let mut metadata = metadata_catalog.entries;
    let metadata_heads = metadata_catalog.heads;
    ensure_unique_session_name(&metadata, name, Some(session))?;
    let now = Utc::now().timestamp_millis();
    let metadata = metadata
        .entry(session.to_owned())
        .or_insert(SessionMetadata {
            session_id: session.to_owned(),
            name: None,
            preview: None,
            created_at_millis: now,
            updated_at_millis: now,
        });
    metadata.name = Some(name.to_owned());
    let transaction = store.transaction().map_err(session_store_error)?;
    let metadata_id = put_typed(
        &transaction,
        METADATA_KIND,
        METADATA_SCHEMA,
        metadata,
        Vec::new(),
    )?;
    let expected = metadata_heads.get(session);
    transaction
        .move_ref(
            &format!("{}{session}", namespace.metadata_prefix),
            expected,
            &metadata_id,
        )
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)
}

pub(crate) fn delete_session(
    path: &Path,
    workspace_root: &Path,
    session: &str,
) -> Result<SessionDeletion, ReplBackendError> {
    if !path.exists() {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    }
    let mut store = ContentStore::open(path).map_err(session_store_error)?;
    validate_store_version(&store)?;
    let namespace = SessionNamespace::new(workspace_root);
    let mut heads = load_heads(&store, &namespace)?;
    let Some(head) = heads.remove(session) else {
        return Err(session_error(format!(
            "session {session} does not exist in this workspace"
        )));
    };
    let checkpoint_prefix = format!("{}{session}/", namespace.checkpoint_prefix);
    let checkpoints = store
        .refs(&checkpoint_prefix)
        .map_err(session_store_error)?;
    if !checkpoints.is_empty() {
        return Err(session_error(format!(
            "session {session} has runtime checkpoints and cannot be deleted"
        )));
    }
    let metadata_catalog = load_metadata(&store, &namespace)?;
    let metadata = metadata_catalog.entries.get(session);
    let name = metadata.and_then(|metadata| metadata.name.clone());
    let event_ids = store
        .index(&namespace.event_index)
        .map_err(session_store_error)?;
    let root = store
        .setting(&namespace.root_setting)
        .map_err(session_store_error)?;
    let Some(root) = root else {
        return Err(session_error("session workspace root is missing"));
    };
    let root = load_root(&store, root)?;
    let last_event = if head == root {
        None
    } else {
        let event = event_id_for_object(&event_ids, &head)?;
        session_event_position(event)
    };
    let reachable = rebuild_event_index(&store, &heads)?;
    let mut expected_heads = heads.clone();
    expected_heads.insert(session.to_owned(), head.clone());
    let transaction = store.transaction().map_err(session_store_error)?;
    let actual_refs = transaction
        .refs(&namespace.branch_prefix)
        .map_err(session_store_error)?;
    let mut actual_heads = BTreeMap::new();
    for (name, id) in actual_refs {
        let Some(name) = name.strip_prefix(&namespace.branch_prefix) else {
            return Err(session_error("session ref has an invalid namespace"));
        };
        actual_heads.insert(name.to_owned(), id);
    }
    if actual_heads != expected_heads {
        return Err(session_error(
            "session catalog changed while deletion was being prepared",
        ));
    }
    let current_checkpoints = transaction
        .refs(&checkpoint_prefix)
        .map_err(session_store_error)?;
    if !current_checkpoints.is_empty() {
        return Err(session_error(format!(
            "session {session} has runtime checkpoints and cannot be deleted"
        )));
    }
    transaction
        .delete_ref(&format!("{}{session}", namespace.branch_prefix), &head)
        .map_err(session_store_error)?;
    if let Some(metadata_head) = metadata_catalog.heads.get(session) {
        transaction
            .delete_ref(
                &format!("{}{session}", namespace.metadata_prefix),
                metadata_head,
            )
            .map_err(session_store_error)?;
    }
    transaction
        .delete_setting(&namespace.active_branch_setting, session)
        .map_err(session_store_error)?;
    transaction
        .replace_index(&namespace.event_index, &reachable)
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(SessionDeletion {
        id: session.to_owned(),
        name,
        last_event,
    })
}

pub(crate) fn validate_session_name(name: &str) -> Result<(), ReplBackendError> {
    if name.trim().is_empty() {
        return Err(session_error("session name cannot be empty"));
    }
    if name.chars().count() > 64 {
        return Err(session_error("session name cannot exceed 64 characters"));
    }
    for character in name.chars() {
        if character.is_control() {
            return Err(session_error(
                "session name cannot contain control characters",
            ));
        }
    }
    Ok(())
}

pub(crate) fn resolve_session<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, ReplBackendError> {
    for summary in summaries {
        if summary.id == query {
            return Ok(summary);
        }
    }
    let mut candidates = Vec::new();
    for summary in summaries {
        let name_matches = match &summary.name {
            Some(name) => name.eq_ignore_ascii_case(query),
            None => false,
        };
        let id = summary.id.strip_prefix("session-").unwrap_or(&summary.id);
        let id_matches = summary.id.starts_with(query) || id.starts_with(query);
        if name_matches || id_matches {
            candidates.push(summary);
        }
    }
    match candidates.as_slice() {
        [summary] => Ok(*summary),
        [] => Err(session_error(format!(
            "session {query} does not exist in this workspace"
        ))),
        [_first, _second, ..] => Err(session_error(format!(
            "session selector {query} is ambiguous"
        ))),
    }
}

pub(crate) fn short_session_id(id: &str) -> String {
    let id = id.strip_prefix("session-").unwrap_or(id);
    let mut short = String::new();
    let mut count = 0_usize;
    for character in id.chars() {
        if count == 6 {
            break;
        }
        short.push(character);
        count = count.saturating_add(1);
    }
    short
}

fn load_heads(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<BTreeMap<String, ObjectId>, ReplBackendError> {
    let refs = store
        .refs(&namespace.branch_prefix)
        .map_err(session_store_error)?;
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(name) = name.strip_prefix(&namespace.branch_prefix) else {
            return Err(session_error("session ref has an invalid namespace"));
        };
        heads.insert(name.to_owned(), id);
    }
    Ok(heads)
}

fn validate_store_version(store: &ContentStore) -> Result<(), ReplBackendError> {
    let version = store.setting(FORMAT_SETTING).map_err(session_store_error)?;
    match version.as_deref() {
        None | Some(FORMAT_VERSION) => Ok(()),
        Some(version) => Err(session_error(format!(
            "unsupported SQLite session-store version {version}; expected {FORMAT_VERSION}"
        ))),
    }
}

fn load_metadata(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<SessionMetadataCatalog, ReplBackendError> {
    let refs = store
        .refs(&namespace.metadata_prefix)
        .map_err(session_store_error)?;
    let mut metadata = BTreeMap::new();
    let mut heads = BTreeMap::new();
    for (name, id) in refs {
        let Some(session) = name.strip_prefix(&namespace.metadata_prefix) else {
            return Err(session_error(
                "session metadata ref has an invalid namespace",
            ));
        };
        let manifest = get_typed::<SessionMetadata>(store, &id, METADATA_KIND, METADATA_SCHEMA)?;
        if manifest.session_id != session {
            return Err(session_error(format!(
                "session metadata {id} belongs to {}, expected {session}",
                manifest.session_id
            )));
        }
        metadata.insert(session.to_owned(), manifest);
        heads.insert(session.to_owned(), id);
    }
    Ok(SessionMetadataCatalog {
        entries: metadata,
        heads,
    })
}

fn ensure_unique_session_name(
    metadata: &BTreeMap<String, SessionMetadata>,
    name: &str,
    current_session: Option<&str>,
) -> Result<(), ReplBackendError> {
    validate_session_name(name)?;
    for (session, metadata) in metadata {
        if Some(session.as_str()) == current_session {
            continue;
        }
        let Some(existing) = metadata.name.as_deref() else {
            continue;
        };
        if existing.eq_ignore_ascii_case(name) {
            return Err(session_error(format!(
                "session name {name} is already used by {session}"
            )));
        }
    }
    Ok(())
}

fn update_session_metadata(
    metadata: &mut BTreeMap<String, SessionMetadata>,
    session: &str,
    events: &[ReplLogEntry],
) {
    let now = Utc::now().timestamp_millis();
    let metadata = metadata
        .entry(session.to_owned())
        .or_insert(SessionMetadata {
            session_id: session.to_owned(),
            name: None,
            preview: None,
            created_at_millis: now,
            updated_at_millis: now,
        });
    metadata.updated_at_millis = now;
    if metadata.preview.is_some() {
        return;
    }
    for event in events {
        let preview = session_preview(&event.input);
        if preview.is_some() {
            metadata.preview = preview;
            return;
        }
    }
}

fn build_session_summaries(
    store: &ContentStore,
    namespace: &SessionNamespace,
    root: &ObjectId,
    event_ids: &[ObjectId],
    heads: &BTreeMap<String, ObjectId>,
    metadata: &BTreeMap<String, SessionMetadata>,
) -> Result<Vec<SessionSummary>, ReplBackendError> {
    let mut summaries = Vec::new();
    for (id, head) in heads {
        let last_event = if head == root {
            None
        } else {
            let event = event_id_for_object(event_ids, head)?;
            session_event_position(event)
        };
        let metadata = metadata.get(id);
        let (name, preview, created_at_millis, updated_at_millis) =
            session_metadata_fields(metadata);
        let preview = match preview {
            Some(preview) => Some(preview),
            None => load_event_preview(store, root, head)?,
        };
        summaries.push(SessionSummary {
            id: id.clone(),
            name,
            preview,
            updated_at_millis,
            last_event,
            created_at_millis,
            checkpoint_count: store
                .refs(&format!("{}{id}/", namespace.checkpoint_prefix))
                .map_err(session_store_error)?
                .len(),
        });
    }
    sort_session_summaries(&mut summaries);
    Ok(summaries)
}

fn sort_session_summaries(summaries: &mut [SessionSummary]) {
    summaries.sort_by(|left, right| {
        let ordering = right
            .updated_at_millis
            .unwrap_or_default()
            .cmp(&left.updated_at_millis.unwrap_or_default());
        if ordering != Ordering::Equal {
            return ordering;
        }
        let ordering = right
            .last_event
            .unwrap_or_default()
            .cmp(&left.last_event.unwrap_or_default());
        if ordering != Ordering::Equal {
            return ordering;
        }
        left.id.cmp(&right.id)
    });
}

fn session_metadata_fields(
    metadata: Option<&SessionMetadata>,
) -> (Option<String>, Option<String>, Option<i64>, Option<i64>) {
    match metadata {
        Some(metadata) => (
            metadata.name.clone(),
            metadata.preview.clone(),
            Some(metadata.created_at_millis),
            Some(metadata.updated_at_millis),
        ),
        None => (None, None, None, None),
    }
}

fn load_event_preview(
    store: &ContentStore,
    root: &ObjectId,
    head: &ObjectId,
) -> Result<Option<String>, ReplBackendError> {
    if head == root {
        return Ok(None);
    }
    let event = get_typed::<EventManifest>(store, head, EVENT_KIND, EVENT_SCHEMA)?;
    let input = get_typed::<SessionInput>(
        store,
        &event.input,
        "ansi.session_input",
        "ansi.session_input.v1",
    )?;
    Ok(session_preview(&input))
}

fn session_preview(input: &SessionInput) -> Option<String> {
    let text = match input {
        SessionInput::Text(text) => text,
        SessionInput::Shell(_) | SessionInput::Diff | SessionInput::Recovery => return None,
    };
    let mut normalized = String::new();
    let mut separated = false;
    for character in text.chars() {
        if character.is_whitespace() {
            separated = !normalized.is_empty();
            continue;
        }
        if separated {
            normalized.push(' ');
            separated = false;
        }
        normalized.push(character);
    }
    let text = normalized;
    if text.is_empty() {
        return None;
    }
    let mut preview = String::new();
    let mut count = 0_usize;
    for character in text.chars() {
        if count == 80 {
            preview.push('…');
            break;
        }
        preview.push(character);
        count = count.saturating_add(1);
    }
    Some(preview)
}

fn session_event_position(event: SessionEventId) -> Option<usize> {
    usize::try_from(event.0).ok()
}

fn initialize_scope(
    store: &mut ContentStore,
    namespace: &SessionNamespace,
) -> Result<ObjectId, ReplBackendError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let root = put_typed(
        &transaction,
        ROOT_KIND,
        ROOT_SCHEMA,
        &json!({
            "version": 3,
            "workspace_root": namespace.workspace_root,
        }),
        Vec::new(),
    )?;
    transaction
        .set_setting(FORMAT_SETTING, FORMAT_VERSION)
        .map_err(session_store_error)?;
    transaction
        .set_setting(&namespace.root_setting, root.as_str())
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(root)
}

fn load_root(store: &ContentStore, root: String) -> Result<ObjectId, ReplBackendError> {
    let root = root.parse().map_err(session_store_error)?;
    let _: serde_json::Value = get_typed(store, &root, ROOT_KIND, ROOT_SCHEMA)?;
    Ok(root)
}

fn load_events(
    store: &ContentStore,
    ids: &[ObjectId],
    load: SessionLoad,
) -> Result<(Vec<ReplLogEntry>, Vec<Vec<ObjectId>>), ReplBackendError> {
    match load {
        SessionLoad::Full => {}
        SessionLoad::Catalog => return load_event_catalog(ids),
    }
    let mut events = Vec::new();
    let mut conversations = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        let Some(object) = store.get_object(id).map_err(session_store_error)? else {
            return Err(session_error(format!("object {id} is missing")));
        };
        if object.kind() != EVENT_KIND {
            return Err(session_error(format!(
                "object {id} has kind {}, expected {EVENT_KIND}",
                object.kind()
            )));
        }
        if object.schema() != EVENT_SCHEMA {
            return Err(session_error(format!(
                "object {id} has schema {}, expected {EVENT_SCHEMA}",
                object.schema()
            )));
        }
        let manifest = object
            .decode_cbor::<EventManifest>()
            .map_err(session_store_error)?;
        let (agent_events, messages) = get_journal_events(store, &manifest.journal)?;
        let parent_object = manifest.parent;
        let turn = manifest.turn;
        let input_id = manifest.input;
        let output_ids = manifest.output;
        let parent = match &parent_object {
            Some(parent) => Some(event_id_for_object(&ids[..index], parent)?),
            None => None,
        };
        let input = get_typed::<SessionInput>(
            store,
            &input_id,
            "ansi.session_input",
            "ansi.session_input.v1",
        )?;
        let mut output = Vec::new();
        for output_id in &output_ids {
            output.push(get_typed::<ReplOutput>(
                store,
                output_id,
                "ansi.repl_output",
                "ansi.repl_output.v1",
            )?);
        }
        let mut conversation = parent_conversation(parent, &conversations)?;
        conversation.extend(messages);
        let event_number = u64::try_from(index.saturating_add(1))
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        events.push(ReplLogEntry {
            id: SessionEventId(event_number),
            parent,
            turn,
            input,
            output,
            agent_events,
        });
        conversations.push(conversation);
    }
    Ok((events, conversations))
}

fn load_event_catalog(
    ids: &[ObjectId],
) -> Result<(Vec<ReplLogEntry>, Vec<Vec<ObjectId>>), ReplBackendError> {
    let mut conversations = Vec::new();
    for _id in ids {
        conversations.push(Vec::new());
    }
    Ok((Vec::new(), conversations))
}

fn parent_object_id(
    parent: Option<SessionEventId>,
    ids: &[ObjectId],
    root: &ObjectId,
) -> Result<ObjectId, ReplBackendError> {
    let Some(parent) = parent else {
        return Ok(root.clone());
    };
    let index = usize::try_from(parent.0)
        .ok()
        .and_then(|value| value.checked_sub(1));
    let Some(index) = index else {
        return Err(session_error("session parent identifier is invalid"));
    };
    let Some(id) = ids.get(index) else {
        return Err(session_error("session parent object is missing"));
    };
    Ok(id.clone())
}

fn parent_conversation(
    parent: Option<SessionEventId>,
    conversations: &[Vec<ObjectId>],
) -> Result<Vec<ObjectId>, ReplBackendError> {
    let Some(parent) = parent else {
        return Ok(Vec::new());
    };
    let index = usize::try_from(parent.0)
        .ok()
        .and_then(|value| value.checked_sub(1));
    let Some(index) = index else {
        return Err(session_error("session parent identifier is invalid"));
    };
    let Some(conversation) = conversations.get(index) else {
        return Err(session_error("session parent conversation is missing"));
    };
    Ok(conversation.clone())
}

fn event_id_for_object(
    ids: &[ObjectId],
    target: &ObjectId,
) -> Result<SessionEventId, ReplBackendError> {
    for (index, id) in ids.iter().enumerate() {
        if id == target {
            let id = u64::try_from(index.saturating_add(1))
                .map_err(|error| session_error(format!("too many session events: {error}")))?;
            return Ok(SessionEventId(id));
        }
    }
    Err(session_error(format!(
        "session ref points at unknown event {target}"
    )))
}

fn put_journal_event(
    transaction: &StoreTransaction<'_>,
    event: &SessionEvent,
) -> Result<JournalEventArtifacts, ReplBackendError> {
    let (manifest, links, message, turn, invocation) = match event {
        SessionEvent::ModelInvocationPrepared(invocation) => {
            let id = put_model_invocation(transaction, invocation)?;
            (
                JournalEventManifest::ModelInvocationPrepared(id.clone()),
                vec![id.clone()],
                None,
                None,
                Some((invocation.id().clone(), id.clone())),
            )
        }
        SessionEvent::ModelInvocationFailed(failure) => {
            let id = put_typed(
                transaction,
                "ansi.model_invocation_failure",
                "ansi.model_invocation_failure.v1",
                failure,
                Vec::new(),
            )?;
            (
                JournalEventManifest::ModelInvocationFailed(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::EffectRecorded(event) => {
            let id = put_typed(
                transaction,
                "ansi.effect_event",
                "ansi.effect_event.v1",
                event,
                Vec::new(),
            )?;
            (
                JournalEventManifest::EffectRecorded(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::ContextTransformed(transform) => {
            let id = put_context_transform(transaction, transform)?;
            (
                JournalEventManifest::ContextTransformed(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::MessageAppended(message) => {
            let id = put_typed(
                transaction,
                "ansi.conversation_message",
                "ansi.conversation_message.v1",
                message,
                Vec::new(),
            )?;
            (
                JournalEventManifest::MessageAppended(id.clone()),
                vec![id.clone()],
                Some(id),
                None,
                None,
            )
        }
        SessionEvent::KnowledgeObserved(observation) => {
            let id = put_typed(
                transaction,
                "ansi.observation",
                "ansi.observation.v1",
                observation,
                Vec::new(),
            )?;
            (
                JournalEventManifest::KnowledgeObserved(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::TraceAppended(trace) => {
            let id = put_typed(
                transaction,
                "ansi.coding_trace_event",
                "ansi.coding_trace_event.v1",
                trace,
                Vec::new(),
            )?;
            (
                JournalEventManifest::TraceAppended(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::TurnRecorded(trace) => {
            let artifacts = put_turn(transaction, trace)?;
            (
                JournalEventManifest::TurnRecorded(artifacts.id.clone()),
                vec![artifacts.id.clone()],
                None,
                Some(artifacts),
                None,
            )
        }
        SessionEvent::UserActionRecorded(action) => {
            let ids = put_user_actions(transaction, std::slice::from_ref(action))?;
            let Some(id) = ids.into_iter().next() else {
                return Err(session_error("user-action event produced no object"));
            };
            (
                JournalEventManifest::UserActionRecorded(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::SkillCatalogObserved(catalog) => {
            let id = put_typed(
                transaction,
                "ansi.skill_catalog",
                "ansi.skill_catalog.v1",
                catalog,
                Vec::new(),
            )?;
            (
                JournalEventManifest::SkillCatalogObserved(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::SkillActivated(activation) => {
            let id = put_typed(
                transaction,
                "ansi.skill_activation",
                "ansi.skill_activation.v1",
                activation,
                Vec::new(),
            )?;
            (
                JournalEventManifest::SkillActivated(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::SkillResourceRead(resource) => {
            let id = put_typed(
                transaction,
                "ansi.skill_resource_read",
                "ansi.skill_resource_read.v1",
                resource,
                Vec::new(),
            )?;
            (
                JournalEventManifest::SkillResourceRead(id.clone()),
                vec![id],
                None,
                None,
                None,
            )
        }
        SessionEvent::TurnStarted(turn) => (
            JournalEventManifest::TurnStarted(*turn),
            Vec::new(),
            None,
            None,
            None,
        ),
        SessionEvent::StateChanged(state) => (
            JournalEventManifest::StateChanged(*state),
            Vec::new(),
            None,
            None,
            None,
        ),
    };
    let id = put_typed(
        transaction,
        JOURNAL_EVENT_KIND,
        JOURNAL_EVENT_SCHEMA,
        &manifest,
        links,
    )?;
    Ok(JournalEventArtifacts {
        id,
        message,
        turn,
        invocation,
    })
}

fn get_journal_events(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<(Vec<SessionEvent>, Vec<ObjectId>), ReplBackendError> {
    let mut events = Vec::new();
    let mut messages = Vec::new();
    for id in ids {
        let manifest =
            get_typed::<JournalEventManifest>(store, id, JOURNAL_EVENT_KIND, JOURNAL_EVENT_SCHEMA)?;
        let event = match manifest {
            JournalEventManifest::ModelInvocationPrepared(invocation) => {
                SessionEvent::ModelInvocationPrepared(get_model_invocation(store, &invocation)?)
            }
            JournalEventManifest::ModelInvocationFailed(failure) => {
                SessionEvent::ModelInvocationFailed(get_typed(
                    store,
                    &failure,
                    "ansi.model_invocation_failure",
                    "ansi.model_invocation_failure.v1",
                )?)
            }
            JournalEventManifest::EffectRecorded(event) => SessionEvent::EffectRecorded(get_typed(
                store,
                &event,
                "ansi.effect_event",
                "ansi.effect_event.v1",
            )?),
            JournalEventManifest::ContextTransformed(transform) => {
                SessionEvent::ContextTransformed(get_typed(
                    store,
                    &transform,
                    "ansi.context_transform",
                    "ansi.context_transform.v1",
                )?)
            }
            JournalEventManifest::MessageAppended(message) => {
                let value = get_typed(
                    store,
                    &message,
                    "ansi.conversation_message",
                    "ansi.conversation_message.v1",
                )?;
                messages.push(message);
                SessionEvent::MessageAppended(value)
            }
            JournalEventManifest::KnowledgeObserved(observation) => {
                SessionEvent::KnowledgeObserved(get_typed(
                    store,
                    &observation,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?)
            }
            JournalEventManifest::TraceAppended(trace) => SessionEvent::TraceAppended(get_typed(
                store,
                &trace,
                "ansi.coding_trace_event",
                "ansi.coding_trace_event.v1",
            )?),
            JournalEventManifest::TurnRecorded(turn) => {
                SessionEvent::TurnRecorded(get_turn(store, &turn)?)
            }
            JournalEventManifest::UserActionRecorded(action) => {
                let mut actions = get_user_actions(store, std::slice::from_ref(&action))?;
                let Some(action) = actions.pop() else {
                    return Err(session_error("user-action event has no value"));
                };
                SessionEvent::UserActionRecorded(action)
            }
            JournalEventManifest::SkillCatalogObserved(catalog) => {
                SessionEvent::SkillCatalogObserved(get_typed(
                    store,
                    &catalog,
                    "ansi.skill_catalog",
                    "ansi.skill_catalog.v1",
                )?)
            }
            JournalEventManifest::SkillActivated(activation) => {
                SessionEvent::SkillActivated(get_typed(
                    store,
                    &activation,
                    "ansi.skill_activation",
                    "ansi.skill_activation.v1",
                )?)
            }
            JournalEventManifest::SkillResourceRead(resource) => {
                SessionEvent::SkillResourceRead(get_typed(
                    store,
                    &resource,
                    "ansi.skill_resource_read",
                    "ansi.skill_resource_read.v1",
                )?)
            }
            JournalEventManifest::TurnStarted(turn) => SessionEvent::TurnStarted(turn),
            JournalEventManifest::StateChanged(state) => SessionEvent::StateChanged(state),
        };
        events.push(event);
    }
    Ok((events, messages))
}

fn put_model_invocation(
    transaction: &StoreTransaction<'_>,
    invocation: &ModelInvocation,
) -> Result<ObjectId, ReplBackendError> {
    let action_domain = put_typed(
        transaction,
        "ansi.action_domain",
        "ansi.action_domain.v1",
        &invocation.action_domain,
        Vec::new(),
    )?;
    let surface = put_values(
        transaction,
        &invocation.surface,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let payload = put_typed(
        transaction,
        "ansi.provider_request_payload",
        "ansi.provider_request_payload.v1",
        invocation.request.payload(),
        Vec::new(),
    )?;
    let system = put_typed(
        transaction,
        "ansi.system_prompt",
        "ansi.system_prompt.v1",
        &invocation.request.system_prompt(),
        Vec::new(),
    )?;
    let conversation = put_conversation_prefix(transaction, invocation.request.conversation())?;
    let options = put_typed(
        transaction,
        "ansi.model_request_options",
        "ansi.model_request_options.v1",
        invocation.request.metadata().options(),
        Vec::new(),
    )?;
    let request_surface = put_values(
        transaction,
        invocation.request.tools(),
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let mut request_links = vec![system, conversation, options, payload];
    request_links.extend(request_surface);
    let request = put_typed(
        transaction,
        "ansi.provider_request",
        "ansi.provider_request.v1",
        &invocation.request,
        request_links,
    )?;
    let mut links = vec![action_domain, request];
    links.extend(surface);
    put_typed(
        transaction,
        "ansi.model_invocation",
        "ansi.model_invocation.v1",
        invocation,
        links,
    )
}

fn put_context_transform(
    transaction: &StoreTransaction<'_>,
    transform: &ContextTransform,
) -> Result<ObjectId, ReplBackendError> {
    let source = put_conversation_prefix(transaction, transform.source())?;
    let replacement = put_conversation_prefix(transaction, transform.replacement())?;
    put_typed(
        transaction,
        "ansi.context_transform",
        "ansi.context_transform.v1",
        transform,
        vec![source, replacement],
    )
}

fn put_conversation_prefix(
    transaction: &StoreTransaction<'_>,
    conversation: &crate::provider::conversation::Conversation,
) -> Result<ObjectId, ReplBackendError> {
    let messages = put_values(
        transaction,
        conversation.messages(),
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    put_typed(
        transaction,
        "ansi.conversation_prefix",
        "ansi.conversation_prefix.v1",
        &conversation.cursor(),
        messages,
    )
}

fn get_model_invocation(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ModelInvocation, ReplBackendError> {
    get_typed(
        store,
        id,
        "ansi.model_invocation",
        "ansi.model_invocation.v1",
    )
}

fn put_turn(
    transaction: &StoreTransaction<'_>,
    trace: &TurnTrace,
) -> Result<TurnArtifacts, ReplBackendError> {
    let action_domain = put_typed(
        transaction,
        "ansi.action_domain",
        "ansi.action_domain.v1",
        &trace.action_domain,
        Vec::new(),
    )?;
    let surface = put_values(
        transaction,
        &trace.surface,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let actions = put_values(transaction, &trace.actions, "ansi.action", "ansi.action.v1")?;
    let observations = put_values(
        transaction,
        &trace.observations,
        "ansi.observation",
        "ansi.observation.v1",
    )?;
    let mut executions = Vec::new();
    let mut execution_ids = Vec::new();
    for execution in &trace.executions {
        let action = put_typed(
            transaction,
            "ansi.action",
            "ansi.action.v1",
            &execution.action,
            Vec::new(),
        )?;
        let execution_observations = put_values(
            transaction,
            &execution.observations,
            "ansi.observation",
            "ansi.observation.v1",
        )?;
        let manifest = ExecutionManifest {
            tool_call_id: execution.tool_call_id.clone(),
            action: action.clone(),
            observations: execution_observations.clone(),
        };
        let mut execution_links = vec![action.clone()];
        execution_links.extend(execution_observations.iter().cloned());
        execution_ids.push(put_typed(
            transaction,
            "ansi.action_execution",
            "ansi.action_execution.v1",
            &manifest,
            execution_links,
        )?);
        executions.push(ExecutionArtifacts {
            tool_call_id: execution.tool_call_id.clone(),
            action,
            observations: execution_observations,
        });
    }
    let manifest = TurnManifest {
        turn: trace.turn,
        invocation_id: trace.invocation_id.clone(),
        conversation: trace.conversation.clone(),
        workspace_revision: trace.workspace_revision.clone(),
        action_domain: action_domain.clone(),
        surface: surface.clone(),
        schema_mode: trace.schema_mode,
        request_metadata: trace.request_metadata.clone(),
        assistant_message_index: trace.assistant_message_index,
        actions: actions.clone(),
        observations: observations.clone(),
        executions: execution_ids.clone(),
        usage: trace.usage.clone(),
        timing: trace.timing.clone(),
    };
    let mut links = vec![action_domain.clone()];
    links.extend(surface.iter().cloned());
    links.extend(actions.iter().cloned());
    links.extend(observations.iter().cloned());
    links.extend(execution_ids);
    let id = put_typed(
        transaction,
        "ansi.turn_trace",
        "ansi.turn_trace.v1",
        &manifest,
        links,
    )?;
    Ok(TurnArtifacts {
        trace: trace.clone(),
        id,
        action_domain,
        executions,
    })
}

fn get_turn(store: &ContentStore, id: &ObjectId) -> Result<TurnTrace, ReplBackendError> {
    let manifest = get_typed::<TurnManifest>(store, id, "ansi.turn_trace", "ansi.turn_trace.v1")?;
    let action_domain = get_action_domain(store, &manifest.action_domain)?;
    let surface = get_values::<ModelToolDefinition>(
        store,
        &manifest.surface,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let actions = get_values(store, &manifest.actions, "ansi.action", "ansi.action.v1")?;
    let observations = get_values(
        store,
        &manifest.observations,
        "ansi.observation",
        "ansi.observation.v1",
    )?;
    let mut executions = Vec::new();
    for execution in &manifest.executions {
        let execution = get_typed::<ExecutionManifest>(
            store,
            execution,
            "ansi.action_execution",
            "ansi.action_execution.v1",
        )?;
        executions.push(crate::runtime::trajectory::ActionExecutionTrace {
            tool_call_id: execution.tool_call_id,
            action: get_typed(store, &execution.action, "ansi.action", "ansi.action.v1")?,
            observations: get_values(
                store,
                &execution.observations,
                "ansi.observation",
                "ansi.observation.v1",
            )?,
        });
    }
    Ok(TurnTrace {
        turn: manifest.turn,
        invocation_id: manifest.invocation_id,
        conversation: manifest.conversation,
        workspace_revision: manifest.workspace_revision,
        action_domain,
        surface,
        schema_mode: manifest.schema_mode,
        request_metadata: manifest.request_metadata,
        assistant_message_index: manifest.assistant_message_index,
        actions,
        observations,
        executions,
        usage: manifest.usage,
        timing: manifest.timing,
    })
}

fn put_user_actions(
    transaction: &StoreTransaction<'_>,
    actions: &[UserActionTrace],
) -> Result<Vec<ObjectId>, ReplBackendError> {
    let mut ids = Vec::new();
    for action in actions {
        let (manifest, mut links) = match action {
            UserActionTrace::Semantic {
                action,
                observations,
                context_message_index,
            } => {
                let action = put_typed(
                    transaction,
                    "ansi.action",
                    "ansi.action.v1",
                    action,
                    Vec::new(),
                )?;
                let observations = put_values(
                    transaction,
                    observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?;
                let mut links = vec![action.clone()];
                links.extend(observations.iter().cloned());
                (
                    UserActionManifest::Semantic {
                        action,
                        observations,
                        context_message_index: *context_message_index,
                    },
                    links,
                )
            }
            UserActionTrace::UserShell {
                invocation,
                shell,
                exit_code,
                observations,
            } => {
                let observations = put_values(
                    transaction,
                    observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?;
                (
                    UserActionManifest::UserShell {
                        invocation: invocation.clone(),
                        shell: shell.clone(),
                        exit_code: *exit_code,
                        observations: observations.clone(),
                    },
                    observations,
                )
            }
        };
        ids.push(put_typed(
            transaction,
            "ansi.user_action_trace",
            "ansi.user_action_trace.v1",
            &manifest,
            std::mem::take(&mut links),
        )?);
    }
    Ok(ids)
}

fn get_user_actions(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<Vec<UserActionTrace>, ReplBackendError> {
    let mut actions = Vec::new();
    for id in ids {
        let manifest = get_typed::<UserActionManifest>(
            store,
            id,
            "ansi.user_action_trace",
            "ansi.user_action_trace.v1",
        )?;
        let action = match manifest {
            UserActionManifest::Semantic {
                action,
                observations,
                context_message_index,
            } => UserActionTrace::Semantic {
                action: get_typed(store, &action, "ansi.action", "ansi.action.v1")?,
                observations: get_values(
                    store,
                    &observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?,
                context_message_index,
            },
            UserActionManifest::UserShell {
                invocation,
                shell,
                exit_code,
                observations,
            } => UserActionTrace::UserShell {
                invocation,
                shell,
                exit_code,
                observations: get_values(
                    store,
                    &observations,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?,
            },
        };
        actions.push(action);
    }
    Ok(actions)
}

fn put_prompt_provenance(
    transaction: &StoreTransaction<'_>,
    conversation: &[ObjectId],
    turn: &TurnArtifacts,
    invocation: &ObjectId,
) -> Result<(), ReplBackendError> {
    let invocation_value = get_typed_from_transaction::<ModelInvocation>(
        transaction,
        invocation,
        "ansi.model_invocation",
        "ansi.model_invocation.v1",
    )?;
    if invocation_value.conversation != turn.trace.conversation {
        return Err(session_error(
            "completed turn conversation does not match its invocation",
        ));
    }
    let system = put_typed(
        transaction,
        "ansi.system_prompt",
        "ansi.system_prompt.v1",
        &invocation_value.request.system_prompt(),
        Vec::new(),
    )?;
    let prefix = put_conversation_prefix(transaction, invocation_value.request.conversation())?;
    let request_tools = invocation_value.request.tools().to_vec();
    let surface_values = put_values(
        transaction,
        &request_tools,
        "ansi.model_tool_definition",
        "ansi.model_tool_definition.v1",
    )?;
    let surface = put_typed(
        transaction,
        "ansi.model_surface",
        "ansi.model_surface.v1",
        &request_tools,
        surface_values,
    )?;
    let options = put_typed(
        transaction,
        "ansi.model_request_options",
        "ansi.model_request_options.v1",
        invocation_value.request.metadata().options(),
        Vec::new(),
    )?;
    let mut inputs = vec![system, prefix, surface, options];
    let skill_basis = put_typed(
        transaction,
        "ansi.skill_invocation_basis",
        "ansi.skill_invocation_basis.v1",
        &json!({
            "catalog_digest": invocation_value.skill_catalog_digest,
            "active_manifest_digests": invocation_value.active_skill_digests,
        }),
        Vec::new(),
    )?;
    inputs.push(skill_basis);
    let prompt = put_typed(
        transaction,
        "ansi.model_request",
        "ansi.model_request.v1",
        &json!({
            "model": invocation_value.request.metadata().model(),
            "provider": invocation_value.request.metadata().provider(),
        }),
        inputs.clone(),
    )?;
    let mut derivation_inputs = inputs.clone();
    derivation_inputs.push(turn.action_domain.clone());
    put_derivation(
        transaction,
        "PromptCompilation:v2",
        prompt.clone(),
        derivation_inputs,
        &json!({
            "schema_mode": turn.trace.schema_mode,
            "turn": turn.trace.turn,
            "workspace_revision": turn.trace.workspace_revision,
        }),
    )?;
    let Some(response) = conversation.get(turn.trace.assistant_message_index) else {
        return Err(session_error("turn response index exceeds session history"));
    };
    put_derivation(
        transaction,
        "ModelResponse:v1",
        response.clone(),
        vec![prompt, invocation.clone()],
        &json!({
            "usage": turn.trace.usage,
            "timing": turn.trace.timing,
        }),
    )?;
    put_tool_provenance(transaction, conversation, turn, response)
}

fn put_tool_provenance(
    transaction: &StoreTransaction<'_>,
    conversation: &[ObjectId],
    turn: &TurnArtifacts,
    response: &ObjectId,
) -> Result<(), ReplBackendError> {
    let response_message = get_typed_from_transaction::<ConversationMessage>(
        transaction,
        response,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    let ConversationMessage::Assistant(assistant) = response_message else {
        return Err(session_error(
            "model response object is not an assistant message",
        ));
    };
    let mut call_ids = BTreeMap::new();
    for (index, call) in assistant.tool_calls().iter().enumerate() {
        let call_id = put_typed(
            transaction,
            "ansi.tool_call",
            "ansi.tool_call.v1",
            call,
            vec![response.clone()],
        )?;
        put_derivation(
            transaction,
            "ToolCallProjection:v1",
            call_id.clone(),
            vec![response.clone()],
            &json!({"position": index}),
        )?;
        call_ids.insert(call.id().to_owned(), call_id.clone());
        let result_index = turn
            .trace
            .assistant_message_index
            .saturating_add(1)
            .saturating_add(index);
        if let Some(result) = conversation.get(result_index) {
            put_derivation(
                transaction,
                "ToolResultProjection:v1",
                result.clone(),
                vec![call_id],
                &json!({"position": index}),
            )?;
        }
    }
    for execution in &turn.executions {
        let Some(call_id) = call_ids.get(&execution.tool_call_id) else {
            return Err(session_error(format!(
                "action execution references unknown tool call {}",
                execution.tool_call_id
            )));
        };
        put_derivation(
            transaction,
            "ToolLowering:v1",
            execution.action.clone(),
            vec![call_id.clone()],
            &json!({"tool_call_id": execution.tool_call_id}),
        )?;
        for observation in &execution.observations {
            put_derivation(
                transaction,
                "WorldObservation:v1",
                observation.clone(),
                vec![execution.action.clone()],
                &json!({
                    "tool_call_id": execution.tool_call_id,
                    "turn": turn.trace.turn,
                }),
            )?;
        }
    }
    Ok(())
}

fn put_values<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    values: &[T],
    kind: &str,
    schema: &str,
) -> Result<Vec<ObjectId>, ReplBackendError> {
    let mut ids = Vec::new();
    for value in values {
        ids.push(put_typed(transaction, kind, schema, value, Vec::new())?);
    }
    Ok(ids)
}

fn get_values<T: DeserializeOwned>(
    store: &ContentStore,
    ids: &[ObjectId],
    kind: &str,
    schema: &str,
) -> Result<Vec<T>, ReplBackendError> {
    let mut values = Vec::new();
    for id in ids {
        values.push(get_typed(store, id, kind, schema)?);
    }
    Ok(values)
}

fn put_typed<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    kind: &str,
    schema: &str,
    value: &T,
    links: Vec<ObjectId>,
) -> Result<ObjectId, ReplBackendError> {
    let object = StoredObject::new_cbor(kind, schema, value, links).map_err(session_store_error)?;
    transaction.put_object(&object).map_err(session_store_error)
}

fn get_typed<T: DeserializeOwned>(
    store: &ContentStore,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, ReplBackendError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    decode_expected(object, id, kind, schema)
}

fn get_action_domain(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ActionDomain, ReplBackendError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    if object.kind() != "ansi.action_domain" {
        return Err(session_error(format!(
            "object {id} has kind {}, expected ansi.action_domain",
            object.kind()
        )));
    }
    if object.schema() != "ansi.action_domain.v1" {
        return Err(session_error(format!(
            "object {id} has schema {}, expected ansi.action_domain.v1",
            object.schema()
        )));
    }
    object.decode_cbor().map_err(session_store_error)
}

fn get_typed_from_transaction<T: DeserializeOwned>(
    transaction: &StoreTransaction<'_>,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, ReplBackendError> {
    let Some(object) = transaction.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    decode_expected(object, id, kind, schema)
}

fn decode_expected<T: DeserializeOwned>(
    object: StoredObject,
    id: &ObjectId,
    kind: &str,
    schema: &str,
) -> Result<T, ReplBackendError> {
    if object.kind() != kind || object.schema() != schema {
        return Err(session_error(format!(
            "object {id} is {} {}, expected {kind} {schema}",
            object.kind(),
            object.schema(),
        )));
    }
    object.decode_cbor().map_err(session_store_error)
}

fn put_derivation<T: Serialize>(
    transaction: &StoreTransaction<'_>,
    producer: &str,
    output: ObjectId,
    inputs: Vec<ObjectId>,
    params: &T,
) -> Result<(), ReplBackendError> {
    let derivation =
        Derivation::new(producer, output, inputs, params).map_err(session_store_error)?;
    transaction
        .put_derivation(&derivation)
        .map_err(session_store_error)?;
    Ok(())
}

fn session_store_error(error: StoreError) -> ReplBackendError {
    session_error(error.to_string())
}

fn session_error(message: impl Into<String>) -> ReplBackendError {
    ReplBackendError::Session {
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use crate::provider::conversation::{AssistantMessage, Conversation, UserMessage};
    use crate::runtime::context::ContextTransform;

    use super::{ContentStore, put_context_transform};

    #[test]
    fn context_transform_links_every_source_and_replacement_message() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("context.sqlite");
        let mut source = Conversation::new("original task").unwrap();
        source
            .push_assistant(AssistantMessage::text("original answer"))
            .unwrap();
        source.push_user(UserMessage::new("follow up")).unwrap();
        let replacement = Conversation::new("compacted summary").unwrap();
        let transform = ContextTransform::new("test", "v1", source, replacement);
        let mut store = ContentStore::open(&path).unwrap();
        let transaction = store.transaction().unwrap();
        let id = put_context_transform(&transaction, &transform).unwrap();
        transaction.commit().unwrap();

        let object = store.get_object(&id).unwrap().unwrap();
        assert_eq!(object.kind(), "ansi.context_transform");
        assert_eq!(object.links().len(), 2);
        let source = store.get_object(&object.links()[0]).unwrap().unwrap();
        let replacement = store.get_object(&object.links()[1]).unwrap().unwrap();
        assert_eq!(source.kind(), "ansi.conversation_prefix");
        assert_eq!(source.links().len(), 3);
        assert_eq!(replacement.kind(), "ansi.conversation_prefix");
        assert_eq!(replacement.links().len(), 1);
    }
}
