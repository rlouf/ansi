//! Every stored object is a `substrate-v0` object. An object-shaped payload
//! is the object data itself; a scalar payload sits alone under `$value`.
//! The kinds and schemas below name what each payload is.
//!
//! Owns every persisted shape of the session journal: object kinds and
//! schemas, manifest layouts, derivation producers, and ref names.
//!
//! Everything the store hashes or names is declared here so a format change
//! is a change to one file. The object graph, with arrows pointing at the
//! links an object stores and hashes:
//!
//! ```text
//! settings   <workspace>.root ─────────────▶ session_root
//!            <workspace>.active_branch      (session id, last writer wins)
//!            <workspace>.event_high_water   (reserved event counter)
//! index      <workspace>.events             position ─▶ session_event
//!
//! ref session/<ws>/<session> ─▶ session_event ─┬─▶ parent session_event | session_root
//!                                              ├─▶ session_input
//!                                              ├─▶ repl_output*
//!                                              └─▶ agent_session_event*
//!
//! agent_session_event ─▶ model_attempt ─┬─▶ model_request ─┬─▶ system_prompt
//!                     │                 │                  ├─▶ conversation_prefix ─▶ conversation_message*
//!                     │                 │                  └─▶ model_tool_definition*
//!                     │                 └─▶ action_domain
//!                     ├─▶ model_output ─┬─▶ model_attempt
//!                     │                 ├─▶ conversation_message
//!                     │                 └─▶ provider_response?
//!                     ├─▶ model_failure ─▶ model_attempt, model_output?
//!                     ├─▶ (responded) model_output, conversation_message
//!                     ├─▶ action_execution ─▶ action, observation*
//!                     ├─▶ context_transform ─▶ conversation_prefix (source), conversation_prefix (replacement)
//!                     ├─▶ user_action_trace ─▶ action?, observation*
//!                     └─▶ effect_event | conversation_message | observation | skill_*
//!
//! ref writer/<ws>/<session>                 ─▶ session_writer_lease ─▶ base_head
//! ref checkpoint/<ws>/<session>/<owner>/active ─▶ runtime_checkpoint ─▶ base_head, agent_session_event*
//! ref session-metadata/<ws>/<session>       ─▶ session_metadata
//!
//! derivations  SessionAppend:v1        session_event      ◀─ its links
//!              ProviderGeneration:v1   model_output       ◀─ model_attempt
//!              AssistantAcceptance:v1  conversation_message ◀─ model_output
//!              ToolCallProjection:v1   tool_call          ◀─ conversation_message
//!              ToolLowering:v1         action             ◀─ tool_call
//!              WorldObservation:v1     observation        ◀─ action
//!              ToolResultProjection:v1 conversation_message ◀─ tool_call
//!              ModelFailure:v1         model_failure      ◀─ model_attempt, model_output?
//!              <producer>:<version>    conversation_prefix ◀─ conversation_prefix (context transforms)
//! ```
//!
//! Identity decisions recorded here because they are load-bearing:
//!
//! - The transcript event counter is part of [`EventManifest`], so an event's
//!   identity includes its workspace-wide position. Positions are reserved
//!   through the `event_high_water` setting before a write starts, which is
//!   what lets recovery and index verification prove which ids are taken.
//!   Exporting a journal to another store therefore needs an id remap.
//! - Workspace identity is the canonical root's OS bytes, hashed losslessly.
//!   Symlink aliases collapse through canonicalization; moving a workspace
//!   hides its sessions by design.
//! - A format bump means a new store. [`FORMAT_VERSION`] is stamped in the
//!   `PRAGMA user_version` and in the format setting; a mismatch is rejected
//!   with an actionable message instead of migrated.
//! - The active-branch setting is a per-workspace convenience, not a ref: the
//!   last process to persist wins, and deleting the active session picks a
//!   replacement. Durable state never depends on it.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::provider::conversation::ConversationCursor;
use crate::provider::model::{ModelRequestMetadata, ModelRequestMode, ModelTiming, ModelUsage};
use crate::runtime::agent::{AgentState, UserShellInvocation};
use crate::runtime::context::ContextTransformId;
use crate::runtime::trajectory::{ModelAttemptId, ModelOutputId, ResponseProjection};
use crate::skill::SkillDigest;
use crate::store::content::ObjectId;
use crate::surface::compiler::SchemaConstraintMode;
use crate::transcript::{SessionInput, TranscriptEventId};
use ansi_substrate::{Domain, derive};

