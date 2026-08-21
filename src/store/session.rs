//! Persists the REPL event graph through content-addressed SQLite objects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::provider::conversation::ConversationMessage;
use crate::provider::model::{ModelRequestMetadata, ModelTiming, ModelToolDefinition, ModelUsage};
use crate::runtime::agent::{AgentState, UserActionTrace, UserShellInvocation};
use crate::runtime::session::SessionEvent;
use crate::runtime::trajectory::TurnTrace;
use crate::semantic::domain::ActionDomain;
use crate::semantic::refs::WorkspaceRevision;
use crate::store::content::{
    ContentStore, Derivation, ObjectId, StoreError, StoreTransaction, StoredObject,
};
use crate::surface::compiler::SchemaConstraintMode;

use crate::repl::log::{ReplLogEntry, SessionEventId, SessionInput, SessionLog};
use crate::repl::{ReplBackendError, ReplOutput};

const FORMAT_VERSION: &str = "2";
const FORMAT_SETTING: &str = "ansi.session_store.version";
const WORKSPACE_NAMESPACE_DOMAIN: &str = "ansi 2026-08 session workspace namespace";

const ROOT_KIND: &str = "ansi.session_root";
const ROOT_SCHEMA: &str = "ansi.session_root.v2";
const EVENT_KIND: &str = "ansi.session_event";
const EVENT_SCHEMA: &str = "ansi.session_event.v1";
const JOURNAL_EVENT_KIND: &str = "ansi.agent_session_event";
const JOURNAL_EVENT_SCHEMA: &str = "ansi.agent_session_event.v1";

pub(crate) struct ContentSessionStore {
    store: ContentStore,
    namespace: SessionNamespace,
    root: ObjectId,
    event_ids: Vec<ObjectId>,
    conversations: Vec<Vec<ObjectId>>,
    heads: BTreeMap<String, ObjectId>,
    fully_loaded: bool,
}

#[derive(Clone, Copy)]
enum SessionLoad {
    Full,
    Catalog,
}

#[derive(Clone, Copy)]
enum SessionSelection<'a> {
    Active,
    Fresh(&'a str),
    Named(&'a str),
}

struct SessionNamespace {
    workspace_root: PathBuf,
    root_setting: String,
    active_branch_setting: String,
    event_index: String,
    branch_prefix: String,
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
    MessageAppended(ObjectId),
    KnowledgeObserved(ObjectId),
    TraceAppended(ObjectId),
    TurnRecorded(ObjectId),
    UserActionRecorded(ObjectId),
    TurnStarted(usize),
    StateChanged(AgentState),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TurnManifest {
    turn: usize,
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

    pub(crate) fn open_fresh(
        path: &Path,
        workspace_root: &Path,
        session: &str,
    ) -> Result<(Self, SessionLog), ReplBackendError> {
        Self::open_with(
            path,
            workspace_root,
            SessionLoad::Catalog,
            SessionSelection::Fresh(session),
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
        let version = store.setting(FORMAT_SETTING).map_err(session_store_error)?;
        match version.as_deref() {
            None => {}
            Some(FORMAT_VERSION) => {}
            Some(version) => {
                return Err(session_error(format!(
                    "unsupported SQLite session-store version {version}; expected {FORMAT_VERSION}"
                )));
            }
        };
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
            (None, SessionSelection::Active | SessionSelection::Fresh(_)) => {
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
            SessionSelection::Fresh(session) => session.to_owned(),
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
            SessionSelection::Fresh(_session)
                if branches.insert(active_branch.clone(), None).is_some() =>
            {
                return Err(session_error(format!(
                    "generated session id {active_branch} already exists"
                )));
            }
            SessionSelection::Active | SessionSelection::Fresh(_) | SessionSelection::Named(_) => {}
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

    pub(crate) fn persist(
        &mut self,
        log: &SessionLog,
        system_prompt: &str,
    ) -> Result<(), ReplBackendError> {
        if log.event_offset > self.event_ids.len() {
            return Err(session_error("session log cannot discard persisted events"));
        }
        let persisted_events = self.event_ids.len() - log.event_offset;
        if log.events.len() < persisted_events {
            return Err(session_error("session log cannot discard persisted events"));
        }
        let mut event_ids = self.event_ids.clone();
        let mut conversations = self.conversations.clone();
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
        transaction.commit().map_err(session_store_error)?;
        self.event_ids = event_ids;
        self.conversations = conversations;
        self.heads = heads;
        Ok(())
    }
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
            "version": 2,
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
    let (manifest, links, message, turn) = match event {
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
            )
        }
        SessionEvent::TurnRecorded(trace) => {
            let artifacts = put_turn(transaction, trace)?;
            (
                JournalEventManifest::TurnRecorded(artifacts.id.clone()),
                vec![artifacts.id.clone()],
                None,
                Some(artifacts),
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
            )
        }
        SessionEvent::TurnStarted(turn) => (
            JournalEventManifest::TurnStarted(*turn),
            Vec::new(),
            None,
            None,
        ),
        SessionEvent::StateChanged(state) => (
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
) -> Result<(Vec<SessionEvent>, Vec<ObjectId>), ReplBackendError> {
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
            JournalEventManifest::TurnStarted(turn) => SessionEvent::TurnStarted(turn),
            JournalEventManifest::StateChanged(state) => SessionEvent::StateChanged(state),
        };
        events.push(event);
    }
    Ok((events, messages))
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
        surface,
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
    derivation_inputs.push(turn.action_domain.clone());
    put_derivation(
        transaction,
        "PromptCompilation:v1",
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
