//! Persists the session event graph through content-addressed SQLite objects.

mod catalog;
mod codec;
mod journal;
mod provenance;

use self::catalog::{
    build_session_summaries, ensure_unique_session_name, initialize_scope, load_metadata,
    session_event_position, session_metadata_fields, sort_session_summaries,
    updated_session_metadata, validate_store_version,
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
use crate::provider::conversation::{Conversation, ConversationCursor, ConversationMessage};
use crate::provider::model::{
    ModelRequest, ModelRequestMetadata, ModelRequestMode, ModelTiming, ModelToolDefinition,
    ModelUsage,
};
use crate::runtime::agent::{AgentState, UserActionTrace, UserShellInvocation};
use crate::runtime::context::{ContextTransform, ContextTransformId};
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::{
    ActionExecution, ModelAttempt, ModelAttemptId, ModelFailure, ModelResponse,
};
use crate::semantic::domain::ActionDomain;
use crate::skill::SkillDigest;
use crate::store::content::{
    ContentStore, Derivation, ObjectId, StoreError, StoreTransaction, StoredObject,
};
use crate::surface::compiler::SchemaConstraintMode;

use crate::session::SessionError;
use crate::session::output::RecordedOutput;
use crate::session::transcript::{
    SessionInput, SessionTranscript, TranscriptEntry, TranscriptEventId,
};

const FORMAT_VERSION: &str = "5";
const FORMAT_SETTING: &str = "ansi.session_store.version";
const WORKSPACE_NAMESPACE_DOMAIN: &str = "ansi 2026-08 session workspace namespace";

const ROOT_KIND: &str = "ansi.session_root";
const ROOT_SCHEMA: &str = "ansi.session_root.v5";
const EVENT_KIND: &str = "ansi.session_event";
const EVENT_SCHEMA: &str = "ansi.session_event.v1";
const METADATA_KIND: &str = "ansi.session_metadata";
const METADATA_SCHEMA: &str = "ansi.session_metadata.v1";
const JOURNAL_EVENT_KIND: &str = "ansi.agent_session_event";
const JOURNAL_EVENT_SCHEMA: &str = "ansi.agent_session_event.v3";

const CONVERSATION_PREFIX_SCHEMA: &str = "ansi.conversation_prefix.v2";
const MODEL_REQUEST_SCHEMA: &str = "ansi.model_request.v3";
const MODEL_ATTEMPT_SCHEMA: &str = "ansi.model_attempt.v2";
const ACTION_EXECUTION_SCHEMA: &str = "ansi.action_execution.v2";
const CONTEXT_TRANSFORM_SCHEMA: &str = "ansi.context_transform.v2";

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
    event_count: usize,
    heads: BTreeMap<String, ObjectId>,
    metadata: BTreeMap<String, SessionMetadata>,
    metadata_heads: BTreeMap<String, ObjectId>,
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
    Lineage,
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
struct ConversationPrefixManifest {
    cursor: ConversationCursor,
    messages: Vec<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelRequestManifest {
    metadata: ModelRequestMetadata,
    mode: ModelRequestMode,
    system_prompt: ObjectId,
    conversation: ObjectId,
    tools: Vec<ObjectId>,
    payload: serde_json::Value,
    payload_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelAttemptManifest {
    id: ModelAttemptId,
    turn: usize,
    number: usize,
    action_domain: ObjectId,
    schema_mode: SchemaConstraintMode,
    skill_catalog_digest: Option<SkillDigest>,
    active_skill_digests: Vec<SkillDigest>,
    request: ObjectId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
enum JournalEventManifest {
    ModelAttemptPrepared(ObjectId),
    ModelAttemptFailed(ObjectId),
    ModelResponded(ModelResponseManifest),
    ActionExecuted(ObjectId),
    EffectRecorded(ObjectId),
    ContextTransformed(ObjectId),
    MessageAppended(ObjectId),
    KnowledgeObserved(ObjectId),
    UserActionRecorded(ObjectId),
    TurnStarted(usize),
    SkillCatalogObserved(ObjectId),
    SkillActivated(ObjectId),
    SkillResourceRead(ObjectId),
    StateChanged(AgentState),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelResponseManifest {
    attempt_id: ModelAttemptId,
    message: ObjectId,
    usage: Option<ModelUsage>,
    timing: Option<ModelTiming>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActionExecutionManifest {
    attempt_id: ModelAttemptId,
    tool_call_id: String,
    action: ObjectId,
    observations: Vec<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContextTransformManifest {
    id: ContextTransformId,
    producer: String,
    version: String,
    parameters: serde_json::Value,
    source: ObjectId,
    replacement: ObjectId,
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

struct ModelResponseArtifacts {
    attempt_id: ModelAttemptId,
    message: ObjectId,
    usage: Option<ModelUsage>,
    timing: Option<ModelTiming>,
}

struct ExecutionArtifacts {
    attempt_id: ModelAttemptId,
    tool_call_id: String,
    action: ObjectId,
    observations: Vec<ObjectId>,
}

#[derive(Clone)]
struct ToolCallArtifacts {
    id: ObjectId,
    position: usize,
}

struct JournalEventArtifacts {
    id: ObjectId,
    message: Option<ObjectId>,
    response: Option<ModelResponseArtifacts>,
    execution: Option<ExecutionArtifacts>,
    attempt: Option<(ModelAttemptId, ObjectId)>,
    failure: Option<(ModelAttemptId, ObjectId)>,
}

struct SessionPersistDelta {
    appended_events: usize,
    heads: BTreeMap<String, ObjectId>,
    metadata: Option<(String, SessionMetadata, ObjectId)>,
}

impl ContentSessionStore {
    pub(crate) fn open(
        path: &Path,
        workspace_root: &Path,
    ) -> Result<(Self, SessionTranscript), SessionError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Lineage,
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
            SessionLoad::Lineage,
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
        let event_count = store
            .index_len(&namespace.event_index)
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
        let mut branches = BTreeMap::new();
        for (name, head) in &heads {
            let head = if head == &root {
                None
            } else {
                Some(indexed_event_id(&store, &namespace.event_index, head)?)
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
        let catalog = match load {
            SessionLoad::Lineage => {
                let head = heads.get(&active_branch).unwrap_or(&root);
                load_event_lineage(&store, &namespace.event_index, head, &root)?
            }
            SessionLoad::Catalog => BTreeMap::new(),
        };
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
        let persisted_event_count = u64::try_from(event_count)
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        let log = SessionTranscript {
            catalog,
            pending: Vec::new(),
            persisted_event_count,
            branches,
            active_branch,
        };
        log.validate()?;
        Ok((
            Self {
                store,
                namespace,
                root,
                event_count,
                heads,
                metadata,
                metadata_heads,
            },
            log,
        ))
    }

    pub(crate) fn load_entry_events(
        &self,
        event: TranscriptEventId,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.validate_persisted_event(event)?;
        let id = indexed_event_object(&self.store, &self.namespace.event_index, event)?;
        let manifest = get_event_manifest(&self.store, &id)?;
        let EventManifest {
            parent: _parent,
            turn: _turn,
            input: _input,
            output: _output,
            journal,
        } = manifest;
        get_journal_events(&self.store, &journal)
    }

    pub(crate) fn load_lineage_events(
        &self,
        head: Option<TranscriptEventId>,
    ) -> Result<Vec<Vec<SessionEvent>>, SessionError> {
        let Some(head) = head else {
            return Ok(Vec::new());
        };
        self.validate_persisted_event(head)?;
        let head = indexed_event_object(&self.store, &self.namespace.event_index, head)?;
        load_event_lineage_journals(&self.store, &self.namespace.event_index, &head, &self.root)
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

    pub(crate) fn load_branch_log(
        &self,
        active_branch: String,
    ) -> Result<SessionTranscript, SessionError> {
        let Some(head) = self.heads.get(&active_branch) else {
            return Err(session_error(format!(
                "session {active_branch} does not exist in this workspace"
            )));
        };
        let catalog =
            load_event_lineage(&self.store, &self.namespace.event_index, head, &self.root)?;
        let mut branches = BTreeMap::new();
        for (name, head) in &self.heads {
            let head = if head == &self.root {
                None
            } else {
                Some(indexed_event_id(
                    &self.store,
                    &self.namespace.event_index,
                    head,
                )?)
            };
            branches.insert(name.clone(), head);
        }
        let persisted_event_count = u64::try_from(self.event_count)
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        let log = SessionTranscript {
            catalog,
            pending: Vec::new(),
            persisted_event_count,
            branches,
            active_branch,
        };
        log.validate()?;
        Ok(log)
    }

    pub(crate) fn persist(&mut self, log: &SessionTranscript) -> Result<(), SessionError> {
        let persisted_event_count = u64::try_from(self.event_count)
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        if log.persisted_event_count != persisted_event_count {
            return Err(session_error(
                "session log does not match the persisted event count",
            ));
        }
        for (position, event) in log.pending().iter().enumerate() {
            let position = self.event_count.saturating_add(position).saturating_add(1);
            let position = u64::try_from(position)
                .map_err(|error| session_error(format!("too many session events: {error}")))?;
            if event.id != TranscriptEventId(position) {
                return Err(session_error(
                    "pending session event identifiers do not follow the persisted index",
                ));
            }
        }
        let metadata = if log.pending().is_empty() {
            None
        } else {
            Some(updated_session_metadata(
                self.metadata.get(&log.active_branch),
                &log.active_branch,
                log.pending(),
            ))
        };
        let mut event_ids = Vec::new();
        let transaction = self.store.transaction().map_err(session_store_error)?;
        let stored_events = transaction
            .index_len(&self.namespace.event_index)
            .map_err(session_store_error)?;
        if stored_events != self.event_count {
            return Err(session_error(format!(
                "workspace journal moved concurrently: {stored_events} events are stored but {} were loaded; reopen the session",
                self.event_count
            )));
        }
        for event in log.pending() {
            let parent = parent_object_id(
                &transaction,
                &self.namespace.event_index,
                event.parent,
                self.event_count,
                &event_ids,
                &self.root,
            )?;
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
            let mut links = Vec::new();
            if event.parent.is_some() {
                links.push(parent.clone());
            }
            links.push(input.clone());
            links.extend(outputs.iter().cloned());
            let mut journal = Vec::new();
            let mut attempts = BTreeMap::new();
            let mut tool_calls = BTreeMap::new();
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
                if let Some(message) = &artifacts.message
                    && let SessionEvent::MessageAppended(ConversationMessage::ToolResult(result)) =
                        event
                {
                    let Some(call) = tool_calls.get(result.tool_call_id()) else {
                        return Err(session_error(format!(
                            "tool result references unknown tool call {}",
                            result.tool_call_id()
                        )));
                    };
                    put_tool_result_provenance(&transaction, message, call)?;
                }
                if let Some(response) = &artifacts.response {
                    let Some(attempt) = attempts.get(&response.attempt_id) else {
                        return Err(session_error(
                            "model response has no prepared model attempt",
                        ));
                    };
                    let calls = put_model_response_provenance(&transaction, response, attempt)?;
                    for (call_id, call) in calls {
                        if tool_calls.insert(call_id.clone(), call).is_some() {
                            return Err(session_error(format!(
                                "model response repeats tool call {call_id}"
                            )));
                        }
                    }
                }
                if let Some(execution) = &artifacts.execution {
                    let Some(attempt) = attempts.get(&execution.attempt_id) else {
                        return Err(session_error(
                            "action execution has no prepared model attempt",
                        ));
                    };
                    let Some(call) = tool_calls.get(&execution.tool_call_id) else {
                        return Err(session_error(format!(
                            "action execution references unknown tool call {}",
                            execution.tool_call_id
                        )));
                    };
                    put_action_execution_provenance(&transaction, execution, attempt, call)?;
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
        }

        let mut heads = BTreeMap::new();
        for (name, head) in &log.branches {
            let head = parent_object_id(
                &transaction,
                &self.namespace.event_index,
                *head,
                self.event_count,
                &event_ids,
                &self.root,
            )?;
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
        let metadata = match metadata {
            Some(metadata) => {
                let id = put_typed(
                    &transaction,
                    METADATA_KIND,
                    METADATA_SCHEMA,
                    &metadata,
                    Vec::new(),
                )?;
                let expected = self.metadata_heads.get(&log.active_branch);
                if expected != Some(&id) {
                    transaction
                        .move_ref(
                            &format!("{}{}", self.namespace.metadata_prefix, log.active_branch),
                            expected,
                            &id,
                        )
                        .map_err(session_store_error)?;
                }
                Some((log.active_branch.clone(), metadata, id))
            }
            None => None,
        };
        let mut position = self.event_count;
        for event_id in &event_ids {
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
        let delta = SessionPersistDelta {
            appended_events: event_ids.len(),
            heads,
            metadata,
        };
        transaction.commit().map_err(session_store_error)?;
        let SessionPersistDelta {
            appended_events,
            heads,
            metadata,
        } = delta;
        self.event_count = self.event_count.saturating_add(appended_events);
        self.heads = heads;
        if let Some((session, metadata, metadata_head)) = metadata {
            self.metadata.insert(session.clone(), metadata);
            self.metadata_heads.insert(session, metadata_head);
        }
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
            SessionEvent::ModelResponded(_response) => {
                return Err(session_error("event is not a runtime checkpoint"));
            }
            SessionEvent::ActionExecuted(_execution) => {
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

    fn validate_persisted_event(&self, event: TranscriptEventId) -> Result<(), SessionError> {
        let index = usize::try_from(event.0)
            .ok()
            .and_then(|position| position.checked_sub(1));
        let Some(index) = index else {
            return Err(session_error("session event identifier is invalid"));
        };
        if index >= self.event_count {
            return Err(session_error(format!(
                "session event {} is not persisted",
                event.0
            )));
        }
        Ok(())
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
    use crate::runtime::agent::AgentState;
    use crate::runtime::context::ContextTransform;
    use crate::runtime::session::SessionEvent;
    use crate::session::transcript::{SessionInput, TranscriptEventId};

    use super::{ContentSessionStore, ContentStore, put_context_transform, verify_store};

    #[test]
    fn failed_persist_leaves_store_state_unchanged_and_can_be_retried() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("hello".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        let branch = format!("{}main", store.namespace.branch_prefix);
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO refs (name, object_id) VALUES (?1, ?2)",
                rusqlite::params![branch, store.root.as_str()],
            )
            .unwrap();

        let error = store.persist(&log).unwrap_err();

        assert!(error.to_string().contains("moved concurrently"));
        assert_eq!(store.event_count, 0);
        assert!(store.heads.is_empty());
        assert!(store.metadata.is_empty());
        assert!(store.metadata_heads.is_empty());

        connection
            .execute("DELETE FROM refs WHERE name = ?1", [branch])
            .unwrap();
        store.persist(&log).unwrap();
        log.commit_pending();
        assert_eq!(store.event_count, 1);
        assert_eq!(store.heads.len(), 1);
        assert_eq!(store.metadata.len(), 1);
        assert_eq!(store.metadata_heads.len(), 1);
        drop(connection);
        drop(store);

        let (_store, mut restored) = ContentSessionStore::open(&path, &workspace).unwrap();
        restored.clear_catalog_agent_events();
        assert_eq!(restored, log);
    }

    #[test]
    fn persisted_entry_events_remain_exact_and_reject_unpersisted_ids() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let expected = vec![
            SessionEvent::TurnStarted(1),
            SessionEvent::StateChanged(AgentState::AwaitingUser),
        ];
        log.append(
            SessionInput::Text("one".to_owned()),
            Vec::new(),
            expected.clone(),
            Some(1),
        );
        store.persist(&log).unwrap();
        log.commit_pending();
        log.append(
            SessionInput::Text("pending".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );

        assert!(
            store
                .load_entry_events(TranscriptEventId(0))
                .unwrap_err()
                .to_string()
                .contains("identifier is invalid")
        );
        assert!(
            store
                .load_entry_events(TranscriptEventId(2))
                .unwrap_err()
                .to_string()
                .contains("is not persisted")
        );
        drop(store);

        let (store, restored) = ContentSessionStore::open(&path, &workspace).unwrap();
        let entry = restored.event(TranscriptEventId(1)).unwrap();
        assert!(entry.agent_events.is_empty());
        assert_eq!(
            store.load_entry_events(TranscriptEventId(1)).unwrap(),
            expected
        );
    }

    #[test]
    fn persisted_lineage_events_follow_the_selected_branch() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let first = vec![SessionEvent::TurnStarted(1)];
        let main = vec![SessionEvent::TurnStarted(2)];
        let fork = vec![SessionEvent::StateChanged(AgentState::AwaitingUser)];
        log.append(
            SessionInput::Text("one".to_owned()),
            Vec::new(),
            first.clone(),
            Some(1),
        );
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            main,
            Some(2),
        );
        log.branches
            .insert("fork".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "fork".to_owned();
        log.append(
            SessionInput::Text("fork".to_owned()),
            Vec::new(),
            fork.clone(),
            Some(2),
        );
        store.persist(&log).unwrap();

        assert_eq!(
            store
                .load_lineage_events(Some(TranscriptEventId(3)))
                .unwrap(),
            vec![first, fork]
        );
        assert!(store.load_lineage_events(None).unwrap().is_empty());
    }

    #[test]
    fn ordinary_open_loads_only_the_selected_lineage_and_appends_at_the_global_high_water() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("first".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(1)],
            Some(1),
        );
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );
        log.branches
            .insert("fork".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "fork".to_owned();
        log.append(
            SessionInput::Text("fork".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );
        store.persist(&log).unwrap();
        drop(store);

        let (mut store, mut fork) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(store.event_count, 3);
        assert_eq!(fork.persisted_event_count, 3);
        assert_eq!(fork.catalog.len(), 2);
        assert!(fork.catalog.contains_key(&TranscriptEventId(1)));
        assert!(fork.catalog.contains_key(&TranscriptEventId(3)));
        assert!(!fork.catalog.contains_key(&TranscriptEventId(2)));
        for event in fork.catalog.values() {
            assert!(event.agent_events.is_empty());
        }

        let main = store.load_branch_log("main".to_owned()).unwrap();
        assert_eq!(main.catalog.len(), 2);
        assert!(main.catalog.contains_key(&TranscriptEventId(1)));
        assert!(main.catalog.contains_key(&TranscriptEventId(2)));
        assert!(!main.catalog.contains_key(&TranscriptEventId(3)));

        let id = fork.append(
            SessionInput::Text("fork again".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(3)],
            Some(3),
        );
        assert_eq!(id, TranscriptEventId(4));
        store.persist(&fork).unwrap();
        drop(store);

        let (_store, resumed) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(resumed.catalog.len(), 3);
        assert!(resumed.catalog.contains_key(&TranscriptEventId(1)));
        assert!(resumed.catalog.contains_key(&TranscriptEventId(3)));
        assert!(resumed.catalog.contains_key(&TranscriptEventId(4)));
        assert!(!resumed.catalog.contains_key(&TranscriptEventId(2)));

        let report = verify_store(&path).unwrap();
        assert_eq!(report.sessions, 2);
        assert_eq!(report.index_entries, 4);
    }

    #[test]
    fn explicit_context_transform_uses_one_id_manifest_and_one_deduplicated_derivation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("context.sqlite");
        let mut source = Conversation::new("original task").unwrap();
        source
            .push_assistant(AssistantMessage::text("original answer"))
            .unwrap();
        source.push_user(UserMessage::new("follow up")).unwrap();
        let replacement = Conversation::new("compacted summary").unwrap();
        let transform = ContextTransform::new("test-summary", "v1", source, replacement);
        let mut store = ContentStore::open(&path).unwrap();
        let transaction = store.transaction().unwrap();
        let id = put_context_transform(&transaction, &transform).unwrap();
        let repeated = put_context_transform(&transaction, &transform).unwrap();
        assert_eq!(repeated, id);
        transaction.commit().unwrap();

        let object = store.get_object(&id).unwrap().unwrap();
        assert_eq!(object.kind(), "ansi.context_transform");
        assert_eq!(object.schema(), "ansi.context_transform.v2");
        assert_eq!(object.links().len(), 2);
        let manifest = object.decode_cbor::<serde_json::Value>().unwrap();
        let fields = manifest.as_object().unwrap();
        assert_eq!(fields.len(), 6);
        assert_eq!(
            manifest.get("id").and_then(serde_json::Value::as_str),
            Some(transform.id().as_str())
        );
        assert_eq!(
            manifest.get("producer").and_then(serde_json::Value::as_str),
            Some("test-summary")
        );
        assert_eq!(
            manifest.get("version").and_then(serde_json::Value::as_str),
            Some("v1")
        );
        assert_eq!(manifest.get("parameters"), Some(&serde_json::json!({})));
        assert_eq!(
            manifest.get("source").and_then(serde_json::Value::as_str),
            Some(object.links()[0].as_str())
        );
        assert_eq!(
            manifest
                .get("replacement")
                .and_then(serde_json::Value::as_str),
            Some(object.links()[1].as_str())
        );
        let source = store.get_object(&object.links()[0]).unwrap().unwrap();
        let replacement = store.get_object(&object.links()[1]).unwrap().unwrap();
        assert_eq!(source.kind(), "ansi.conversation_prefix");
        assert_eq!(source.schema(), "ansi.conversation_prefix.v2");
        assert_eq!(source.links().len(), 3);
        assert_eq!(replacement.kind(), "ansi.conversation_prefix");
        assert_eq!(replacement.schema(), "ansi.conversation_prefix.v2");
        assert_eq!(replacement.links().len(), 1);
        let report = store.verify().unwrap();
        assert_eq!(report.derivations, 1);
        drop(store);

        let connection = rusqlite::Connection::open(path).unwrap();
        let derivation = connection
            .query_row(
                "SELECT derivation_json FROM derivations WHERE producer = 'test-summary:v1'",
                [],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .unwrap();
        let derivation: serde_json::Value = serde_json::from_slice(&derivation).unwrap();
        assert_eq!(
            derivation.get("inputs"),
            Some(&serde_json::json!([object.links()[0].as_str()]))
        );
        assert_eq!(
            derivation.get("output").and_then(serde_json::Value::as_str),
            Some(object.links()[1].as_str())
        );
        assert_eq!(derivation.get("params"), Some(&serde_json::json!({})));
    }
}