use super::lease::LeaseId;

/// The journal format this binary reads and writes.
pub(super) const FORMAT_VERSION: &str = "9";
/// The same format number stamped into `PRAGMA user_version`.
pub(super) const FORMAT_USER_VERSION: i64 = 7;
pub(super) const FORMAT_SETTING: &str = "ansi.session_store.version";
pub(super) const ROOT_SETTING_SUFFIX: &str = ".root";
pub(super) const ROOT_MANIFEST_VERSION: u64 = 6;
pub(super) const DEFAULT_BRANCH: &str = "main";

/// Pairs the object kind with the schema revision of its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ObjectType {
    pub(super) kind: &'static str,
    pub(super) schema: &'static str,
}

impl ObjectType {
    const fn new(kind: &'static str, schema: &'static str) -> Self {
        Self { kind, schema }
    }
}

pub(super) const ROOT: ObjectType = ObjectType::new("ansi.session_root", "ansi.session_root.v6");
pub(super) const EVENT: ObjectType = ObjectType::new("ansi.session_event", "ansi.session_event.v2");
pub(super) const METADATA: ObjectType =
    ObjectType::new("ansi.session_metadata", "ansi.session_metadata.v1");
pub(super) const JOURNAL_EVENT: ObjectType =
    ObjectType::new("ansi.agent_session_event", "ansi.agent_session_event.v4");
pub(super) const SESSION_INPUT: ObjectType =
    ObjectType::new("ansi.session_input", "ansi.session_input.v1");
pub(super) const REPL_OUTPUT: ObjectType =
    ObjectType::new("ansi.repl_output", "ansi.repl_output.v1");
pub(super) const CONVERSATION_MESSAGE: ObjectType =
    ObjectType::new("ansi.conversation_message", "ansi.conversation_message.v1");
pub(super) const CONVERSATION_PREFIX: ObjectType =
    ObjectType::new("ansi.conversation_prefix", "ansi.conversation_prefix.v2");
pub(super) const SYSTEM_PROMPT: ObjectType =
    ObjectType::new("ansi.system_prompt", "ansi.system_prompt.v1");
pub(super) const MODEL_TOOL_DEFINITION: ObjectType = ObjectType::new(
    "ansi.model_tool_definition",
    "ansi.model_tool_definition.v1",
);
pub(super) const MODEL_REQUEST: ObjectType =
    ObjectType::new("ansi.model_request", "ansi.model_request.v3");
pub(super) const MODEL_ATTEMPT: ObjectType =
    ObjectType::new("ansi.model_attempt", "ansi.model_attempt.v3");
pub(super) const ACTION_DOMAIN: ObjectType =
    ObjectType::new("ansi.action_domain", "ansi.action_domain.v2");
pub(super) const MODEL_OUTPUT: ObjectType =
    ObjectType::new("ansi.model_output", "ansi.model_output.v1");
pub(super) const MODEL_FAILURE: ObjectType =
    ObjectType::new("ansi.model_failure", "ansi.model_failure.v2");
pub(super) const PROVIDER_RESPONSE: ObjectType =
    ObjectType::new("ansi.provider_response", "ansi.provider_response.v1");
pub(super) const ACTION: ObjectType = ObjectType::new("ansi.action", "ansi.action.v1");
pub(super) const OBSERVATION: ObjectType =
    ObjectType::new("ansi.observation", "ansi.observation.v2");
pub(super) const ACTION_EXECUTION: ObjectType =
    ObjectType::new("ansi.action_execution", "ansi.action_execution.v3");
pub(super) const EFFECT_EVENT: ObjectType =
    ObjectType::new("ansi.effect_event", "ansi.effect_event.v1");
pub(super) const CONTEXT_TRANSFORM: ObjectType =
    ObjectType::new("ansi.context_transform", "ansi.context_transform.v2");
