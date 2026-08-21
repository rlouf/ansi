//! Persists the REPL event graph through content-addressed SQLite objects.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::provider::conversation::{Conversation, ConversationMessage};
use crate::provider::model::{ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage};
use crate::runtime::agent::{
    AgentState, CodingAgentCursor, CodingAgentDelta, CodingAgentSnapshot, UserActionTrace,
    UserShellInvocation,
};
use crate::runtime::session::DurableSessionEvent;
use crate::runtime::trajectory::{Trajectory, TurnTrace};
use crate::semantic::contract::ActionContract;
use crate::semantic::knowledge::KnowledgeState;
use crate::semantic::refs::WorkspaceRevision;
use crate::storage::{
    ContentStore, Derivation, ObjectId, StoreError, StoreTransaction, StoredObject,
};
use crate::surface::compiler::ConstraintMode;

use super::ReplOutput;
use super::backend::{
    ReplBackendError, SessionEvent, SessionEventId, SessionInput, SessionLog, StoredReplSessions,
};

const FORMAT_VERSION: &str = "3";
const FORMAT_SETTING: &str = "ansi.session_store.version";
const ROOT_SETTING: &str = "ansi.session.root";
const ACTIVE_BRANCH_SETTING: &str = "ansi.session.active_branch";
const EVENT_INDEX: &str = "ansi.session.events";
const BRANCH_PREFIX: &str = "session/";

const ROOT_KIND: &str = "ansi.session_root";
const ROOT_SCHEMA: &str = "ansi.session_root.v1";
const EVENT_KIND: &str = "ansi.session_event";
const EVENT_SCHEMA_V1: &str = "ansi.session_event.v1";
const EVENT_SCHEMA_V2: &str = "ansi.session_event.v2";
const JOURNAL_EVENT_KIND: &str = "ansi.agent_session_event";
const JOURNAL_EVENT_SCHEMA: &str = "ansi.agent_session_event.v1";

