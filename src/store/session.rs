//! Persists the session event graph through content-addressed SQLite objects.

mod catalog;
mod codec;
mod journal;
mod provenance;

use self::catalog::{
    build_session_summaries, ensure_unique_session_name, initialize_scope, load_metadata,
    session_event_position, session_metadata_fields, sort_session_summaries,
    update_session_metadata, validate_store_version,
};
pub(crate) use self::catalog::{
    delete_session, inspect_session, list_sessions, rebuild_store, rename_session, resolve_session,
    short_session_id, validate_session_name, verify_store,
};
use self::codec::*;
use self::journal::*;
use self::provenance::*;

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
use crate::runtime::trajectory::{ModelAttempt, ModelAttemptId, TurnTrace};
use crate::semantic::domain::ActionDomain;
use crate::semantic::refs::WorkspaceRevision;
use crate::store::content::{
    ContentStore, Derivation, ObjectId, StoreError, StoreTransaction, StoredObject,
};
use crate::surface::compiler::SchemaConstraintMode;

use crate::session::SessionError;
use crate::session::output::RecordedOutput;
use crate::session::transcript::{
    SessionInput, SessionTranscript, TranscriptEntry, TranscriptEventId,
};

const FORMAT_VERSION: &str = "4";
const FORMAT_SETTING: &str = "ansi.session_store.version";
const WORKSPACE_NAMESPACE_DOMAIN: &str = "ansi 2026-08 session workspace namespace";

const ROOT_KIND: &str = "ansi.session_root";
const ROOT_SCHEMA: &str = "ansi.session_root.v4";
const EVENT_KIND: &str = "ansi.session_event";
const EVENT_SCHEMA: &str = "ansi.session_event.v1";
const METADATA_KIND: &str = "ansi.session_metadata";
const METADATA_SCHEMA: &str = "ansi.session_metadata.v1";
const JOURNAL_EVENT_KIND: &str = "ansi.agent_session_event";
const JOURNAL_EVENT_SCHEMA: &str = "ansi.agent_session_event.v2";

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
    pub(crate) log: SessionTranscript,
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
    ModelAttemptPrepared(ObjectId),
    ModelAttemptFailed(ObjectId),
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
    attempt_id: ModelAttemptId,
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
    attempt: Option<(ModelAttemptId, ObjectId)>,
    failure: Option<(ModelAttemptId, ObjectId)>,
}

impl ContentSessionStore {
    pub(crate) fn open(
        path: &Path,
        workspace_root: &Path,
    ) -> Result<(Self, SessionTranscript), SessionError> {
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
    ) -> Result<(Self, SessionTranscript), SessionError> {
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
    ) -> Result<(Self, SessionTranscript), SessionError> {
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
    ) -> Result<(Self, SessionTranscript), SessionError> {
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
        let log = SessionTranscript {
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
        log: &SessionTranscript,
    ) -> Result<Vec<SessionSummary>, SessionError> {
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
    ) -> Result<SessionTranscript, SessionError> {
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
        let log = SessionTranscript {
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

    pub(crate) fn persist(&mut self, log: &SessionTranscript) -> Result<(), SessionError> {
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
            let mut attempts = BTreeMap::new();
            for event in &event.agent_events {
                let artifacts = put_journal_event(&transaction, event)?;
                if let Some((attempt_id, object_id)) = &artifacts.attempt {
                    attempts.insert(attempt_id.clone(), object_id.clone());
                }
                if let Some((attempt_id, failure)) = &artifacts.failure {
                    let Some(attempt) = attempts.get(attempt_id) else {
                        return Err(session_error("model failure has no prepared attempt"));
                    };
                    put_model_failure_provenance(&transaction, failure, attempt)?;
                }
                if let Some(message) = &artifacts.message {
                    conversation.push(message.clone());
                }
                if let Some(turn) = &artifacts.turn {
                    let Some(attempt) = attempts.get(&turn.trace.attempt_id) else {
                        return Err(session_error(
                            "completed turn has no prepared model attempt",
                        ));
                    };
                    put_model_response_provenance(&transaction, &conversation, turn, attempt)?;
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
    ) -> Result<(), SessionError> {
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
            SessionEvent::ModelAttemptPrepared(attempt) => (
                format!("0-attempt/{}", attempt.id().as_str()),
                put_model_attempt_checkpoint(&mut self.store, attempt)?,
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
            SessionEvent::ModelAttemptFailed(_failure) => {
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

    pub(crate) fn checkpoints(&self, session: &str) -> Result<Vec<SessionEvent>, SessionError> {
        let prefix = format!("{}{session}/", self.namespace.checkpoint_prefix);
        let refs = self.store.refs(&prefix).map_err(session_store_error)?;
        let mut events = Vec::new();
        for (name, id) in refs {
            if name.contains("/0-attempt/") {
                events.push(SessionEvent::ModelAttemptPrepared(get_model_attempt(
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

    fn checkpoint_count(&self, session: &str) -> Result<usize, SessionError> {
        let prefix = format!("{}{session}/", self.namespace.checkpoint_prefix);
        let refs = self.store.refs(&prefix).map_err(session_store_error)?;
        Ok(refs.len())
    }
}

fn put_model_attempt_checkpoint(
    store: &mut ContentStore,
    attempt: &ModelAttempt,
) -> Result<ObjectId, SessionError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let id = put_model_attempt(&transaction, attempt)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(id)
}

fn put_effect_checkpoint(
    store: &mut ContentStore,
    event: &EffectEvent,
) -> Result<ObjectId, SessionError> {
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