pub(super) const USER_ACTION_TRACE: ObjectType =
    ObjectType::new("ansi.user_action_trace", "ansi.user_action_trace.v1");
pub(super) const SKILL_CATALOG: ObjectType =
    ObjectType::new("ansi.skill_catalog", "ansi.skill_catalog.v1");
pub(super) const SKILL_ACTIVATION: ObjectType =
    ObjectType::new("ansi.skill_activation", "ansi.skill_activation.v1");
pub(super) const SKILL_RESOURCE_READ: ObjectType =
    ObjectType::new("ansi.skill_resource_read", "ansi.skill_resource_read.v2");
pub(super) const TOOL_CALL: ObjectType = ObjectType::new("ansi.tool_call", "ansi.tool_call.v1");
pub(super) const WRITER_LEASE: ObjectType =
    ObjectType::new("ansi.session_writer_lease", "ansi.session_writer_lease.v1");
pub(super) const RUNTIME_CHECKPOINT: ObjectType =
    ObjectType::new("ansi.runtime_checkpoint", "ansi.runtime_checkpoint.v1");

pub(super) const SESSION_APPEND_PRODUCER: &str = "SessionAppend:v1";
pub(super) const PROVIDER_GENERATION_PRODUCER: &str = "ProviderGeneration:v1";
pub(super) const ASSISTANT_ACCEPTANCE_PRODUCER: &str = "AssistantAcceptance:v1";
pub(super) const TOOL_CALL_PROJECTION_PRODUCER: &str = "ToolCallProjection:v1";
pub(super) const TOOL_LOWERING_PRODUCER: &str = "ToolLowering:v1";
pub(super) const WORLD_OBSERVATION_PRODUCER: &str = "WorldObservation:v1";
pub(super) const TOOL_RESULT_PROJECTION_PRODUCER: &str = "ToolResultProjection:v1";
pub(super) const MODEL_FAILURE_PRODUCER: &str = "ModelFailure:v1";

/// Names the derivation of a context transform after its own producer so
/// different summarizers never share provenance.
pub(super) fn context_transform_producer(producer: &str, version: &str) -> String {
    format!("{producer}:{version}")
}

/// Names every setting, ref, and index one workspace owns in a shared store.
pub(super) struct SessionNamespace {
    pub(super) workspace_root: PathBuf,
    pub(super) root_setting: String,
    pub(super) active_branch_setting: String,
    pub(super) event_index: String,
    pub(super) event_high_water: String,
    pub(super) branch_prefix: String,
    pub(super) writer_prefix: String,
    pub(super) metadata_prefix: String,
    pub(super) checkpoint_prefix: String,
}

impl SessionNamespace {
    /// Derives the namespace from the canonical root's exact OS bytes.
    ///
    /// Symlink aliases collapse through canonicalization before this point;
    /// moving a workspace changes its identity and hides its sessions, which
    /// is deliberate. The encoding is lossless, so non-UTF-8 paths cannot
    /// collide.
    pub(super) fn new(workspace_root: &Path) -> Self {
        let identity = derive(
            Domain::Workspace,
            workspace_root.as_os_str().as_encoded_bytes(),
        )
        .to_hex();
        let prefix = format!("ansi.workspace.{identity}");
        Self {
            workspace_root: workspace_root.to_path_buf(),
            root_setting: format!("{prefix}{ROOT_SETTING_SUFFIX}"),
            active_branch_setting: format!("{prefix}.active_branch"),
            event_index: format!("{prefix}.events"),
            event_high_water: format!("{prefix}.event_high_water"),
            branch_prefix: format!("session/{identity}/"),
            writer_prefix: format!("writer/{identity}/"),
            metadata_prefix: format!("session-metadata/{identity}/"),
            checkpoint_prefix: format!("checkpoint/{identity}/"),
        }
    }

    pub(super) fn branch_ref(&self, session: &str) -> String {
        format!("{}{session}", self.branch_prefix)
    }

    pub(super) fn writer_ref(&self, session: &str) -> String {
        format!("{}{session}", self.writer_prefix)
    }

    pub(super) fn metadata_ref(&self, session: &str) -> String {
        format!("{}{session}", self.metadata_prefix)
    }