pub(super) struct ContentSessionStore {
    store: ContentStore,
    root: ObjectId,
    event_ids: Vec<ObjectId>,
    conversations: Vec<Vec<ObjectId>>,
    heads: BTreeMap<String, ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LegacyEventManifest {
    parent: Option<ObjectId>,
    turn: Option<u64>,
    input: ObjectId,
    output: Vec<ObjectId>,
    delta: ObjectId,
    checkpoint: Option<ObjectId>,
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
    MessageAppended(ObjectId),
    KnowledgeObserved(ObjectId),
    TraceAppended(ObjectId),
    TurnRecorded(ObjectId),
    UserActionRecorded(ObjectId),
    TurnStarted(usize),
    StateChanged(AgentState),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeltaManifest {
    base: CodingAgentCursor,
    messages: Vec<ObjectId>,
    trace: Vec<ObjectId>,
    trajectory: Vec<ObjectId>,
    user_actions: Vec<ObjectId>,
    turns: usize,
    state: AgentState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotManifest {
    workspace_root: PathBuf,
    profile_identity: String,
    messages: Vec<ObjectId>,
    knowledge: ObjectId,
    trace: Vec<ObjectId>,
    trajectory: Vec<ObjectId>,
    user_actions: Vec<ObjectId>,
    turns: usize,
    state: AgentState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TurnManifest {
    turn: usize,
    conversation: crate::provider::conversation::ConversationCursor,
    workspace_revision: Option<WorkspaceRevision>,
    contract: ObjectId,
    surface: Vec<ObjectId>,
    constraint_mode: ConstraintMode,
    #[serde(default)]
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

struct DeltaArtifacts {
    id: ObjectId,
    messages: Vec<ObjectId>,
    turns: Vec<TurnArtifacts>,
}

struct TurnArtifacts {
    trace: TurnTrace,
    id: ObjectId,
    contract: ObjectId,
    surface: Vec<ObjectId>,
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
}

impl ContentSessionStore {
    pub(super) fn open(path: &Path) -> Result<(Self, SessionLog), ReplBackendError> {
        let mut store = ContentStore::open(path).map_err(session_store_error)?;
        let version = store.setting(FORMAT_SETTING).map_err(session_store_error)?;
        let root = match version.as_deref() {
            None => initialize_store(&mut store)?,
            Some(FORMAT_VERSION) => load_root(&store)?,
            Some(version) => {
                return Err(session_error(format!(
                    "unsupported SQLite session-store version {version}; expected {FORMAT_VERSION}"
                )));
            }
        };
        let event_ids = store.index(EVENT_INDEX).map_err(session_store_error)?;
        let refs = store.refs(BRANCH_PREFIX).map_err(session_store_error)?;
        let mut heads = BTreeMap::new();
        for (name, id) in refs {
            let Some(name) = name.strip_prefix(BRANCH_PREFIX) else {
                return Err(session_error("session ref has an invalid namespace"));
            };
            heads.insert(name.to_owned(), id);
        }
        let active_branch = store
            .setting(ACTIVE_BRANCH_SETTING)
            .map_err(session_store_error)?
            .unwrap_or_else(|| "main".to_owned());
        let (events, conversations) = load_events(&store, &event_ids)?;
        let mut branches = BTreeMap::new();
        for (name, head) in &heads {
            let head = if head == &root {
                None
            } else {
                Some(event_id_for_object(&event_ids, head)?)
            };
            branches.insert(name.clone(), head);
        }
        let log = SessionLog {
            events,
            branches,
            active_branch,
        };
        log.validate()?;
        Ok((
            Self {
                store,
                root,
                event_ids,
                conversations,
                heads,
            },
            log,
        ))
    }

    pub(super) fn persist(
        &mut self,
        log: &SessionLog,
        system_prompt: &str,
    ) -> Result<(), ReplBackendError> {
        if log.events.len() < self.event_ids.len() {
            return Err(session_error("session log cannot discard persisted events"));
        }
        let mut event_ids = self.event_ids.clone();
        let mut conversations = self.conversations.clone();
        let transaction = self.store.transaction().map_err(session_store_error)?;
        for index in self.event_ids.len()..log.events.len() {
            let event = &log.events[index];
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
            let event_id = if let Some(delta) = &event.agent_delta {
                let delta = put_delta(&transaction, delta)?;
                let checkpoint = match &event.checkpoint {
                    Some(snapshot) => Some(put_snapshot(&transaction, snapshot)?),
                    None => None,
                };
                conversation.extend(delta.messages.iter().cloned());
                for turn in &delta.turns {
                    put_prompt_provenance(&transaction, system_prompt, &conversation, turn)?;
                }
                let manifest = LegacyEventManifest {
                    parent: event.parent.map(|_id| parent.clone()),
                    turn: event.turn,
                    input: input.clone(),
                    output: outputs.clone(),
                    delta: delta.id.clone(),
                    checkpoint: checkpoint.clone(),
                };
                links.push(delta.id);
                if let Some(checkpoint) = checkpoint {
                    links.push(checkpoint);
                }
                put_typed(
                    &transaction,
                    EVENT_KIND,
                    EVENT_SCHEMA_V1,
                    &manifest,
                    links.clone(),
                )?
            } else {
                let mut journal = Vec::new();
                for event in &event.agent_events {
                    let artifacts = put_journal_event(&transaction, event)?;
                    if let Some(message) = &artifacts.message {
                        conversation.push(message.clone());
                    }
                    if let Some(turn) = &artifacts.turn {
                        put_prompt_provenance(&transaction, system_prompt, &conversation, turn)?;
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
                put_typed(
                    &transaction,
                    EVENT_KIND,
                    EVENT_SCHEMA_V2,
                    &manifest,
                    links.clone(),
                )?
            };
            let derivation = Derivation::new(
                "SessionAppend:v2",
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
                    .move_ref(&format!("{BRANCH_PREFIX}{name}"), expected, &head)
                    .map_err(session_store_error)?;
            }
            heads.insert(name.clone(), head);
        }
        let mut position = self.event_ids.len();
        for event_id in &event_ids[self.event_ids.len()..] {
            transaction
                .append_index(EVENT_INDEX, position, event_id)
                .map_err(session_store_error)?;
            position = position.saturating_add(1);
        }
        transaction
            .set_setting(ACTIVE_BRANCH_SETTING, &log.active_branch)
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)?;
        self.event_ids = event_ids;
        self.conversations = conversations;
        self.heads = heads;
        Ok(())
    }
}

pub(super) fn is_sqlite(path: &Path) -> Result<bool, ReplBackendError> {
    let mut file = fs::File::open(path).map_err(|error| {
        session_error(format!(
            "could not read session store {}: {error}",
            path.display()
        ))
    })?;
    if file.metadata().map_err(io_session_error)?.len() == 0 {
        return Ok(true);
    }
    let mut header = [0_u8; 16];
    file.read_exact(&mut header).map_err(|error| {
        session_error(format!(
            "could not read session-store header {}: {error}",
            path.display()
        ))
    })?;
    Ok(header == *b"SQLite format 3\0")
}

pub(super) fn read_legacy(path: &Path) -> Result<SessionLog, ReplBackendError> {
    let bytes = fs::read(path).map_err(|error| {
        session_error(format!(
            "could not read legacy session store {}: {error}",
            path.display()
        ))
    })?;
    let stored = serde_cbor::from_slice::<StoredReplSessions>(&bytes).map_err(|error| {
        session_error(format!(
            "could not decode legacy session store {}: {error}",
            path.display()
        ))
    })?;
    if stored.version != 2 {
        return Err(session_error(format!(
            "unsupported legacy session-store version {} in {}; expected version 2",
            stored.version,
            path.display()
        )));
    }
    stored.log.validate()?;
    Ok(stored.log)
}

pub(super) fn legacy_backup_path(path: &Path) -> Result<PathBuf, ReplBackendError> {
    let Some(name) = path.file_name() else {
        return Err(session_error(format!(
            "session store {} has no file name",
            path.display()
        )));
    };
    let mut backup_name = name.to_os_string();
    backup_name.push(".v2.cbor");
    Ok(path.with_file_name(backup_name))
}

fn initialize_store(store: &mut ContentStore) -> Result<ObjectId, ReplBackendError> {
    let transaction = store.transaction().map_err(session_store_error)?;
    let root = put_typed(
        &transaction,
        ROOT_KIND,
        ROOT_SCHEMA,
        &json!({"version": 1}),
        Vec::new(),
    )?;
    transaction
        .move_ref("session/main", None, &root)
        .map_err(session_store_error)?;
    transaction
        .set_setting(FORMAT_SETTING, FORMAT_VERSION)
        .map_err(session_store_error)?;
    transaction
        .set_setting(ROOT_SETTING, root.as_str())
        .map_err(session_store_error)?;
    transaction
        .set_setting(ACTIVE_BRANCH_SETTING, "main")
        .map_err(session_store_error)?;
    transaction.commit().map_err(session_store_error)?;
    Ok(root)
}

fn load_root(store: &ContentStore) -> Result<ObjectId, ReplBackendError> {
    let Some(root) = store.setting(ROOT_SETTING).map_err(session_store_error)? else {
        return Err(session_error("session store has no root setting"));
    };
    let root = root.parse().map_err(session_store_error)?;
    let _: serde_json::Value = get_typed(store, &root, ROOT_KIND, ROOT_SCHEMA)?;
    Ok(root)
}

fn load_events(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<(Vec<SessionEvent>, Vec<Vec<ObjectId>>), ReplBackendError> {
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
        let (
            parent_object,
            turn,
            input_id,
            output_ids,
            agent_events,
            agent_delta,
            checkpoint,
            messages,
        ) = match object.schema() {
            EVENT_SCHEMA_V1 => {
                let manifest = object
                    .decode_cbor::<LegacyEventManifest>()
                    .map_err(session_store_error)?;
                let (delta, messages) = get_delta(store, &manifest.delta)?;
                let checkpoint = match &manifest.checkpoint {
                    Some(checkpoint) => Some(get_snapshot(store, checkpoint)?),
                    None => None,
                };
                (
                    manifest.parent,
                    manifest.turn,
                    manifest.input,
                    manifest.output,
                    Vec::new(),
                    Some(delta),
                    checkpoint,
                    messages,
                )
            }
            EVENT_SCHEMA_V2 => {
                let manifest = object
                    .decode_cbor::<EventManifest>()
                    .map_err(session_store_error)?;
                let (agent_events, messages) = get_journal_events(store, &manifest.journal)?;
                (
                    manifest.parent,
                    manifest.turn,
                    manifest.input,
                    manifest.output,
                    agent_events,
                    None,
                    None,
                    messages,
                )
            }
            schema => {
                return Err(session_error(format!(
                    "object {id} has schema {schema}, expected {EVENT_SCHEMA_V1} or {EVENT_SCHEMA_V2}"
                )));
            }
        };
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
        events.push(SessionEvent {
            id: SessionEventId(event_number),
            parent,
            turn,
            input,
            output,
            agent_events,
            agent_delta,
            checkpoint,
        });
        conversations.push(conversation);
    }
    Ok((events, conversations))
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
    event: &DurableSessionEvent,
) -> Result<JournalEventArtifacts, ReplBackendError> {
    let (manifest, links, message, turn) = match event {
        DurableSessionEvent::MessageAppended(message) => {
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
            )
        }
        DurableSessionEvent::KnowledgeObserved(observation) => {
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
            )
        }
        DurableSessionEvent::TraceAppended(trace) => {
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
            )
        }
        DurableSessionEvent::TurnRecorded(trace) => {
            let artifacts = put_turn(transaction, trace)?;
            (
                JournalEventManifest::TurnRecorded(artifacts.id.clone()),
                vec![artifacts.id.clone()],
                None,
                Some(artifacts),
            )
        }
        DurableSessionEvent::UserActionRecorded(action) => {
            let ids = put_user_actions(transaction, std::slice::from_ref(action))?;
            let Some(id) = ids.into_iter().next() else {
                return Err(session_error("user-action event produced no object"));
            };
            (
                JournalEventManifest::UserActionRecorded(id.clone()),
                vec![id],
                None,
                None,
            )
        }
        DurableSessionEvent::TurnStarted(turn) => (
            JournalEventManifest::TurnStarted(*turn),
            Vec::new(),
            None,
            None,
        ),
        DurableSessionEvent::StateChanged(state) => (
            JournalEventManifest::StateChanged(*state),
            Vec::new(),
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
    Ok(JournalEventArtifacts { id, message, turn })
}

fn get_journal_events(
    store: &ContentStore,
    ids: &[ObjectId],
) -> Result<(Vec<DurableSessionEvent>, Vec<ObjectId>), ReplBackendError> {
    let mut events = Vec::new();
    let mut messages = Vec::new();
    for id in ids {
        let manifest =
            get_typed::<JournalEventManifest>(store, id, JOURNAL_EVENT_KIND, JOURNAL_EVENT_SCHEMA)?;
        let event = match manifest {
            JournalEventManifest::MessageAppended(message) => {
                let value = get_typed(
                    store,
                    &message,
                    "ansi.conversation_message",
                    "ansi.conversation_message.v1",
                )?;
                messages.push(message);
                DurableSessionEvent::MessageAppended(value)
            }
            JournalEventManifest::KnowledgeObserved(observation) => {
                DurableSessionEvent::KnowledgeObserved(get_typed(
                    store,
                    &observation,
                    "ansi.observation",
                    "ansi.observation.v1",
                )?)
            }
            JournalEventManifest::TraceAppended(trace) => {
                DurableSessionEvent::TraceAppended(get_typed(
                    store,
                    &trace,
                    "ansi.coding_trace_event",
                    "ansi.coding_trace_event.v1",
                )?)
            }
            JournalEventManifest::TurnRecorded(turn) => {
                DurableSessionEvent::TurnRecorded(get_turn(store, &turn)?)
            }
            JournalEventManifest::UserActionRecorded(action) => {
                let mut actions = get_user_actions(store, std::slice::from_ref(&action))?;
                let Some(action) = actions.pop() else {
                    return Err(session_error("user-action event has no value"));
                };
                DurableSessionEvent::UserActionRecorded(action)
            }
            JournalEventManifest::TurnStarted(turn) => DurableSessionEvent::TurnStarted(turn),
            JournalEventManifest::StateChanged(state) => DurableSessionEvent::StateChanged(state),
        };
        events.push(event);
    }
    Ok((events, messages))
}

fn put_delta(
    transaction: &StoreTransaction<'_>,
    delta: &CodingAgentDelta,
) -> Result<DeltaArtifacts, ReplBackendError> {
    let messages = put_messages(transaction, &delta.messages)?;
    let trace = put_values(
        transaction,
        &delta.trace,
        "ansi.coding_trace_event",
        "ansi.coding_trace_event.v1",
    )?;
    let mut turns = Vec::new();
    let mut turn_ids = Vec::new();
    for trace in &delta.trajectory {
        let artifacts = put_turn(transaction, trace)?;
        turn_ids.push(artifacts.id.clone());
        turns.push(artifacts);
    }
    let user_actions = put_user_actions(transaction, &delta.user_actions)?;
    let manifest = DeltaManifest {
        base: delta.base.clone(),
        messages: messages.clone(),
        trace: trace.clone(),
        trajectory: turn_ids.clone(),
        user_actions: user_actions.clone(),
        turns: delta.turns,
        state: delta.state,
    };
    let mut links = messages.clone();
    links.extend(trace);
    links.extend(turn_ids);
    links.extend(user_actions);
    let id = put_typed(
        transaction,
        "ansi.agent_delta",
        "ansi.agent_delta.v1",
        &manifest,
        links,
    )?;
    Ok(DeltaArtifacts {
        id,
        messages,
        turns,
    })
}

fn get_delta(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<(CodingAgentDelta, Vec<ObjectId>), ReplBackendError> {
    let manifest =
        get_typed::<DeltaManifest>(store, id, "ansi.agent_delta", "ansi.agent_delta.v1")?;
    let messages = get_values(
        store,
        &manifest.messages,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    let trace = get_values(
        store,
        &manifest.trace,
        "ansi.coding_trace_event",
        "ansi.coding_trace_event.v1",
    )?;
    let mut trajectory = Vec::new();
    for turn in &manifest.trajectory {
        trajectory.push(get_turn(store, turn)?);
    }
    let user_actions = get_user_actions(store, &manifest.user_actions)?;
    let ids = manifest.messages;
    Ok((
        CodingAgentDelta {
            base: manifest.base,
            messages,
            trace,
            trajectory,
            user_actions,
            turns: manifest.turns,
            state: manifest.state,
        },
        ids,
    ))
}

fn put_snapshot(
    transaction: &StoreTransaction<'_>,
    snapshot: &CodingAgentSnapshot,
) -> Result<ObjectId, ReplBackendError> {
    let messages = put_messages(transaction, snapshot.conversation.messages())?;
    let knowledge = put_typed(
        transaction,
        "ansi.knowledge_state",
        "ansi.knowledge_state.v1",
        &snapshot.knowledge,
        Vec::new(),
    )?;
    let trace = put_values(
        transaction,
        &snapshot.trace,
        "ansi.coding_trace_event",
        "ansi.coding_trace_event.v1",
    )?;
    let mut trajectory = Vec::new();
    for turn in snapshot.trajectory.turns() {
        trajectory.push(put_turn(transaction, turn)?.id);
    }
    let user_actions = put_user_actions(transaction, &snapshot.user_actions)?;
    let manifest = SnapshotManifest {
        workspace_root: snapshot.workspace_root.clone(),
        profile_identity: snapshot.profile_identity.clone(),
        messages: messages.clone(),
        knowledge: knowledge.clone(),
        trace: trace.clone(),
        trajectory: trajectory.clone(),
        user_actions: user_actions.clone(),
        turns: snapshot.turns,
        state: snapshot.state,
    };
    let mut links = messages;
    links.push(knowledge);
    links.extend(trace);
    links.extend(trajectory);
    links.extend(user_actions);
    put_typed(
        transaction,
        "ansi.agent_checkpoint",
        "ansi.agent_checkpoint.v1",
        &manifest,
        links,
    )
}

fn get_snapshot(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<CodingAgentSnapshot, ReplBackendError> {
    let manifest = get_typed::<SnapshotManifest>(
        store,
        id,
        "ansi.agent_checkpoint",
        "ansi.agent_checkpoint.v1",
    )?;
    let messages = get_values(
        store,
        &manifest.messages,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )?;
    let conversation = if messages.is_empty() {
        Conversation::empty()
    } else {
        Conversation::from_messages(messages).map_err(session_encode_error)?
    };
    let knowledge = get_typed::<KnowledgeState>(
        store,
        &manifest.knowledge,
        "ansi.knowledge_state",
        "ansi.knowledge_state.v1",
    )?;
    let trace = get_values(
        store,
        &manifest.trace,
        "ansi.coding_trace_event",
        "ansi.coding_trace_event.v1",
    )?;
    let mut turns = Vec::new();
    for turn in &manifest.trajectory {
        turns.push(get_turn(store, turn)?);
    }
    let user_actions = get_user_actions(store, &manifest.user_actions)?;
    Ok(CodingAgentSnapshot {
        workspace_root: manifest.workspace_root,
        profile_identity: manifest.profile_identity,
        conversation,
        knowledge,
        trace,
        trajectory: Trajectory { turns },
        user_actions,
        turns: manifest.turns,
        state: manifest.state,
    })
}

fn put_turn(
    transaction: &StoreTransaction<'_>,
    trace: &TurnTrace,
) -> Result<TurnArtifacts, ReplBackendError> {
    let contract = put_typed(
        transaction,
        "ansi.action_contract",
        "ansi.action_contract.v2",
        &trace.contract,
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
        conversation: trace.conversation.clone(),
        workspace_revision: trace.workspace_revision.clone(),
        contract: contract.clone(),
        surface: surface.clone(),
        constraint_mode: trace.constraint_mode,
        request_metadata: trace.request_metadata.clone(),
        assistant_message_index: trace.assistant_message_index,
        actions: actions.clone(),
        observations: observations.clone(),
        executions: execution_ids.clone(),
        usage: trace.usage.clone(),
        timing: trace.timing.clone(),
    };
    let mut links = vec![contract.clone()];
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
        contract,
        surface,
        executions,
    })
}

fn get_turn(store: &ContentStore, id: &ObjectId) -> Result<TurnTrace, ReplBackendError> {
    let manifest = get_typed::<TurnManifest>(store, id, "ansi.turn_trace", "ansi.turn_trace.v1")?;
    let contract = get_action_contract(store, &manifest.contract)?;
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
        conversation: manifest.conversation,
        workspace_revision: manifest.workspace_revision,
        contract,
        surface,
        constraint_mode: manifest.constraint_mode,
        request_metadata: manifest.request_metadata,
        assistant_message_index: manifest.assistant_message_index,
        actions,
        observations,
        executions,
        usage: manifest.usage,
        timing: manifest.timing,
    })
}

fn put_messages(
    transaction: &StoreTransaction<'_>,
    messages: &[ConversationMessage],
) -> Result<Vec<ObjectId>, ReplBackendError> {
    put_values(
        transaction,
        messages,
        "ansi.conversation_message",
        "ansi.conversation_message.v1",
    )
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
    system_prompt: &str,
    conversation: &[ObjectId],
    turn: &TurnArtifacts,
) -> Result<(), ReplBackendError> {
    let system = put_typed(
        transaction,
        "ansi.system_prompt",
        "ansi.system_prompt.v1",
        &system_prompt,
        Vec::new(),
    )?;
    let message_count = turn.trace.conversation.message_count();
    if message_count > conversation.len() {
        return Err(session_error(
            "turn conversation prefix exceeds session history",
        ));
    }
    let prefix_messages = conversation[..message_count].to_vec();
    let prefix = put_typed(
        transaction,
        "ansi.conversation_prefix",
        "ansi.conversation_prefix.v1",
        &turn.trace.conversation,
        prefix_messages,
    )?;
    let surface = put_typed(
        transaction,
        "ansi.model_surface",
        "ansi.model_surface.v1",
        &turn.surface,
        turn.surface.clone(),
    )?;
    let options = put_typed(
        transaction,
        "ansi.model_request_options",
        "ansi.model_request_options.v1",
        turn.trace.request_metadata.options(),
        Vec::new(),
    )?;
    let inputs = vec![system, prefix, surface, options];
    let prompt = put_typed(
        transaction,
        "ansi.model_request",
        "ansi.model_request.v1",
        &json!({
            "model": turn.trace.request_metadata.model(),
            "provider": turn.trace.request_metadata.provider(),
        }),
        inputs.clone(),
    )?;
    let mut derivation_inputs = inputs.clone();
    derivation_inputs.push(turn.contract.clone());
    put_derivation(
        transaction,
        "PromptCompilation:v1",
        prompt.clone(),
        derivation_inputs,
        &json!({
            "constraint_mode": turn.trace.constraint_mode,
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
        vec![prompt],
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

fn get_action_contract(
    store: &ContentStore,
    id: &ObjectId,
) -> Result<ActionContract, ReplBackendError> {
    let Some(object) = store.get_object(id).map_err(session_store_error)? else {
        return Err(session_error(format!("object {id} is missing")));
    };
    if object.kind() != "ansi.action_contract" {
        return Err(session_error(format!(
            "object {id} has kind {}, expected ansi.action_contract",
            object.kind()
        )));
    }
    match object.schema() {
        "ansi.action_contract.v1" | "ansi.action_contract.v2" => {
            object.decode_cbor().map_err(session_store_error)
        }
        schema => Err(session_error(format!(
            "object {id} has schema {schema}, expected ansi.action_contract.v1 or ansi.action_contract.v2"
        ))),
    }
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

fn io_session_error(error: std::io::Error) -> ReplBackendError {
    session_error(error.to_string())
}

fn session_store_error(error: StoreError) -> ReplBackendError {
    session_error(error.to_string())
}

fn session_encode_error(error: impl std::fmt::Display) -> ReplBackendError {
    session_error(format!("cannot decode session value: {error}"))
}

fn session_error(message: impl Into<String>) -> ReplBackendError {
    ReplBackendError::Session {
        message: message.into(),
    }
}
