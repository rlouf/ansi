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
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::provider::conversation::{Conversation, ConversationCursor, ConversationMessage};
use crate::provider::model::{
    ModelOutput, ModelRequest, ModelRequestMetadata, ModelRequestMode, ModelTiming,
    ModelToolDefinition, ModelUsage, ProviderResponseArtifact,
};
use crate::runtime::agent::{AgentState, UserActionTrace, UserShellInvocation};
use crate::runtime::context::{ContextTransform, ContextTransformId, StructuralTrimAction};
use crate::runtime::session::{
    PersistedEffectPhase, PersistedProjectionFact, RuntimeCheckpoint, SessionEvent,
};
use crate::runtime::trajectory::{
    ActionExecution, ModelAttempt, ModelAttemptId, ModelFailure, ModelOutputId, ModelOutputRecord,
    ModelResponse, ResponseProjection,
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

const FORMAT_VERSION: &str = "6";
const FORMAT_SETTING: &str = "ansi.session_store.version";
const WORKSPACE_NAMESPACE_DOMAIN: &str = "ansi 2026-08 session workspace namespace";
const ROOT_MANIFEST_VERSION: u64 = 6;
const LEASE_ID_DOMAIN: &str = "ansi 2026-08 session writer lease";

const ROOT_KIND: &str = "ansi.session_root";
const ROOT_SCHEMA: &str = "ansi.session_root.v6";
const EVENT_KIND: &str = "ansi.session_event";
const EVENT_SCHEMA: &str = "ansi.session_event.v2";
const METADATA_KIND: &str = "ansi.session_metadata";
const METADATA_SCHEMA: &str = "ansi.session_metadata.v1";
const JOURNAL_EVENT_KIND: &str = "ansi.agent_session_event";
const JOURNAL_EVENT_SCHEMA: &str = "ansi.agent_session_event.v4";

const CONVERSATION_PREFIX_SCHEMA: &str = "ansi.conversation_prefix.v2";
const MODEL_REQUEST_SCHEMA: &str = "ansi.model_request.v3";
const MODEL_ATTEMPT_SCHEMA: &str = "ansi.model_attempt.v3";
const ACTION_DOMAIN_SCHEMA: &str = "ansi.action_domain.v2";
const MODEL_OUTPUT_SCHEMA: &str = "ansi.model_output.v1";
const MODEL_FAILURE_SCHEMA: &str = "ansi.model_failure.v2";
const PROVIDER_RESPONSE_SCHEMA: &str = "ansi.provider_response.v1";
const OBSERVATION_SCHEMA: &str = "ansi.observation.v2";
const ACTION_EXECUTION_SCHEMA: &str = "ansi.action_execution.v3";
const CONTEXT_TRANSFORM_SCHEMA: &str = "ansi.context_transform.v2";
const SKILL_RESOURCE_READ_SCHEMA: &str = "ansi.skill_resource_read.v2";
const WRITER_LEASE_KIND: &str = "ansi.session_writer_lease";
const WRITER_LEASE_SCHEMA: &str = "ansi.session_writer_lease.v1";
const RUNTIME_CHECKPOINT_KIND: &str = "ansi.runtime_checkpoint";
const RUNTIME_CHECKPOINT_SCHEMA: &str = "ansi.runtime_checkpoint.v1";

static LEASE_NONCE: AtomicU64 = AtomicU64::new(0);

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
    path: PathBuf,
    namespace: SessionNamespace,
    root: ObjectId,
    event_high_water: usize,
    heads: BTreeMap<String, ObjectId>,
    metadata: BTreeMap<String, SessionMetadata>,
    metadata_heads: BTreeMap<String, ObjectId>,
    write_guard: Option<SessionWriteGuard>,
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
    store: ContentSessionStore,
}