    /// Returns the prefix under which one session's checkpoints live, so a
    /// single scan finds every owner that left one behind.
    pub(super) fn session_checkpoint_prefix(&self, session: &str) -> String {
        format!("{}{session}/", self.checkpoint_prefix)
    }

    pub(super) fn checkpoint_ref(&self, session: &str, owner: &LeaseId) -> String {
        format!(
            "{}{}/active",
            self.session_checkpoint_prefix(session),
            owner.as_str()
        )
    }

    /// Strips the branch prefix, validating that the remainder is one plain
    /// session id.
    pub(super) fn branch_name<'a>(&self, ref_name: &'a str) -> Option<&'a str> {
        let name = ref_name.strip_prefix(&self.branch_prefix)?;
        if name.is_empty() || name.contains('/') {
            return None;
        }
        Some(name)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionRootManifest {
    pub(super) version: u64,
    pub(super) workspace_root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SessionMetadata {
    pub(super) session_id: String,
    pub(super) name: Option<String>,
    pub(super) preview: Option<String>,
    pub(super) created_at_millis: i64,
    pub(super) updated_at_millis: i64,
}

/// One transcript event: the input, its rendered outputs, and the runtime
/// journal produced while handling it.
///
/// `parent` is the object id of the previous event on the branch, so lineage
/// walks never depend on the rebuildable event index. `id` is the
/// workspace-wide counter reserved before the write started.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EventManifest {
    pub(super) id: TranscriptEventId,
    pub(super) parent: Option<ObjectId>,
    pub(super) turn: Option<u64>,
    pub(super) input: ObjectId,
    pub(super) output: Vec<ObjectId>,
    pub(super) journal: Vec<ObjectId>,
}

impl EventManifest {
    /// Returns the links in the order the event object stores them.
    pub(super) fn links(&self) -> Vec<ObjectId> {
        let mut links = Vec::new();
        if let Some(parent) = &self.parent {
            links.push(parent.clone());
        }
        links.push(self.input.clone());
        links.extend(self.output.iter().cloned());
        links.extend(self.journal.iter().cloned());
        links
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ConversationPrefixManifest {
    pub(super) cursor: ConversationCursor,
    pub(super) messages: Vec<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ModelRequestManifest {
    pub(super) metadata: ModelRequestMetadata,
    pub(super) mode: ModelRequestMode,
    pub(super) system_prompt: ObjectId,
    pub(super) conversation: ObjectId,
    pub(super) tools: Vec<ObjectId>,
    pub(super) payload: serde_json::Value,
    pub(super) payload_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ModelAttemptManifest {
    pub(super) id: ModelAttemptId,
    pub(super) step: usize,
    pub(super) number: usize,
    pub(super) action_domain: ObjectId,
    pub(super) schema_mode: SchemaConstraintMode,
    pub(super) skill_catalog_digest: Option<SkillDigest>,
    pub(super) active_skill_digests: Vec<SkillDigest>,
    pub(super) request: ObjectId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "snake_case")]
pub(super) enum JournalEventManifest {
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
    StepStarted(usize),
    SkillCatalogObserved(ObjectId),
    SkillActivated(ObjectId),
    SkillResourceRead(ObjectId),
    StateChanged(AgentState),
}

impl JournalEventManifest {
    /// Returns the links in the order the journal event object stores them.
    pub(super) fn links(&self) -> Vec<ObjectId> {
        match self {
            Self::ModelResponded(response) => {
                vec![response.output.clone(), response.message.clone()]
            }
            Self::ModelAttemptPrepared(id)
            | Self::ModelOutputReceived(id)
            | Self::ModelAttemptFailed(id)
            | Self::ActionExecuted(id)
            | Self::EffectRecorded(id)
            | Self::ContextTransformed(id)
            | Self::MessageAppended(id)
            | Self::KnowledgeObserved(id)
            | Self::UserActionRecorded(id)
            | Self::SkillCatalogObserved(id)
            | Self::SkillActivated(id)
            | Self::SkillResourceRead(id) => vec![id.clone()],
            Self::StepStarted(_) | Self::StateChanged(_) => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ModelResponseManifest {
    pub(super) attempt_id: ModelAttemptId,
    pub(super) output_id: ModelOutputId,
    pub(super) output: ObjectId,
    pub(super) message: ObjectId,
    pub(super) projection: ResponseProjection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ModelOutputManifest {
    pub(super) id: ModelOutputId,
    pub(super) attempt_id: ModelAttemptId,
    pub(super) message: ObjectId,
    pub(super) usage: Option<ModelUsage>,
    pub(super) timing: Option<ModelTiming>,
    pub(super) provider_response: Option<ObjectId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ActionExecutionManifest {
    pub(super) attempt_id: ModelAttemptId,
    pub(super) tool_call_id: String,
    pub(super) action: ObjectId,
    pub(super) observations: Vec<ObjectId>,
    pub(super) refresh_error: Option<String>,
}

impl ActionExecutionManifest {
    pub(super) fn links(&self) -> Vec<ObjectId> {
        let mut links = vec![self.action.clone()];
        links.extend(self.observations.iter().cloned());
        links
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ContextTransformManifest {
    pub(super) id: ContextTransformId,
    pub(super) producer: String,
    pub(super) version: String,
    pub(super) parameters: serde_json::Value,
    pub(super) source: ObjectId,
    pub(super) replacement: ObjectId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum UserActionManifest {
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

/// Claims one session for one writer until its append commits.
///
/// `base_head` is the branch head the writer started from; `branch_exists`
/// distinguishes a fresh session (base is the workspace root) from an
/// existing one. `reserved_event` is the counter value taken from
/// `event_high_water` for the append, if the write appends at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SessionWriterLeaseManifest {
    pub(super) owner: LeaseId,
    pub(super) session: String,
    pub(super) base_head: ObjectId,
    pub(super) branch_exists: bool,
    pub(super) reserved_event: Option<TranscriptEventId>,
}

/// The cumulative runtime journal of an in-flight write, replayable on top
/// of `branch_head` from `base_cursor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RuntimeCheckpointManifest {
    pub(super) owner: LeaseId,
    pub(super) branch_head: ObjectId,
    pub(super) base_cursor: usize,
    pub(super) input: SessionInput,
    pub(super) turn: Option<u64>,
    pub(super) journal: Vec<ObjectId>,
}

impl RuntimeCheckpointManifest {
    pub(super) fn links(&self) -> Vec<ObjectId> {
        let mut links = vec![self.branch_head.clone()];
        links.extend(self.journal.iter().cloned());
        links
    }
}

/// The fields of a model attempt that projection replay needs; the request
/// body is left undecoded.
#[derive(Deserialize)]
pub(super) struct PersistedAttemptManifest {
    pub(super) id: ModelAttemptId,
    pub(super) step: usize,
    pub(super) number: usize,
    pub(super) action_domain: ObjectId,
    pub(super) request: ObjectId,
}

#[derive(Deserialize)]
pub(super) struct PersistedOutputManifest {
    pub(super) id: ModelOutputId,
    pub(super) attempt_id: ModelAttemptId,
    pub(super) message: ObjectId,
    pub(super) provider_response: Option<ObjectId>,
}

impl PersistedOutputManifest {
    /// Returns the links after the leading attempt link.
    pub(super) fn links_after_attempt(&self) -> Vec<ObjectId> {
        let mut links = vec![self.message.clone()];
        if let Some(provider_response) = &self.provider_response {
            links.push(provider_response.clone());
        }
        links
    }
}

#[derive(Deserialize)]
pub(super) struct PersistedFailureManifest {
    pub(super) attempt_id: ModelAttemptId,
    pub(super) output_id: Option<ModelOutputId>,
}

/// Reads only the action tag so replay can classify structural trims
/// without decoding action payloads.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum PersistedActionManifest {
    Read,
    Search,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub(super) struct PersistedEffectId {
    pub(super) id: crate::effect::EffectId,
}

#[derive(Deserialize)]
#[serde(tag = "state", content = "payload", rename_all = "snake_case")]
pub(super) enum PersistedEffectManifest {
    Planned(PersistedEffectId),
    Started(PersistedEffectId),
    Completed(PersistedEffectId),
    Failed(PersistedEffectId),
    Ambiguous(PersistedEffectId),
}