impl SessionSnapshot {
    pub(crate) fn entry_events(
        &self,
        id: TranscriptEventId,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.store.load_entry_events(id)
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LeaseId(String);

impl LeaseId {
    fn new() -> Self {
        let nanos = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos(),
            Err(_error) => 0,
        };
        let nonce = LEASE_NONCE.fetch_add(1, AtomicOrdering::Relaxed);
        let identity = format!("{nanos}:{}:{nonce}", std::process::id());
        let mut hasher = blake3::Hasher::new_derive_key(LEASE_ID_DOMAIN);
        hasher.update(identity.as_bytes());
        Self(hasher.finalize().to_hex().to_string())
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn validate(&self) -> Result<(), SessionError> {
        if self.0.len() != 64 {
            return Err(session_error("session writer lease owner is invalid"));
        }
        for byte in self.0.bytes() {
            if !byte.is_ascii_hexdigit() {
                return Err(session_error("session writer lease owner is invalid"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SessionWriterLeaseManifest {
    owner: LeaseId,
    session: String,
    base_head: ObjectId,
    branch_exists: bool,
    reserved_event: Option<TranscriptEventId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuntimeCheckpointManifest {
    owner: LeaseId,
    branch_head: ObjectId,
    base_cursor: usize,
    input: SessionInput,
    turn: Option<u64>,
    journal: Vec<ObjectId>,
}

struct SessionWriteGuard {
    owner: LeaseId,
    session: String,
    base_head: ObjectId,
    branch_exists: bool,
    reserved_event: Option<TranscriptEventId>,
    lease_ref: String,
    lease_object: ObjectId,
    checkpoint_ref: String,
    checkpoint_object: Option<ObjectId>,
    checkpoint_base_cursor: Option<usize>,
    input: Option<SessionInput>,
    turn: Option<u64>,
    _lock: SessionLock,
}

impl SessionWriteGuard {
    fn manifest(&self) -> SessionWriterLeaseManifest {
        SessionWriterLeaseManifest {
            owner: self.owner.clone(),
            session: self.session.clone(),
            base_head: self.base_head.clone(),
            branch_exists: self.branch_exists,
            reserved_event: self.reserved_event,
        }
    }
}

struct SessionLock(File);

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _unlock_result = fs2::FileExt::unlock(&self.0);
    }
}

pub(crate) struct RecoveredSessionWrite {
    pub(crate) session: String,
    pub(crate) base_cursor: usize,
    pub(crate) input: SessionInput,
    pub(crate) turn: Option<u64>,
    pub(crate) events: Vec<SessionEvent>,
    pub(crate) event_id: TranscriptEventId,
}

pub(crate) struct SessionWriteReservation {
    pub(crate) event: Option<TranscriptEventId>,
    pub(crate) event_high_water: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionRootManifest {
    version: u64,
    workspace_root: PathBuf,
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
    event_high_water: String,
    branch_prefix: String,
    writer_prefix: String,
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
            event_high_water: format!("{prefix}.event_high_water"),
            branch_prefix: format!("session/{identity}/"),
            writer_prefix: format!("writer/{identity}/"),
            metadata_prefix: format!("session-metadata/{identity}/"),
            checkpoint_prefix: format!("checkpoint/{identity}/"),
        }
    }
}

fn load_event_high_water(
    store: &ContentStore,
    namespace: &SessionNamespace,
) -> Result<usize, SessionError> {
    let value = store
        .setting(&namespace.event_high_water)
        .map_err(session_store_error)?;
    let Some(value) = value else {
        return Err(session_error("workspace event high-water is missing"));
    };
    parse_event_high_water(&value)
}

fn parse_event_high_water(value: &str) -> Result<usize, SessionError> {
    value
        .parse()
        .map_err(|error| session_error(format!("workspace event high-water is invalid: {error}")))
}

fn acquire_session_lock(
    store_path: &Path,
    namespace: &SessionNamespace,
    session: &str,
) -> Result<SessionLock, SessionError> {
    let parent = store_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = store_path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("sessions.sqlite"))
        .to_string_lossy();
    let directory = parent.join(format!(".{file_name}.locks"));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(&directory).map_err(|error| {
        session_error(format!(
            "could not create session lock directory {}: {error}",
            directory.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
            session_error(format!(
                "could not secure session lock directory {}: {error}",
                directory.display()
            ))
        })?;
    }
    let mut hasher = blake3::Hasher::new_derive_key(LEASE_ID_DOMAIN);
    hasher.update(namespace.workspace_root.to_string_lossy().as_bytes());
    hasher.update(&[0]);
    hasher.update(session.as_bytes());
    let name = hasher.finalize().to_hex();
    let path = directory.join(format!("{name}.lock"));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let lock = options.open(&path).map_err(|error| {
        session_error(format!(
            "could not open session lock {}: {error}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                session_error(format!(
                    "could not secure session lock {}: {error}",
                    path.display()
                ))
            })?;
    }
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Err(session_error(format!(
                "session {session} is already in use by another writer"
            )));
        }
        return Err(session_error(format!(
            "could not lock session {}: {error}",
            path.display()
        )));
    }
    Ok(SessionLock(lock))
}

fn validate_writer_lease(
    transaction: &StoreTransaction<'_>,
    namespace: &SessionNamespace,
    lease_ref: &str,
    lease_object: &ObjectId,
    expected: &SessionWriterLeaseManifest,
) -> Result<(), SessionError> {
    let stored_lease = transaction
        .ref_target(lease_ref)
        .map_err(session_store_error)?;
    if stored_lease.as_ref() != Some(lease_object) {
        return Err(session_error("session writer lease changed concurrently"));
    }
    let stored = get_typed_from_transaction::<SessionWriterLeaseManifest>(
        transaction,
        lease_object,
        WRITER_LEASE_KIND,
        WRITER_LEASE_SCHEMA,
    )?;
    if stored != *expected {
        return Err(session_error("session writer lease manifest changed"));
    }
    let branch_head = transaction
        .ref_target(&format!("{}{}", namespace.branch_prefix, expected.session))
        .map_err(session_store_error)?;
    let expected_head = expected.branch_exists.then_some(&expected.base_head);
    if branch_head.as_ref() != expected_head {
        return Err(session_error(
            "session branch moved after its writer lease was acquired",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EventManifest {
    id: TranscriptEventId,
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
    ModelOutputReceived(ObjectId),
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
    output_id: ModelOutputId,
    output: ObjectId,
    message: ObjectId,
    projection: ResponseProjection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelOutputManifest {
    id: ModelOutputId,
    attempt_id: ModelAttemptId,
    message: ObjectId,
    usage: Option<ModelUsage>,
    timing: Option<ModelTiming>,
    provider_response: Option<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActionExecutionManifest {
    attempt_id: ModelAttemptId,
    tool_call_id: String,
    action: ObjectId,
    observations: Vec<ObjectId>,
    refresh_error: Option<String>,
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
    output_id: ModelOutputId,
    output: ObjectId,
    message: ObjectId,
    projection: ResponseProjection,
}

struct ModelOutputArtifacts {
    id: ModelOutputId,
    attempt_id: ModelAttemptId,
    object: ObjectId,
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

enum JournalEventArtifacts {
    Plain,
    ModelAttempt {
        attempt_id: ModelAttemptId,
        object: ObjectId,
    },
    ModelOutput(ModelOutputArtifacts),
    ModelFailure {
        attempt_id: ModelAttemptId,
        output_id: Option<ModelOutputId>,
        object: ObjectId,
    },
    ModelResponse(ModelResponseArtifacts),
    ActionExecution(ExecutionArtifacts),
    ToolResult {
        message: ObjectId,
        tool_call_id: String,
    },
}

struct SessionPersistDelta {
    event_high_water: usize,
    active_head: ObjectId,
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
            (Some(root), _selection) => load_root(&store, root, &namespace)?,
            (None, SessionSelection::Named(session)) => {
                return Err(session_error(format!(
                    "session {session} does not exist in this workspace"
                )));
            }
            (None, SessionSelection::Active | SessionSelection::Fresh { id: _, name: _ }) => {
                initialize_scope(&mut store, &namespace)?
            }
        };
        let event_high_water = load_event_high_water(&store, &namespace)?;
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
                let lease_ref = format!("{}{session}", namespace.writer_prefix);
                let lease = store.ref_target(&lease_ref).map_err(session_store_error)?;
                if !heads.contains_key(session) && lease.is_none() {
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
            SessionSelection::Named(_) if !branches.contains_key(&active_branch) => {
                branches.insert(active_branch.clone(), None);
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
        let persisted_event_count = u64::try_from(event_high_water)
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
                path: path.to_path_buf(),
                namespace,
                root,
                event_high_water,
                heads,
                metadata,
                metadata_heads,
                write_guard: None,
            },
            log,
        ))
    }

    pub(crate) fn begin_write(
        &mut self,
        session: &str,
        input: Option<SessionInput>,
        turn: Option<u64>,
    ) -> Result<SessionWriteReservation, SessionError> {
        if self.write_guard.is_some() {
            return Err(session_error(
                "a session write is already active and must be retried or recovered",
            ));
        }
        let lock = acquire_session_lock(&self.path, &self.namespace, session)?;
        let expected = self.heads.get(session).cloned();
        let branch_exists = expected.is_some();
        let base_head = expected.clone().unwrap_or_else(|| self.root.clone());
        let owner = LeaseId::new();
        let lease_ref = format!("{}{session}", self.namespace.writer_prefix);
        let checkpoint_ref = format!(
            "{}{session}/{}/active",
            self.namespace.checkpoint_prefix,
            owner.as_str()
        );
        let transaction = self.store.transaction().map_err(session_store_error)?;
        let stored_event_high_water = transaction
            .setting(&self.namespace.event_high_water)
            .map_err(session_store_error)?;
        let Some(stored_event_high_water) = stored_event_high_water else {
            return Err(session_error("workspace event high-water is missing"));
        };
        let stored_event_high_water = parse_event_high_water(&stored_event_high_water)?;
        let reserves_event = input.is_some();
        let event_high_water = match reserves_event {
            true => stored_event_high_water
                .checked_add(1)
                .ok_or_else(|| session_error("too many session events"))?,
            false => stored_event_high_water,
        };
        let reserved_event = match reserves_event {
            true => {
                let id = u64::try_from(event_high_water)
                    .map_err(|error| session_error(format!("too many session events: {error}")))?;
                Some(TranscriptEventId(id))
            }
            false => None,
        };
        let actual = transaction
            .ref_target(&format!("{}{session}", self.namespace.branch_prefix))
            .map_err(session_store_error)?;
        if actual != expected {
            return Err(session_error(format!(
                "session {session} moved concurrently; reopen the session"
            )));
        }
        let active_lease = transaction
            .ref_target(&lease_ref)
            .map_err(session_store_error)?;
        if active_lease.is_some() {
            return Err(session_error(format!(
                "session {session} has an abandoned writer lease that must be recovered"
            )));
        }
        let manifest = SessionWriterLeaseManifest {
            owner: owner.clone(),
            session: session.to_owned(),
            base_head: base_head.clone(),
            branch_exists,
            reserved_event,
        };
        let lease_object = put_typed(
            &transaction,
            WRITER_LEASE_KIND,
            WRITER_LEASE_SCHEMA,
            &manifest,
            vec![base_head.clone()],
        )?;
        transaction
            .move_ref(&lease_ref, None, &lease_object)
            .map_err(session_store_error)?;
        if transaction
            .setting(&self.namespace.active_branch_setting)
            .map_err(session_store_error)?
            .is_none()
        {
            transaction
                .set_setting(&self.namespace.active_branch_setting, session)
                .map_err(session_store_error)?;
        }
        transaction
            .set_setting(
                &self.namespace.event_high_water,
                &event_high_water.to_string(),
            )
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)?;
        self.event_high_water = event_high_water;
        self.heads
            .entry(session.to_owned())
            .or_insert_with(|| self.root.clone());
        self.write_guard = Some(SessionWriteGuard {
            owner,
            session: session.to_owned(),
            base_head,
            branch_exists,
            reserved_event,
            lease_ref,
            lease_object,
            checkpoint_ref,
            checkpoint_object: None,
            checkpoint_base_cursor: None,
            input,
            turn,
            _lock: lock,
        });
        let event_high_water = u64::try_from(event_high_water)
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        Ok(SessionWriteReservation {
            event: reserved_event,
            event_high_water,
        })
    }

    pub(crate) fn recover_abandoned_write(
        &mut self,
        session: &str,
    ) -> Result<Option<RecoveredSessionWrite>, SessionError> {
        if self.write_guard.is_some() {
            return Err(session_error("a session write is already active"));
        }
        let lease_ref = format!("{}{session}", self.namespace.writer_prefix);
        let lease_object = self
            .store
            .ref_target(&lease_ref)
            .map_err(session_store_error)?;
        let checkpoint_prefix = format!("{}{session}/", self.namespace.checkpoint_prefix);
        let checkpoints = self
            .store
            .refs(&checkpoint_prefix)
            .map_err(session_store_error)?;
        let Some(lease_object) = lease_object else {
            if checkpoints.is_empty() {
                return Ok(None);
            }
            return Err(session_error(
                "runtime checkpoint exists without a session writer lease",
            ));
        };
        let manifest = get_typed::<SessionWriterLeaseManifest>(
            &self.store,
            &lease_object,
            WRITER_LEASE_KIND,
            WRITER_LEASE_SCHEMA,
        )?;
        let expected_lease = manifest.clone();
        let SessionWriterLeaseManifest {
            owner,
            session: stored_session,
            base_head,
            branch_exists,
            reserved_event,
        } = manifest;
        owner.validate()?;
        if stored_session != session {
            return Err(session_error(
                "session writer lease ref does not match its manifest",
            ));
        }
        let lock = acquire_session_lock(&self.path, &self.namespace, session)?;
        let branch_ref = format!("{}{session}", self.namespace.branch_prefix);
        let branch_head = self
            .store
            .ref_target(&branch_ref)
            .map_err(session_store_error)?;
        let expected_head = branch_exists.then_some(&base_head);
        if branch_head.as_ref() != expected_head {
            return Err(session_error(
                "abandoned session writer base head does not match the branch",
            ));
        }
        let checkpoint_ref = format!(
            "{}{session}/{}/active",
            self.namespace.checkpoint_prefix,
            owner.as_str()
        );
        if checkpoints.is_empty() {
            let transaction = self.store.transaction().map_err(session_store_error)?;
            validate_writer_lease(
                &transaction,
                &self.namespace,
                &lease_ref,
                &lease_object,
                &expected_lease,
            )?;
            transaction
                .delete_ref(&lease_ref, &lease_object)
                .map_err(session_store_error)?;
            transaction.commit().map_err(session_store_error)?;
            drop(lock);
            return Ok(None);
        }
        let [(stored_checkpoint_ref, checkpoint_object)] = checkpoints.as_slice() else {
            return Err(session_error(
                "multiple runtime checkpoints require manual repair",
            ));
        };
        if stored_checkpoint_ref != &checkpoint_ref {
            return Err(session_error(
                "runtime checkpoint owner does not match the session writer lease",
            ));
        }
        let checkpoint = get_typed::<RuntimeCheckpointManifest>(
            &self.store,
            checkpoint_object,
            RUNTIME_CHECKPOINT_KIND,
            RUNTIME_CHECKPOINT_SCHEMA,
        )?;
        let RuntimeCheckpointManifest {
            owner: checkpoint_owner,
            branch_head: checkpoint_head,
            base_cursor,
            input,
            turn,
            journal,
        } = checkpoint;
        if checkpoint_owner != owner || checkpoint_head != base_head {
            return Err(session_error(
                "runtime checkpoint does not match its session writer lease",
            ));
        }
        let events = get_journal_events(&self.store, &journal)?;
        let Some(event_id) = reserved_event else {
            return Err(session_error(
                "recoverable session writer lease must reserve one transcript event",
            ));
        };
        self.write_guard = Some(SessionWriteGuard {
            owner,
            session: session.to_owned(),
            base_head,
            branch_exists,
            reserved_event: Some(event_id),
            lease_ref,
            lease_object,
            checkpoint_ref,
            checkpoint_object: Some(checkpoint_object.clone()),
            checkpoint_base_cursor: Some(base_cursor),
            input: Some(input.clone()),
            turn,
            _lock: lock,
        });
        Ok(Some(RecoveredSessionWrite {
            session: session.to_owned(),
            base_cursor,
            input,
            turn,
            events,
            event_id,
        }))
    }

    pub(crate) fn load_entry_events(
        &self,
        event: TranscriptEventId,
    ) -> Result<Vec<SessionEvent>, SessionError> {
        self.validate_persisted_event(event)?;
        let id = indexed_event_object(&self.store, &self.namespace.event_index, event)?;
        let manifest = get_event_manifest(&self.store, &id)?;
        let EventManifest {
            id: _id,
            parent: _parent,
            turn: _turn,
            input: _input,
            output: _output,
            journal,
        } = manifest;
        get_journal_events(&self.store, &journal)
    }

    #[cfg(test)]
    pub(crate) fn replay_lineage<E>(
        &self,
        head: Option<TranscriptEventId>,
        mut apply: impl FnMut(&[SessionEvent]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<SessionError>,
    {
        let Some(head) = head else {
            return Ok(());
        };
        self.validate_persisted_event(head).map_err(E::from)?;
        let head = indexed_event_object(&self.store, &self.namespace.event_index, head)
            .map_err(E::from)?;
        let journals = load_event_lineage_journal_ids(
            &self.store,
            &self.namespace.event_index,
            &head,
            &self.root,
        )
        .map_err(E::from)?;
        for journal in &journals {
            let events = get_journal_events(&self.store, journal).map_err(E::from)?;
            #[cfg(test)]
            let _live = ReplayJournalGuard::begin();
            apply(&events)?;
        }
        Ok(())
    }

    pub(crate) fn replay_projection_lineage<E>(
        &self,
        head: Option<TranscriptEventId>,
        mut apply: impl FnMut(&[PersistedProjectionFact]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<SessionError>,
    {
        let Some(head) = head else {
            return Ok(());
        };
        self.validate_persisted_event(head).map_err(E::from)?;
        let head = indexed_event_object(&self.store, &self.namespace.event_index, head)
            .map_err(E::from)?;
        let journals = load_event_lineage_journal_ids(
            &self.store,
            &self.namespace.event_index,
            &head,
            &self.root,
        )
        .map_err(E::from)?;
        for journal in &journals {
            let facts = get_persisted_projection_facts(&self.store, journal).map_err(E::from)?;
            #[cfg(test)]
            let _guard = ReplayJournalGuard::begin();
            apply(&facts)?;
        }
        Ok(())
    }

    pub(crate) fn validate_projection_lineage(
        &self,
        head: Option<TranscriptEventId>,
    ) -> Result<(), SessionError> {
        let mut projection = crate::runtime::session::SessionProjection::from_parts(
            Conversation::empty(),
            crate::semantic::knowledge::KnowledgeState::new(),
            Vec::new(),
            0,
            AgentState::AwaitingUser,
        );
        self.replay_projection_lineage(head, |facts| {
            for fact in facts {
                projection
                    .apply_persisted_fact(fact)
                    .map_err(|error| session_error(format!("invalid session replay: {error}")))?;
            }
            Ok(())
        })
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
        let persisted_event_count = u64::try_from(self.event_high_water)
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
        let persisted_event_count = u64::try_from(self.event_high_water)
            .map_err(|error| session_error(format!("too many session events: {error}")))?;
        if log.persisted_event_count != persisted_event_count {
            return Err(session_error(
                "session log does not match the persisted event high-water",
            ));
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
        let Some(guard) = self.write_guard.as_ref() else {
            return Err(session_error("session persist has no active write guard"));
        };
        if guard.session != log.active_branch {
            return Err(session_error(
                "session persist branch does not match its write guard",
            ));
        }
        let guarded_session = guard.session.clone();
        let base_head = guard.base_head.clone();
        let branch_exists = guard.branch_exists;
        let lease_ref = guard.lease_ref.clone();
        let lease_object = guard.lease_object.clone();
        let reserved_event = guard.reserved_event;
        let checkpoint_ref = guard.checkpoint_ref.clone();
        let expected_checkpoint = guard.checkpoint_object.clone();
        let expected_lease = guard.manifest();
        let pending_event = match log.pending() {
            [] => None,
            [event] => Some(event.id),
            [_first, _second, ..] => {
                return Err(session_error(
                    "one session write cannot append multiple transcript events",
                ));
            }
        };
        if pending_event != reserved_event {
            return Err(session_error(
                "pending session event does not match the write reservation",
            ));
        }
        let persisted_boundary = match reserved_event {
            Some(event) => event_position(event)?,
            None => self.event_high_water,
        };
        let mut event_ids = Vec::new();
        let transaction = self.store.transaction().map_err(session_store_error)?;
        validate_writer_lease(
            &transaction,
            &self.namespace,
            &lease_ref,
            &lease_object,
            &expected_lease,
        )?;
        let stored_event_high_water = transaction
            .setting(&self.namespace.event_high_water)
            .map_err(session_store_error)?;
        let Some(stored_event_high_water) = stored_event_high_water else {
            return Err(session_error("workspace event high-water is missing"));
        };
        let stored_event_high_water = parse_event_high_water(&stored_event_high_water)?;
        if stored_event_high_water < self.event_high_water {
            return Err(session_error(
                "workspace event high-water moved behind an active reservation",
            ));
        }
        for event in log.pending() {
            let parent = parent_object_id(
                &transaction,
                &self.namespace.event_index,
                event.parent,
                persisted_boundary,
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
            let mut model_outputs = BTreeMap::new();
            let mut tool_calls = BTreeMap::new();
            for event in &event.agent_events {
                let (journal_event, artifacts) =
                    put_journal_event(&transaction, event, &attempts, &model_outputs)?;
                match &artifacts {
                    JournalEventArtifacts::Plain => {}
                    JournalEventArtifacts::ModelAttempt { attempt_id, object } => {
                        attempts.insert(attempt_id.clone(), object.clone());
                    }
                    JournalEventArtifacts::ModelOutput(output) => {
                        model_outputs.insert(output.id.clone(), output.object.clone());
                        let Some(attempt) = attempts.get(&output.attempt_id) else {
                            return Err(session_error("model output has no prepared attempt"));
                        };
                        put_model_output_provenance(&transaction, output, attempt)?;
                    }
                    JournalEventArtifacts::ModelFailure {
                        attempt_id,
                        output_id,
                        object,
                    } => {
                        let Some(attempt) = attempts.get(attempt_id) else {
                            return Err(session_error("model failure has no prepared attempt"));
                        };
                        let output = match output_id {
                            Some(output_id) => model_outputs.get(output_id),
                            None => None,
                        };
                        put_model_failure_provenance(&transaction, object, attempt, output)?;
                    }
                    JournalEventArtifacts::ModelResponse(response) => {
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
                    JournalEventArtifacts::ActionExecution(execution) => {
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
                    JournalEventArtifacts::ToolResult {
                        message,
                        tool_call_id,
                    } => {
                        let Some(call) = tool_calls.get(tool_call_id) else {
                            return Err(session_error(format!(
                                "tool result references unknown tool call {}",
                                tool_call_id
                            )));
                        };
                        put_tool_result_provenance(&transaction, message, call)?;
                    }
                }
                links.push(journal_event.clone());
                journal.push(journal_event);
            }
            let manifest = EventManifest {
                id: event.id,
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

        let Some(active_head) = log.branches.get(&guarded_session) else {
            return Err(session_error(
                "guarded session branch is missing from the log",
            ));
        };
        let active_head = parent_object_id(
            &transaction,
            &self.namespace.event_index,
            *active_head,
            persisted_boundary,
            &event_ids,
            &self.root,
        )?;
        if !branch_exists || active_head != base_head {
            let expected = branch_exists.then_some(&base_head);
            transaction
                .move_ref(
                    &format!("{}{}", self.namespace.branch_prefix, guarded_session),
                    expected,
                    &active_head,
                )
                .map_err(session_store_error)?;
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
        for (event, event_id) in log.pending().iter().zip(&event_ids) {
            let position = event_position(event.id)?;
            transaction
                .append_index(&self.namespace.event_index, position, event_id)
                .map_err(session_store_error)?;
        }
        let event_high_water = stored_event_high_water;
        transaction
            .set_setting(&self.namespace.active_branch_setting, &log.active_branch)
            .map_err(session_store_error)?;
        let stored_checkpoint = transaction
            .ref_target(&checkpoint_ref)
            .map_err(session_store_error)?;
        if stored_checkpoint != expected_checkpoint {
            return Err(session_error(
                "runtime checkpoint changed before the final session append",
            ));
        }
        if let Some(checkpoint) = expected_checkpoint {
            transaction
                .delete_ref(&checkpoint_ref, &checkpoint)
                .map_err(session_store_error)?;
        }
        transaction
            .delete_ref(&lease_ref, &lease_object)
            .map_err(session_store_error)?;
        let delta = SessionPersistDelta {
            event_high_water,
            active_head,
            metadata,
        };
        transaction.commit().map_err(session_store_error)?;
        let SessionPersistDelta {
            event_high_water,
            active_head,
            metadata,
        } = delta;
        self.event_high_water = event_high_water;
        self.heads.insert(guarded_session, active_head);
        if let Some((session, metadata, metadata_head)) = metadata {
            self.metadata.insert(session.clone(), metadata);
            self.metadata_heads.insert(session, metadata_head);
        }
        self.write_guard = None;
        Ok(())
    }

    pub(crate) fn checkpoint(
        &mut self,
        session: &str,
        checkpoint: &RuntimeCheckpoint,
    ) -> Result<(), SessionError> {
        let Some(guard) = self.write_guard.as_ref() else {
            return Err(session_error(
                "runtime checkpoint has no session write guard",
            ));
        };
        if guard.session != session {
            return Err(session_error(
                "runtime checkpoint session does not match its write guard",
            ));
        }
        let Some(input) = guard.input.clone() else {
            return Err(session_error(
                "runtime checkpoint write has no operation input",
            ));
        };
        if let Some(base_cursor) = guard.checkpoint_base_cursor
            && base_cursor != checkpoint.base_cursor()
        {
            return Err(session_error(
                "runtime checkpoint base cursor changed during one write",
            ));
        }
        let owner = guard.owner.clone();
        let base_head = guard.base_head.clone();
        let lease_ref = guard.lease_ref.clone();
        let lease_object = guard.lease_object.clone();
        let checkpoint_ref = guard.checkpoint_ref.clone();
        let expected_checkpoint = guard.checkpoint_object.clone();
        let expected_lease = guard.manifest();
        let turn = guard.turn;
        let transaction = self.store.transaction().map_err(session_store_error)?;
        validate_writer_lease(
            &transaction,
            &self.namespace,
            &lease_ref,
            &lease_object,
            &expected_lease,
        )?;
        let stored_checkpoint = transaction
            .ref_target(&checkpoint_ref)
            .map_err(session_store_error)?;
        if stored_checkpoint != expected_checkpoint {
            return Err(session_error(
                "runtime checkpoint changed concurrently during one write",
            ));
        }
        let mut journal = Vec::new();
        let mut attempts = BTreeMap::new();
        let mut model_outputs = BTreeMap::new();
        for event in checkpoint.events() {
            let (journal_event, artifacts) =
                put_journal_event(&transaction, event, &attempts, &model_outputs)?;
            match &artifacts {
                JournalEventArtifacts::ModelAttempt { attempt_id, object } => {
                    attempts.insert(attempt_id.clone(), object.clone());
                }
                JournalEventArtifacts::ModelOutput(output) => {
                    model_outputs.insert(output.id.clone(), output.object.clone());
                }
                JournalEventArtifacts::Plain
                | JournalEventArtifacts::ModelFailure {
                    attempt_id: _,
                    output_id: _,
                    object: _,
                }
                | JournalEventArtifacts::ModelResponse(_)
                | JournalEventArtifacts::ActionExecution(_)
                | JournalEventArtifacts::ToolResult {
                    message: _,
                    tool_call_id: _,
                } => {}
            }
            journal.push(journal_event);
        }
        let mut links = vec![base_head.clone()];
        links.extend(journal.iter().cloned());
        let manifest = RuntimeCheckpointManifest {
            owner,
            branch_head: base_head,
            base_cursor: checkpoint.base_cursor(),
            input,
            turn,
            journal,
        };
        let object = put_typed(
            &transaction,
            RUNTIME_CHECKPOINT_KIND,
            RUNTIME_CHECKPOINT_SCHEMA,
            &manifest,
            links,
        )?;
        transaction
            .move_ref(&checkpoint_ref, expected_checkpoint.as_ref(), &object)
            .map_err(session_store_error)?;
        transaction.commit().map_err(session_store_error)?;
        let Some(guard) = self.write_guard.as_mut() else {
            return Err(session_error("session write guard disappeared"));
        };
        guard.checkpoint_object = Some(object);
        guard.checkpoint_base_cursor = Some(checkpoint.base_cursor());
        Ok(())
    }

    pub(crate) fn checkpoints(&self, session: &str) -> Result<Vec<SessionEvent>, SessionError> {
        let prefix = format!("{}{session}/", self.namespace.checkpoint_prefix);
        let refs = self.store.refs(&prefix).map_err(session_store_error)?;
        if refs.len() > 1 {
            return Err(session_error(
                "multiple runtime checkpoints require manual repair",
            ));
        }
        let Some((name, id)) = refs.first() else {
            return Ok(Vec::new());
        };
        let manifest = get_typed::<RuntimeCheckpointManifest>(
            &self.store,
            id,
            RUNTIME_CHECKPOINT_KIND,
            RUNTIME_CHECKPOINT_SCHEMA,
        )?;
        let RuntimeCheckpointManifest {
            owner,
            branch_head: _branch_head,
            base_cursor: _base_cursor,
            input: _input,
            turn: _turn,
            journal,
        } = manifest;
        owner.validate()?;
        let expected = format!("{prefix}{}/active", owner.as_str());
        if name != &expected {
            return Err(session_error(
                "runtime checkpoint ref does not match its manifest owner",
            ));
        }
        get_journal_events(&self.store, &journal)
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
        if index >= self.event_high_water {
            return Err(session_error(format!(
                "session event {} is not persisted",
                event.0
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::provider::conversation::{AssistantMessage, Conversation, UserMessage};
    use crate::provider::model::{
        ModelOutput, ModelRequest, ModelRequestMetadata, ModelRequestMode, ProviderResponseArtifact,
    };
    use crate::runtime::agent::AgentState;
    use crate::runtime::context::{ContextTransform, Prompt};
    use crate::runtime::session::{RuntimeCheckpoint, SessionEvent};
    use crate::runtime::trajectory::{
        ModelAttempt, ModelOutputRecord, ModelResponse, ResponseProjection,
    };
    use crate::semantic::domain::derive_action_domain;
    use crate::semantic::knowledge::KnowledgeState;
    use crate::session::transcript::{SessionInput, SessionTranscript, TranscriptEventId};

    use super::{
        ContentSessionStore, ContentStore, EVENT_KIND, EVENT_SCHEMA, JOURNAL_EVENT_KIND,
        PersistedProjectionFact, RUNTIME_CHECKPOINT_KIND, RUNTIME_CHECKPOINT_SCHEMA,
        RuntimeCheckpointManifest, SessionNamespace, delete_session, get_event_manifest, get_typed,
        put_context_transform, put_typed, rebuild_store, replay_journal_metrics,
        reset_replay_journal_metrics, verify_store,
    };

    fn persist_transcript(store: &mut ContentSessionStore, log: &mut SessionTranscript) {
        if store.write_guard.is_none() {
            let event = log.pending().first();
            let input = event.map(|event| event.input.clone());
            let turn = event.and_then(|event| event.turn);
            let reservation = store.begin_write(&log.active_branch, input, turn).unwrap();
            log.persisted_event_count = reservation.event_high_water;
        }
        store.persist(log).unwrap();
    }

    #[test]
    fn new_workspace_uses_the_v6_root_and_zero_event_high_water() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();

        let (store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();

        let manifest = store.store.get_object(&store.root).unwrap().unwrap();
        assert_eq!(manifest.schema(), "ansi.session_root.v6");
        let manifest = manifest.decode_cbor::<serde_json::Value>().unwrap();
        assert_eq!(manifest.get("version"), Some(&serde_json::json!(6)));
        let connection = rusqlite::Connection::open(path).unwrap();
        let high_water = connection
            .query_row(
                "SELECT value FROM settings WHERE key LIKE '%.event_high_water'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        assert_eq!(high_water, "0");
    }

    #[test]
    fn cumulative_checkpoint_and_lease_clear_with_the_final_append() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let input = SessionInput::Text("hello".to_owned());
        let reservation = store
            .begin_write("main", Some(input.clone()), Some(1))
            .unwrap();
        log.persisted_event_count = reservation.event_high_water;
        let event = reservation.event.unwrap();
        let first = RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]);
        store.checkpoint("main", &first).unwrap();
        let events = vec![
            SessionEvent::TurnStarted(1),
            SessionEvent::StateChanged(AgentState::Running),
        ];
        let second = RuntimeCheckpoint::new(0, events.clone());
        store.checkpoint("main", &second).unwrap();

        let checkpoints = store
            .store
            .refs(&format!("{}main/", store.namespace.checkpoint_prefix))
            .unwrap();
        assert_eq!(checkpoints.len(), 1);
        let manifest = get_typed::<RuntimeCheckpointManifest>(
            &store.store,
            &checkpoints[0].1,
            RUNTIME_CHECKPOINT_KIND,
            RUNTIME_CHECKPOINT_SCHEMA,
        )
        .unwrap();
        assert_eq!(manifest.journal.len(), 2);
        log.append_reserved(event, input, Vec::new(), events, Some(1));
        store.persist(&log).unwrap();

        assert!(
            store
                .store
                .refs(&store.namespace.writer_prefix)
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .store
                .refs(&store.namespace.checkpoint_prefix)
                .unwrap()
                .is_empty()
        );
        assert!(store.write_guard.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn session_lock_directory_and_file_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
        store.begin_write("main", None, None).unwrap();

        let directory = root.path().join(".sessions.sqlite.locks");
        assert_eq!(
            std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let locks = std::fs::read_dir(&directory)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(locks.len(), 1);
        assert_eq!(
            locks[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn checkpoint_without_its_writer_lease_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
        store
            .begin_write(
                "main",
                Some(SessionInput::Text("interrupted".to_owned())),
                Some(1),
            )
            .unwrap();
        store
            .checkpoint(
                "main",
                &RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]),
            )
            .unwrap();
        let guard = store.write_guard.as_ref().unwrap();
        let lease_ref = guard.lease_ref.clone();
        let lease_object = guard.lease_object.clone();
        let transaction = store.store.transaction().unwrap();
        transaction.delete_ref(&lease_ref, &lease_object).unwrap();
        transaction.commit().unwrap();
        drop(store);

        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let error = match store.recover_abandoned_write(&log.active_branch) {
            Ok(_recovered) => panic!("orphaned checkpoint should be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("without a session writer lease"));
    }

    #[test]
    fn verification_rejects_a_checkpoint_without_its_writer_lease() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        store
            .begin_write(
                &log.active_branch,
                Some(SessionInput::Text("interrupted".to_owned())),
                Some(1),
            )
            .unwrap();
        store
            .checkpoint(
                &log.active_branch,
                &RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]),
            )
            .unwrap();
        let guard = store.write_guard.as_ref().unwrap();
        let lease_ref = guard.lease_ref.clone();
        let lease_object = guard.lease_object.clone();
        let transaction = store.store.transaction().unwrap();
        transaction.delete_ref(&lease_ref, &lease_object).unwrap();
        transaction.commit().unwrap();
        drop(store);

        let error = verify_store(&path).unwrap_err();
        assert!(error.to_string().contains("without a session writer lease"));
    }

    #[test]
    fn verification_accepts_one_valid_active_writer_lease() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        store
            .begin_write(
                &log.active_branch,
                Some(SessionInput::Text("pending".to_owned())),
                Some(1),
            )
            .unwrap();
        store
            .checkpoint(
                &log.active_branch,
                &RuntimeCheckpoint::new(
                    0,
                    vec![
                        SessionEvent::MessageAppended(
                            crate::provider::conversation::ConversationMessage::User(
                                UserMessage::new("pending"),
                            ),
                        ),
                        SessionEvent::StateChanged(AgentState::Running),
                        SessionEvent::TurnStarted(1),
                    ],
                ),
            )
            .unwrap();

        let report = verify_store(&path).unwrap();
        assert_eq!(report.workspaces, 1);
    }

    #[test]
    fn verification_rejects_a_causally_invalid_runtime_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        store
            .begin_write(
                &log.active_branch,
                Some(SessionInput::Text("pending".to_owned())),
                Some(1),
            )
            .unwrap();
        store
            .checkpoint(
                &log.active_branch,
                &RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]),
            )
            .unwrap();

        let error = verify_store(&path).unwrap_err();
        assert!(error.to_string().contains("invalid runtime checkpoint"));
    }

    #[test]
    fn verification_rejects_event_manifest_links_that_disagree_with_the_payload() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("one".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(1)],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        let original = store.heads.get("main").unwrap().clone();
        let manifest = get_event_manifest(&store.store, &original).unwrap();
        let transaction = store.store.transaction().unwrap();
        let replacement = put_typed(
            &transaction,
            EVENT_KIND,
            EVENT_SCHEMA,
            &manifest,
            Vec::new(),
        )
        .unwrap();
        transaction
            .replace_index(&store.namespace.event_index, &[(0, replacement.clone())])
            .unwrap();
        transaction
            .move_ref(
                &format!("{}main", store.namespace.branch_prefix),
                Some(&original),
                &replacement,
            )
            .unwrap();
        transaction.commit().unwrap();
        drop(store);

        let error = verify_store(&path).unwrap_err();
        assert!(error.to_string().contains("links disagree"));
    }

    #[test]
    fn verification_rejects_duplicate_runtime_turns_in_one_transcript_event() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("one".to_owned()),
            Vec::new(),
            vec![
                SessionEvent::MessageAppended(
                    crate::provider::conversation::ConversationMessage::User(UserMessage::new(
                        "one",
                    )),
                ),
                SessionEvent::StateChanged(AgentState::Running),
                SessionEvent::TurnStarted(1),
                SessionEvent::TurnStarted(2),
            ],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        drop(store);

        let error = verify_store(&path).unwrap_err();
        assert!(error.to_string().contains("runtime journal"));
    }

    #[test]
    fn verification_rejects_a_gap_in_transcript_turns() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("one".to_owned()),
            Vec::new(),
            vec![
                SessionEvent::MessageAppended(
                    crate::provider::conversation::ConversationMessage::User(UserMessage::new(
                        "one",
                    )),
                ),
                SessionEvent::StateChanged(AgentState::Running),
                SessionEvent::TurnStarted(1),
            ],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(
            SessionInput::Text("three".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(3)],
            Some(3),
        );
        persist_transcript(&mut store, &mut log);
        drop(store);

        let error = verify_store(&path).unwrap_err();
        assert!(error.to_string().contains("does not follow its parent"));
    }

    #[test]
    fn checkpoint_ref_with_the_wrong_owner_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
        store
            .begin_write(
                "main",
                Some(SessionInput::Text("interrupted".to_owned())),
                Some(1),
            )
            .unwrap();
        store
            .checkpoint(
                "main",
                &RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]),
            )
            .unwrap();
        let guard = store.write_guard.as_ref().unwrap();
        let checkpoint_ref = guard.checkpoint_ref.clone();
        let checkpoint_object = guard.checkpoint_object.clone().unwrap();
        let wrong_ref = format!(
            "{}main/{}/active",
            store.namespace.checkpoint_prefix,
            "0".repeat(64)
        );
        let transaction = store.store.transaction().unwrap();
        transaction
            .delete_ref(&checkpoint_ref, &checkpoint_object)
            .unwrap();
        transaction
            .move_ref(&wrong_ref, None, &checkpoint_object)
            .unwrap();
        transaction.commit().unwrap();
        drop(store);

        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let error = match store.recover_abandoned_write(&log.active_branch) {
            Ok(_recovered) => panic!("mismatched checkpoint owner should be rejected"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("owner does not match"));
    }

    #[test]
    fn abandoned_checkpoint_recovers_at_its_reserved_event_id() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let input = SessionInput::Text("interrupted".to_owned());
        let reservation = store
            .begin_write("main", Some(input.clone()), Some(1))
            .unwrap();
        let checkpoint = RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]);
        store.checkpoint("main", &checkpoint).unwrap();
        assert_eq!(reservation.event, Some(TranscriptEventId(1)));
        drop(store);

        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let recovered = store
            .recover_abandoned_write(&log.active_branch)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.event_id, TranscriptEventId(1));
        assert_eq!(recovered.input, input);
        assert_eq!(recovered.events, checkpoint.events());
        log.append_reserved(
            recovered.event_id,
            recovered.input,
            Vec::new(),
            recovered.events,
            recovered.turn,
        );
        store.persist(&log).unwrap();
        drop(store);

        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
        assert!(
            store
                .recover_abandoned_write(&log.active_branch)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn branchless_abandoned_session_can_be_selected_after_another_session_commits() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut first, _log) =
            ContentSessionStore::open_fresh_named(&path, &workspace, "first", None).unwrap();
        let reservation = first
            .begin_write(
                "first",
                Some(SessionInput::Text("interrupted".to_owned())),
                Some(1),
            )
            .unwrap();
        first
            .checkpoint(
                "first",
                &RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(1)]),
            )
            .unwrap();
        assert_eq!(reservation.event, Some(TranscriptEventId(1)));
        drop(first);

        let (mut second, mut second_log) =
            ContentSessionStore::open_fresh_named(&path, &workspace, "second", None).unwrap();
        let second_input = SessionInput::Text("second".to_owned());
        let reservation = second
            .begin_write("second", Some(second_input.clone()), Some(1))
            .unwrap();
        second_log.persisted_event_count = reservation.event_high_water;
        second_log.append_reserved(
            reservation.event.unwrap(),
            second_input,
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        second.persist(&second_log).unwrap();
        drop(second);

        let (mut first, mut first_log) =
            ContentSessionStore::open_named(&path, &workspace, "first").unwrap();
        let recovered = first.recover_abandoned_write("first").unwrap().unwrap();
        first_log.append_reserved(
            recovered.event_id,
            recovered.input,
            Vec::new(),
            recovered.events,
            recovered.turn,
        );
        first.persist(&first_log).unwrap();

        let content = ContentStore::open(&path).unwrap();
        let namespace = SessionNamespace::new(&workspace);
        assert_eq!(content.refs(&namespace.branch_prefix).unwrap().len(), 2);
        assert_eq!(
            content.index_entries(&namespace.event_index).unwrap().len(),
            2
        );
    }

    #[test]
    fn lease_without_checkpoint_clears_and_leaves_a_sparse_reservation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let reservation = store
            .begin_write("main", Some(SessionInput::Text("lost".to_owned())), Some(1))
            .unwrap();
        assert_eq!(reservation.event, Some(TranscriptEventId(1)));
        drop(store);

        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert!(
            store
                .recover_abandoned_write(&log.active_branch)
                .unwrap()
                .is_none()
        );
        let reservation = store
            .begin_write("main", Some(SessionInput::Text("next".to_owned())), Some(1))
            .unwrap();
        assert_eq!(reservation.event, Some(TranscriptEventId(2)));
    }

    #[test]
    fn unfinished_switch_and_fork_do_not_change_durable_selection_or_heads() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("other".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "other".to_owned();
        persist_transcript(&mut store, &mut log);
        log.active_branch = "main".to_owned();
        persist_transcript(&mut store, &mut log);

        store.begin_write("other", None, None).unwrap();
        assert_eq!(
            store
                .store
                .setting(&store.namespace.active_branch_setting)
                .unwrap()
                .as_deref(),
            Some("main")
        );
        drop(store);
        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert!(store.recover_abandoned_write("other").unwrap().is_none());
        assert_eq!(log.active_branch, "main");

        store.begin_write("fork", None, None).unwrap();
        assert!(
            store
                .store
                .ref_target(&format!("{}fork", store.namespace.branch_prefix))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .store
                .setting(&store.namespace.active_branch_setting)
                .unwrap()
                .as_deref(),
            Some("main")
        );
        drop(store);
        let (mut store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert!(store.recover_abandoned_write("fork").unwrap().is_none());
        assert_eq!(log.active_branch, "main");
        assert!(
            store
                .store
                .ref_target(&format!("{}fork", store.namespace.branch_prefix))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn distinct_sessions_reserve_and_persist_without_a_workspace_writer_lock() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut first, mut first_log) =
            ContentSessionStore::open_fresh_named(&path, &workspace, "first", None).unwrap();
        let (mut second, mut second_log) =
            ContentSessionStore::open_fresh_named(&path, &workspace, "second", None).unwrap();
        let first_input = SessionInput::Text("first".to_owned());
        let first_reservation = first
            .begin_write("first", Some(first_input.clone()), Some(1))
            .unwrap();
        first_log.persisted_event_count = first_reservation.event_high_water;
        first_log.append_reserved(
            first_reservation.event.unwrap(),
            first_input,
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        let second_input = SessionInput::Text("second".to_owned());
        let second_reservation = second
            .begin_write("second", Some(second_input.clone()), Some(1))
            .unwrap();
        second_log.persisted_event_count = second_reservation.event_high_water;
        second_log.append_reserved(
            second_reservation.event.unwrap(),
            second_input,
            Vec::new(),
            Vec::new(),
            Some(1),
        );

        second.persist(&second_log).unwrap();
        first.persist(&first_log).unwrap();

        assert_eq!(first_reservation.event, Some(TranscriptEventId(1)));
        assert_eq!(second_reservation.event, Some(TranscriptEventId(2)));
        let content = ContentStore::open(&path).unwrap();
        let namespace = SessionNamespace::new(&workspace);
        assert_eq!(
            content.index_entries(&namespace.event_index).unwrap().len(),
            2
        );
    }

    #[test]
    fn recovered_old_reservation_preserves_later_session_heads() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut first, mut first_log) =
            ContentSessionStore::open_fresh_named(&path, &workspace, "first", None).unwrap();
        let first_seed = SessionInput::Text("seed".to_owned());
        let seed_reservation = first
            .begin_write("first", Some(first_seed.clone()), Some(1))
            .unwrap();
        first_log.persisted_event_count = seed_reservation.event_high_water;
        first_log.append_reserved(
            seed_reservation.event.unwrap(),
            first_seed,
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        first.persist(&first_log).unwrap();
        first_log.commit_pending();
        let first_input = SessionInput::Text("first".to_owned());
        let first_reservation = first
            .begin_write("first", Some(first_input.clone()), Some(2))
            .unwrap();
        first
            .checkpoint(
                "first",
                &RuntimeCheckpoint::new(0, vec![SessionEvent::TurnStarted(2)]),
            )
            .unwrap();
        assert_eq!(first_reservation.event, Some(TranscriptEventId(2)));
        drop(first);

        for (name, expected) in [("second", 3), ("third", 4)] {
            let (mut store, mut log) =
                ContentSessionStore::open_fresh_named(&path, &workspace, name, None).unwrap();
            let input = SessionInput::Text(name.to_owned());
            let reservation = store
                .begin_write(name, Some(input.clone()), Some(1))
                .unwrap();
            assert_eq!(reservation.event, Some(TranscriptEventId(expected)));
            log.persisted_event_count = reservation.event_high_water;
            log.append_reserved(
                reservation.event.unwrap(),
                input,
                Vec::new(),
                Vec::new(),
                Some(1),
            );
            store.persist(&log).unwrap();
        }

        let (mut first, mut first_log) =
            ContentSessionStore::open_named(&path, &workspace, "first").unwrap();
        let recovered = first.recover_abandoned_write("first").unwrap().unwrap();
        first_log.append_reserved(
            recovered.event_id,
            recovered.input,
            Vec::new(),
            recovered.events,
            recovered.turn,
        );
        first.persist(&first_log).unwrap();

        let content = ContentStore::open(&path).unwrap();
        let namespace = SessionNamespace::new(&workspace);
        let heads = content.refs(&namespace.branch_prefix).unwrap();
        assert_eq!(heads.len(), 3);
        assert_eq!(
            content.index_entries(&namespace.event_index).unwrap().len(),
            4
        );
    }

    #[test]
    fn identical_sibling_events_have_distinct_occurrence_ids() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("base".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(1)],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(SessionInput::Diff, Vec::new(), Vec::new(), None);
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("fork".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "fork".to_owned();
        let sibling = log.append(SessionInput::Diff, Vec::new(), Vec::new(), None);

        persist_transcript(&mut store, &mut log);

        assert_eq!(sibling, TranscriptEventId(3));
        let main = store.heads.get("main").unwrap();
        let fork = store.heads.get("fork").unwrap();
        assert_ne!(main, fork);
    }

    #[test]
    fn deletion_preserves_reachable_event_ids_and_the_global_high_water() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("base".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(1)],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(
            SessionInput::Text("main only".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("fork".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "fork".to_owned();
        log.append(
            SessionInput::Text("fork only".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        drop(store);

        delete_session(&path, &workspace, "main").unwrap();
        let (mut store, mut fork) =
            ContentSessionStore::open_named(&path, &workspace, "fork").unwrap();

        assert_eq!(fork.active_head(), Some(TranscriptEventId(3)));
        assert_eq!(
            fork.lineage(fork.active_head()),
            vec![TranscriptEventId(1), TranscriptEventId(3)]
        );
        let next = fork.append(
            SessionInput::Text("after deletion".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(3)],
            Some(3),
        );
        assert_eq!(next, TranscriptEventId(4));
        persist_transcript(&mut store, &mut fork);
        drop(store);

        let report = rebuild_store(&path).unwrap();
        assert_eq!(report.index_entries, 3);
        let (mut store, mut fork) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(store.event_high_water, 4);
        assert_eq!(
            fork.lineage(fork.active_head()),
            vec![
                TranscriptEventId(1),
                TranscriptEventId(3),
                TranscriptEventId(4)
            ]
        );
        let next = fork.append(
            SessionInput::Text("after rebuild".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(4)],
            Some(4),
        );
        assert_eq!(next, TranscriptEventId(5));
        persist_transcript(&mut store, &mut fork);
    }

    #[test]
    fn deleting_the_active_session_selects_a_remaining_session() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(1)],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("other".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "other".to_owned();
        persist_transcript(&mut store, &mut log);
        drop(store);

        delete_session(&path, &workspace, "main").unwrap();
        let (_store, log) = ContentSessionStore::open(&path, &workspace).unwrap();

        assert_eq!(log.active_branch, "other");
        assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
    }

    #[test]
    fn deleting_a_session_with_an_active_writer_is_rejected() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        store
            .begin_write(
                "main",
                Some(SessionInput::Text("pending".to_owned())),
                Some(2),
            )
            .unwrap();

        let error = delete_session(&path, &workspace, "main").unwrap_err();
        assert!(error.to_string().contains("active writer"));
    }

    #[test]
    fn deleting_an_inactive_then_the_last_session_preserves_catalog_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(1)],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("other".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "other".to_owned();
        persist_transcript(&mut store, &mut log);
        log.active_branch = "main".to_owned();
        persist_transcript(&mut store, &mut log);
        drop(store);

        delete_session(&path, &workspace, "other").unwrap();
        let (store, log) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(log.active_branch, "main");
        assert_eq!(log.active_head(), Some(TranscriptEventId(1)));
        assert_eq!(store.heads.len(), 1);
        drop(store);

        delete_session(&path, &workspace, "main").unwrap();
        let content = ContentStore::open(&path).unwrap();
        let namespace = SessionNamespace::new(&workspace);
        assert_eq!(
            content.setting(&namespace.active_branch_setting).unwrap(),
            None
        );
        assert_eq!(
            content.index_entries(&namespace.event_index).unwrap().len(),
            1
        );
        drop(content);
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(log.active_branch, "main");
        assert_eq!(log.active_head(), None);
        assert_eq!(log.persisted_event_count, 1);
        let next = log.append(
            SessionInput::Text("new main".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        assert_eq!(next, TranscriptEventId(2));
        persist_transcript(&mut store, &mut log);
    }

    fn assert_corrupt_event_id_is_rejected(id: TranscriptEventId, rebuild_error: &str) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("event".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        let original = store.heads.get("main").unwrap().clone();
        let object = store.store.get_object(&original).unwrap().unwrap();
        let mut manifest = get_event_manifest(&store.store, &original).unwrap();
        manifest.id = id;
        let transaction = store.store.transaction().unwrap();
        let corrupt = put_typed(
            &transaction,
            EVENT_KIND,
            EVENT_SCHEMA,
            &manifest,
            object.links().to_vec(),
        )
        .unwrap();
        transaction
            .move_ref(
                &format!("{}main", store.namespace.branch_prefix),
                Some(&original),
                &corrupt,
            )
            .unwrap();
        transaction.commit().unwrap();
        drop(store);

        assert!(verify_store(&path).is_err());
        let error = rebuild_store(&path).unwrap_err();
        assert!(error.to_string().contains(rebuild_error));
    }

    #[test]
    fn corrupt_explicit_event_ids_fail_verification_and_rebuild() {
        assert_corrupt_event_id_is_rejected(TranscriptEventId(0), "identifier is invalid");
        assert_corrupt_event_id_is_rejected(TranscriptEventId(2), "exceeds");
    }

    #[test]
    fn rebuild_rejects_two_objects_claiming_one_event_id() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        log.append(
            SessionInput::Text("first".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(
            SessionInput::Text("second".to_owned()),
            Vec::new(),
            Vec::new(),
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        let head = store.heads.get("main").unwrap().clone();
        let object = store.store.get_object(&head).unwrap().unwrap();
        let mut manifest = get_event_manifest(&store.store, &head).unwrap();
        manifest.turn = Some(99);
        let transaction = store.store.transaction().unwrap();
        let corrupt = put_typed(
            &transaction,
            EVENT_KIND,
            EVENT_SCHEMA,
            &manifest,
            object.links().to_vec(),
        )
        .unwrap();
        transaction
            .move_ref(
                &format!("{}fork", store.namespace.branch_prefix),
                None,
                &corrupt,
            )
            .unwrap();
        transaction.commit().unwrap();
        drop(store);

        let error = rebuild_store(&path).unwrap_err();
        assert!(error.to_string().contains("same identifier 2"));
    }

    #[test]
    fn rebuild_skips_a_branch_headed_by_the_workspace_root() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, _log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let branch = format!("{}main", store.namespace.branch_prefix);
        let transaction = store.store.transaction().unwrap();
        transaction.move_ref(&branch, None, &store.root).unwrap();
        transaction.commit().unwrap();
        drop(store);

        let report = rebuild_store(&path).unwrap();

        assert_eq!(report.workspaces, 1);
        assert_eq!(report.index_entries, 0);
    }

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
        let reservation = store
            .begin_write(
                "main",
                Some(SessionInput::Text("hello".to_owned())),
                Some(1),
            )
            .unwrap();
        log.persisted_event_count = reservation.event_high_water;
        let checkpoint = store.write_guard.as_ref().unwrap().checkpoint_ref.clone();
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO refs (name, object_id) VALUES (?1, ?2)",
                rusqlite::params![checkpoint, store.root.as_str()],
            )
            .unwrap();

        let error = store.persist(&log).unwrap_err();

        assert!(error.to_string().contains("runtime checkpoint changed"));
        assert_eq!(store.event_high_water, 1);
        assert_eq!(store.heads.len(), 1);
        assert!(store.metadata.is_empty());
        assert!(store.metadata_heads.is_empty());
        assert!(store.write_guard.is_some());

        connection
            .execute("DELETE FROM refs WHERE name = ?1", [checkpoint])
            .unwrap();
        store.persist(&log).unwrap();
        log.commit_pending();
        assert_eq!(store.event_high_water, 1);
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
        persist_transcript(&mut store, &mut log);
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
    fn inspection_loads_metadata_before_one_targeted_journal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let first = vec![SessionEvent::TurnStarted(1)];
        let second = vec![SessionEvent::StateChanged(AgentState::Running)];
        log.append(
            SessionInput::Text("one".to_owned()),
            Vec::new(),
            first.clone(),
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(
            SessionInput::Text("two".to_owned()),
            Vec::new(),
            second,
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        drop(store);

        crate::store::content::reset_object_read_metrics();
        let snapshot = super::inspect_session(&path, &workspace, "main").unwrap();
        assert_eq!(
            crate::store::content::object_reads_for_kind(JOURNAL_EVENT_KIND),
            0
        );
        for entry in snapshot.log.active_events() {
            assert!(entry.agent_events.is_empty());
        }
        assert_eq!(snapshot.entry_events(TranscriptEventId(1)).unwrap(), first);
        assert_eq!(
            crate::store::content::object_reads_for_kind(JOURNAL_EVENT_KIND),
            1
        );
        for entry in snapshot.log.active_events() {
            assert!(entry.agent_events.is_empty());
        }
    }

    #[test]
    fn lightweight_replay_skips_heavy_model_objects_but_targeted_loading_is_exact() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions.sqlite");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let (mut store, mut log) = ContentSessionStore::open(&path, &workspace).unwrap();
        let conversation = Conversation::new("hello").unwrap();
        let prompt = Prompt::new("system marker", conversation, Vec::new());
        let request = ModelRequest::new(
            ModelRequestMetadata::new("test", "model", serde_json::json!({"exact": true})),
            ModelRequestMode::Complete,
            prompt,
            serde_json::json!({"wire": "payload"}),
        );
        let attempt = ModelAttempt::new(
            1,
            1,
            derive_action_domain(&KnowledgeState::new()),
            crate::surface::compiler::SchemaConstraintMode::Baseline,
            None,
            Vec::new(),
            request,
        );
        let output = ModelOutputRecord::new(
            attempt.id().clone(),
            ModelOutput {
                message: AssistantMessage::text("done"),
                usage: None,
                timing: None,
                provider_response: Some(ProviderResponseArtifact::new(
                    "test",
                    serde_json::json!({"heavy": "provider document"}),
                    Some("request-1".to_owned()),
                )),
            },
        );
        let response = ModelResponse {
            attempt_id: attempt.id().clone(),
            output_id: output.id().clone(),
            message: output.message.clone(),
            projection: ResponseProjection::Identity,
        };
        let events = vec![
            SessionEvent::MessageAppended(
                crate::provider::conversation::ConversationMessage::User(UserMessage::new("hello")),
            ),
            SessionEvent::StateChanged(AgentState::Running),
            SessionEvent::TurnStarted(1),
            SessionEvent::ModelAttemptPrepared(attempt.clone()),
            SessionEvent::ModelOutputReceived(output),
            SessionEvent::ModelResponded(response),
            SessionEvent::StateChanged(AgentState::AwaitingUser),
        ];
        log.append(
            SessionInput::Text("hello".to_owned()),
            Vec::new(),
            events.clone(),
            Some(1),
        );
        persist_transcript(&mut store, &mut log);

        crate::store::content::reset_object_read_metrics();
        store
            .replay_projection_lineage(Some(TranscriptEventId(1)), |_facts| {
                Ok::<(), crate::session::SessionError>(())
            })
            .unwrap();
        for kind in [
            "ansi.model_request",
            "ansi.system_prompt",
            "ansi.conversation_prefix",
            "ansi.model_tool_definition",
            "ansi.provider_response",
        ] {
            assert_eq!(crate::store::content::object_reads_for_kind(kind), 0);
        }

        let restored = store.load_entry_events(TranscriptEventId(1)).unwrap();
        assert_eq!(restored, events);
        assert!(crate::store::content::object_reads_for_kind("ansi.model_request") > 0);
        assert!(crate::store::content::object_reads_for_kind("ansi.system_prompt") > 0);
        assert!(crate::store::content::object_reads_for_kind("ansi.conversation_prefix") > 0);
        assert!(crate::store::content::object_reads_for_kind("ansi.provider_response") > 0);
        let SessionEvent::ModelAttemptPrepared(restored_attempt) = &restored[3] else {
            panic!("targeted loading should reconstruct the model attempt");
        };
        assert_eq!(restored_attempt.request, attempt.request);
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
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            main,
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("fork".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "fork".to_owned();
        log.append(
            SessionInput::Text("fork".to_owned()),
            Vec::new(),
            fork.clone(),
            Some(2),
        );
        persist_transcript(&mut store, &mut log);

        reset_replay_journal_metrics();
        let mut restored = Vec::new();
        store
            .replay_lineage(Some(TranscriptEventId(3)), |events| {
                restored.push(events.to_vec());
                Ok::<(), crate::session::SessionError>(())
            })
            .unwrap();
        assert_eq!(restored, vec![first, fork]);
        assert_eq!(replay_journal_metrics(), (0, 1, 2));

        reset_replay_journal_metrics();
        let mut facts = Vec::new();
        store
            .replay_projection_lineage(Some(TranscriptEventId(3)), |journal| {
                facts.push(journal.to_vec());
                Ok::<(), crate::session::SessionError>(())
            })
            .unwrap();
        let [first, second] = facts.as_slice() else {
            panic!("projection replay should hydrate two journal batches");
        };
        let [PersistedProjectionFact::TurnStarted(1)] = first.as_slice() else {
            panic!("the first journal should contain the turn start");
        };
        let [PersistedProjectionFact::StateChanged(AgentState::AwaitingUser)] = second.as_slice()
        else {
            panic!("the second journal should contain the state transition");
        };
        assert_eq!(replay_journal_metrics(), (0, 1, 2));

        reset_replay_journal_metrics();
        let mut callbacks = 0_usize;
        let error = store
            .replay_lineage(Some(TranscriptEventId(3)), |_events| {
                callbacks = callbacks.saturating_add(1);
                Err(crate::session::SessionError::new("stop replay"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "stop replay");
        assert_eq!(callbacks, 1);
        assert_eq!(replay_journal_metrics(), (0, 1, 1));

        let mut empty_callbacks = 0_usize;
        store
            .replay_lineage(None, |_events| {
                empty_callbacks = empty_callbacks.saturating_add(1);
                Ok::<(), crate::session::SessionError>(())
            })
            .unwrap();
        assert_eq!(empty_callbacks, 0);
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
            vec![
                SessionEvent::MessageAppended(
                    crate::provider::conversation::ConversationMessage::User(UserMessage::new(
                        "first",
                    )),
                ),
                SessionEvent::StateChanged(AgentState::Running),
                SessionEvent::TurnStarted(1),
            ],
            Some(1),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.append(
            SessionInput::Text("main".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        log.commit_pending();
        log.branches
            .insert("fork".to_owned(), Some(TranscriptEventId(1)));
        log.active_branch = "fork".to_owned();
        log.append(
            SessionInput::Text("fork".to_owned()),
            Vec::new(),
            vec![SessionEvent::TurnStarted(2)],
            Some(2),
        );
        persist_transcript(&mut store, &mut log);
        drop(store);

        let (mut store, mut fork) = ContentSessionStore::open(&path, &workspace).unwrap();
        assert_eq!(store.event_high_water, 3);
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
        persist_transcript(&mut store, &mut fork);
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
