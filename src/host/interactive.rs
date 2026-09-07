//! Runs interactive sessions on the dispatch-backed runtime, in this process.
//!
//! The REPL talks to a [`SessionHost`]; this is the host that needs no
//! server. It starts the runtime actor over the shared database with the
//! interactive agent, submits each user message as a session turn, follows
//! the run through the runtime's progress stream, and answers inspection
//! commands from the journal and the trace objects the runner stored. It
//! serves interactive sessions only: it never fires schedules and never
//! drains work another process is responsible for.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::host::plugins::{
    LazyPluginService, LeaseRequest, PluginJournal, ServiceConfig, ShellLease,
};
use ansi_agent::{Observation, PromptEnvironment, PromptInput, ToolProfile, build_prompt};
use ansi_dispatch::{
    Attempt, AttemptStatus, Dispatch, DispatchError, QueueItem, QueueItemId, QueueItemStatus,
    SessionId,
};
use ansi_journal::{AppendOutcome, DraftEvent, Event};
use ansi_manifest::{AgentSpec, parse_agent, parse_skill};
use ansi_substrate::{Domain, Object, derive};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::host::backend::{Backend, TurnProgress};
use crate::host::projection::{
    MODEL_CALL_EVENT, Projection, TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT,
    recorded_output, tool_finished, tool_started,
};
use crate::host::timeline::{self, FORK_EVENT, NAME_EVENT, SHELL_EVENT};
use crate::host::{ProjectRevision, ProjectRevisionStore, Runtime, host_model};
use crate::interpreter::RecordedOutput;
use crate::interpreter::{
    ActivityKind, CommandFinished, CommandTermination, ContextPreview, DetachedHost,
    InterpreterActivity, InterpreterCommand, InterpreterError, InterpreterEvent, InterpreterHost,
    InterpreterInspection, InterpreterOutcome, InterpreterRequest, InterpreterSessionSummary,
    RequestInspection, SessionHost, ShellInput, SkillInspection, SkillSummary, StepBudget,
    TurnOutcome, TurnSummary, UserShellInvocation, compact_command_result,
};
use crate::transcript::SessionError;

/// Names the built-in agent every plain `ansi` session runs.
pub const INTERACTIVE_AGENT: &str = "interactive";
const DEFAULT_INSTRUCTIONS: &str = "You are an expert coding assistant working inside ansi, an interactive session in the user's workspace. Use the tools to read, search, edit, and run things rather than guessing. Read a file before editing it. Keep working until the task is complete, then finish with a concise summary and the checks you ran.";
const PROGRESS_POLL: Duration = Duration::from_millis(50);
const ATTEMPT_STARTED_EVENT: &str = "runtime.attempt.started";
const CAPTURE_LIMIT: usize = 12_000;
const SHELL_OBSERVATION_LIMIT: usize = 32_768;
static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

/// Pins execution and presentation policy to one submitted turn.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum InvocationContext {
    /// Uses the agent's declared tools and ordinary transcript presentation.
    Standalone {
        /// Preserves the resolved agent directory when the turn is queued.
        cwd: PathBuf,
    },
    /// Uses Bash-only actions and a final answer suitable for shell pipelines.
    Shell {
        /// Preserves the invoking shell's directory independently of the project.
        cwd: PathBuf,
        /// Keeps strict pipeline filters from waiting for a human decision.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        strict_filter: bool,
    },
    /// Runs an isolated child while retaining its explicit supervision lineage.
    Job {
        /// Keeps execution rooted in the child's snapshot.
        cwd: PathBuf,
        /// Makes admission facts atomic with the executable session message.
        job: Box<super::runtime_services::JobContext>,
    },
}

impl InvocationContext {
    pub(crate) fn cwd(&self) -> &Path {
        match self {
            Self::Standalone { cwd } | Self::Shell { cwd, .. } | Self::Job { cwd, .. } => cwd,
        }
    }

    pub(crate) fn is_shell(&self) -> bool {
        match self {
            Self::Shell { .. } | Self::Job { .. } => true,
            Self::Standalone { .. } => false,
        }
    }

    pub(crate) fn strict_filter(&self) -> bool {
        match self {
            Self::Shell { strict_filter, .. } => *strict_filter,
            Self::Job { job, .. } => job.strict_filter,
            Self::Standalone { .. } => false,
        }
    }

    pub(crate) fn from_value(value: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        let context: Self = serde_json::from_value(value.clone())
            .map_err(|error| format!("invalid invocation context: {error}"))?;
        if !context.cwd().is_absolute() {
            return Err("invocation cwd must be absolute".to_owned());
        }
        Ok(Some(context))
    }
}

/// Keeps executable history separate from proposals and unavailable outcomes.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ShellCommandRecord {
    /// Orders the latest retained state for incremental history import.
    #[serde(default)]
    pub cursor: u64,
    /// Addresses the immutable lifecycle state independently of prompt retention.
    #[serde(default)]
    pub object_id: Option<String>,
    /// Identifies one execution across lifecycle updates.
    pub id: String,
    /// Attributes the command to the human or agent.
    pub actor: String,
    /// Identifies the owning conversation.
    pub session: String,
    /// Preserves the agent execution's owning run when one exists.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Links agent execution to the actual tool call, never a synthetic human call.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Addresses captured output without embedding it in every history observation.
    #[serde(default)]
    pub output_object_id: Option<String>,
    /// Preserves the source actually submitted for execution.
    pub command: String,
    /// Preserves the execution directory independently of the project root.
    pub cwd: PathBuf,
    /// Records the request time until spawning, then the actual start time.
    pub started_ms: i64,
    /// Records completion when an outcome is available.
    pub completed_ms: Option<i64>,
    /// Preserves the shell status independently of the agent turn outcome.
    pub exit_code: Option<i32>,
    /// Distinguishes pending, running, completed, and interrupted execution.
    pub outcome: String,
    /// Prevents proposals and spawn failures from entering executable recall.
    pub executed: bool,
}

/// Makes a shell binding resumable before its first model turn.
#[must_use]
pub fn shell_binding_event(session: &str, workspace: &Path, now: i64) -> Event {
    let workspace = fs::canonicalize(workspace).unwrap_or_else(|_error| workspace.to_path_buf());
    Event::from_draft(
        &format!("shell-bind-{session}"),
        now,
        DraftEvent {
            event_type: timeline::SHELL_BINDING_EVENT.to_owned(),
            source: "shell".to_owned(),
            payload: json!({"workspace": workspace})
                .as_object()
                .cloned()
                .unwrap_or_default(),
            idempotency_key: Some(format!("shell-bind:{session}")),
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: None,
            turn_id: None,
        },
    )
}

/// Preserves one command lifecycle state without fabricating a model tool call.
#[must_use]
pub fn shell_command_event(session: &str, record: &ShellCommandRecord) -> Event {
    Event::from_draft(
        &format!("shell-command-{}-{}", record.id, record.outcome),
        record.completed_ms.unwrap_or(record.started_ms),
        DraftEvent {
            event_type: timeline::SHELL_COMMAND_EVENT.to_owned(),
            source: record.actor.clone(),
            payload: serde_json::to_value(record)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default(),
            idempotency_key: Some(format!("shell-command:{}:{}", record.id, record.outcome)),
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: None,
            turn_id: None,
        },
    )
}

/// Makes command capture durable before any prompt chooses to include it.
///
/// Command events reference immutable CAS records; other session facts retain
/// their existing journal representation. Objects are committed before events,
/// so a failed journal append can leave an unreferenced object, never a dangling
/// reference. Retries preserve the caller's event and execution identities.
///
/// # Examples
///
/// ```
/// let mut dispatch = ansi_dispatch::Dispatch::open_in_memory()?;
/// let event = ansi::host::shell_binding_event("session", std::path::Path::new("."), 1);
/// ansi::host::append_session_event(&mut dispatch, event)?;
/// # Ok::<(), ansi_dispatch::DispatchError>(())
/// ```
///
/// # Errors
///
/// Returns [`DispatchError`] for malformed command records, unavailable output
/// references, or failed object or journal persistence.
pub fn append_session_event(
    dispatch: &mut Dispatch,
    mut event: Event,
) -> Result<AppendOutcome, DispatchError> {
    if event.event_type != timeline::SHELL_COMMAND_EVENT {
        return dispatch.append_trusted_event(event);
    }
    let invalid = |field| DispatchError::InvalidLifecycleEvent {
        event_id: event.id.clone(),
        field,
    };
    let mut record: ShellCommandRecord =
        serde_json::from_value(Value::Object(event.payload.clone()))
            .map_err(|_error| invalid("command_record"))?;
    if record.id.is_empty() || record.outcome.is_empty() {
        return Err(invalid("execution_identity"));
    }
    if event.session_id.as_deref() != Some(record.session.as_str()) {
        return Err(invalid("session_id"));
    }
    if let Some(run_id) = &event.run_id {
        record.run_id = Some(run_id.clone());
    }
    if record.actor == "agent" && record.tool_call_id.is_none() {
        record.tool_call_id = event.caused_by.clone();
    }
    let mut objects = Vec::new();
    if let Some(output) = event.payload.get("output") {
        let output = Object {
            kind: "shell_output".to_owned(),
            schema: "ansi.shell_output.v1".to_owned(),
            data: output
                .as_object()
                .cloned()
                .ok_or_else(|| invalid("output"))?,
            links: Vec::new(),
        };
        let address = output
            .content_address()
            .map_err(|_error| invalid("output"))?
            .to_string();
        record.output_object_id = Some(address.clone());
        objects.push((address, output));
    } else if let Some(address) = &record.output_object_id {
        let output = dispatch
            .trace_object(address)?
            .ok_or_else(|| invalid("output_object_id"))?;
        if output.schema != "ansi.shell_output.v1" || output.kind != "shell_output" {
            return Err(invalid("output_object_id"));
        }
    }
    record.cursor = 0;
    record.object_id = None;
    let mut data = serde_json::to_value(&record)
        .map_err(|_error| invalid("command_record"))?
        .as_object()
        .cloned()
        .ok_or_else(|| invalid("command_record"))?;
    data.remove("cursor");
    data.remove("object_id");
    let mut links = Vec::new();
    if let Some(address) = &record.output_object_id {
        links.push(address.clone());
    }
    let object = Object {
        kind: "shell_command".to_owned(),
        schema: "ansi.shell_command.v1".to_owned(),
        data,
        links,
    };
    let address = object
        .content_address()
        .map_err(|_error| invalid("command_record"))?
        .to_string();
    objects.push((address.clone(), object));
    let mut references = Vec::new();
    for (address, object) in &objects {
        references.push((address.as_str(), object));
    }
    dispatch.persist_trace(&references, &[])?;
    event.payload = json!({
        "id": record.id,
        "actor": record.actor,
        "session": record.session,
        "outcome": record.outcome,
        "object_id": address,
    })
    .as_object()
    .cloned()
    .ok_or_else(|| invalid("command_record"))?;
    dispatch.append_trusted_event(event)
}

/// Selects which agent an interactive session runs as.
#[derive(Clone, Debug)]
pub enum InteractiveAgent {
    /// The built-in agent, optionally with replaced instructions.
    BuiltIn {
        /// Replaces the default instructions when set.
        instructions: Option<String>,
    },
    /// An agent declared in the workspace's `agents` directory.
    Declared(String),
}

/// Configures one interactive host.
pub struct InteractiveConfig {
    /// The directory the session works in.
    pub workspace: PathBuf,
    /// The shared runtime database.
    pub database: PathBuf,
    /// The agent the session runs as.
    pub agent: InteractiveAgent,
    /// Resumes an existing session instead of starting a fresh one.
    pub session: Option<String>,
    /// Names the session with its first turn.
    pub name: Option<String>,
    /// Caps the model calls one turn may use.
    pub step_budget: StepBudget,
}

/// Runs interactive sessions on the runtime without a server.
pub struct InteractiveHost {
    backend: Backend,
    revision: ProjectRevision,
    revisions: ProjectRevisionStore,
    workspace: PathBuf,
    agent: AgentSpec,
    session: String,
    name: Option<String>,
    pending_name: Option<String>,
    cancellation: Arc<AtomicBool>,
    host: Box<dyn InterpreterHost>,
    skills: SkillCatalog,
    pending_notices: Vec<String>,
    guard: Option<tempfile::TempDir>,
    plugins: Option<Arc<LazyPluginService>>,
    plugin_facts: PluginFacts,
    invocation: InvocationContext,
    input_evidence: Option<String>,
    question_poll: Option<QuestionPoll>,
    plugin_journal: Arc<dyn PluginJournal>,
}

type QuestionPoll = Box<dyn FnMut(&str) -> Result<(), InterpreterError>>;

impl InteractiveHost {
    /// Starts the runtime for one workspace and opens or resumes a session.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the agent cannot be loaded, the
    /// runtime cannot start, or the requested session does not exist.
    pub fn open(config: InteractiveConfig) -> Result<Self, InterpreterError> {
        Self::start(config, None)
    }

    /// Opens or resumes a session on the server listening at `socket`.
    ///
    /// Turns are submitted to the server and followed through its event
    /// notifications; the journal is read from the shared database directly.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the server refuses the connection or
    /// the requested session does not exist.
    pub fn attach(config: InteractiveConfig, socket: &Path) -> Result<Self, InterpreterError> {
        Self::start(config, Some(socket.to_path_buf()))
    }

    fn start(
        config: InteractiveConfig,
        attach_to: Option<PathBuf>,
    ) -> Result<Self, InterpreterError> {
        let InteractiveConfig {
            workspace,
            database,
            agent,
            session,
            name,
            step_budget,
        } = config;
        let retained_job = match session.as_deref() {
            Some(id) if id.starts_with("job-") => {
                let dispatch = ansi_dispatch::Dispatch::open(&database)
                    .map_err(|error| session_error(error.to_string()))?;
                super::runtime_services::job_contexts(&dispatch)
                    .map_err(|error| session_error(error.to_string()))?
                    .into_iter()
                    .find(|job| job.id == id)
            }
            Some(_session) => None,
            None => None,
        };
        let workspace = retained_job
            .as_ref()
            .map_or(workspace, |job| job.workspace.directory.clone());
        let pending_name = match name {
            Some(name) => Some(validate_session_name(&name)?),
            None => None,
        };
        let workspace = fs::canonicalize(&workspace).map_err(|error| {
            session_error(format!(
                "cannot resolve workspace {}: {error}",
                workspace.display()
            ))
        })?;
        let skills = discover_skills(&workspace);
        let (revision, agent) = if let Some(job) = &retained_job {
            let revisions = ProjectRevisionStore::new(
                database
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("revisions"),
            );
            let revision = revisions
                .load(&job.revision_id)
                .map_err(|error| session_error(error.to_string()))?
                .ok_or_else(|| session_error("the job's pinned revision is unavailable"))?;
            let agent = revision
                .agent(&job.agent)
                .cloned()
                .ok_or_else(|| session_error("the job's agent is absent"))?;
            (revision, agent)
        } else {
            match agent {
                InteractiveAgent::BuiltIn { instructions } => {
                    let spec = built_in_agent(instructions.as_deref(), step_budget)?;
                    let mut agents = BTreeMap::new();
                    agents.insert(spec.slug.clone(), spec.clone());
                    let revision = ProjectRevision::from_agents(&workspace, agents)
                        .map_err(|error| session_error(error.to_string()))?;
                    (revision, spec)
                }
                InteractiveAgent::Declared(slug) => {
                    let revision = ProjectRevision::load(&workspace)
                        .map_err(|error| session_error(error.to_string()))?;
                    let Some(spec) = revision.agent(&slug).cloned() else {
                        return Err(SessionError::not_found(format!(
                            "agent {slug} is not declared in {}",
                            workspace.join("agents").display()
                        ))
                        .into());
                    };
                    (revision, spec)
                }
            }
        };
        let parent = database.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            session_error(format!(
                "cannot create runtime directory {}: {error}",
                parent.display()
            ))
        })?;
        let revisions = ProjectRevisionStore::new(parent.join("revisions"));
        revisions
            .record(&revision)
            .map_err(|error| session_error(error.to_string()))?;
        let backend = match attach_to {
            Some(socket) => Backend::attach(&socket, &database)
                .map_err(|error| session_error(error.to_string()))?,
            None => Backend::Local(
                Runtime::start_interactive(&database, revision.clone())
                    .map_err(|error| session_error(error.to_string()))?,
            ),
        };
        let (plugin_sender, plugin_facts) = mpsc::channel();
        let mut host = Self {
            invocation: match retained_job {
                Some(job) => InvocationContext::Job {
                    cwd: job.workspace.cwd.clone(),
                    job: Box::new(job),
                },
                None => InvocationContext::Standalone {
                    cwd: super::runtime::agent_base_directory(&agent, &workspace),
                },
            },
            backend,
            revision,
            revisions,
            workspace,
            agent,
            session: String::new(),
            name: None,
            pending_name,
            cancellation: Arc::new(AtomicBool::new(false)),
            host: Box::new(DetachedHost),
            skills,
            pending_notices: Vec::new(),
            guard: None,
            plugins: None,
            plugin_facts,
            plugin_journal: Arc::new(ChannelJournal {
                sender: Mutex::new(plugin_sender),
            }),
            input_evidence: None,
            question_poll: None,
        };
        match session {
            Some(selector) => {
                let session = host.resolve_session(&selector)?;
                host.session = session;
                host.name = host.current_name()?;
                host.recover_interrupted_calls()?;
            }
            None => host.session = fresh_session_id(),
        }
        host.plugins = match &host.backend {
            Backend::Local(runtime) => Some(runtime.plugins()),
            Backend::Remote { .. } => match own_plugin_service() {
                Ok(service) => Some(service),
                Err(error) => {
                    host.pending_notices
                        .push(format!("plugins are unavailable this session: {error}"));
                    None
                }
            },
        };
        Ok(host)
    }

    /// Replaces the terminal-facing host used for shells and diffs.
    #[must_use]
    pub fn with_host(mut self, host: impl InterpreterHost + 'static) -> Self {
        self.host = Box::new(host);
        self
    }

    /// Selects this client's turn policy without moving the session's project root.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the invocation directory is unavailable.
    pub fn configure_invocation(
        &mut self,
        mut context: InvocationContext,
        input: Option<String>,
    ) -> Result<(), InterpreterError> {
        let cwd = context.cwd();
        let cwd = fs::canonicalize(cwd).map_err(|error| {
            session_error(format!(
                "cannot resolve invocation directory {}: {error}",
                cwd.display()
            ))
        })?;
        if !cwd.is_dir() {
            return Err(session_error("the invocation directory is not a directory"));
        }
        match &mut context {
            InvocationContext::Standalone { cwd: directory }
            | InvocationContext::Shell { cwd: directory, .. }
            | InvocationContext::Job { cwd: directory, .. } => *directory = cwd,
        }
        self.invocation = context;
        self.set_input_evidence(input);
        Ok(())
    }

    /// Keeps piped material distinct from the person's instruction.
    pub fn set_input_evidence(&mut self, input: Option<String>) {
        self.input_evidence = input;
    }

    /// Returns the workspace the session works in.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Returns the slug of the agent the session runs as.
    #[must_use]
    pub fn agent_slug(&self) -> &str {
        &self.agent.slug
    }

    pub(crate) fn revision_id(&self) -> &str {
        self.revision.revision_id()
    }

    pub(crate) fn set_question_poll(&mut self, poll: QuestionPoll) {
        self.question_poll = Some(poll);
    }

    /// Returns the name of the model the session's agent resolves to, when
    /// a profile is configured.
    #[must_use]
    pub fn model_name(&self) -> Option<String> {
        host_model::selection(self.agent.model.as_ref(), &self.workspace)
            .ok()
            .map(|selection| selection.name)
    }

    /// Keeps a value alive for as long as the host, such as a temporary
    /// directory holding an ephemeral database.
    #[must_use]
    pub fn keep(mut self, guard: Option<tempfile::TempDir>) -> Self {
        self.guard = guard;
        self
    }

    /// Switches to the most recently active session in this workspace.
    ///
    /// Returns the session when one exists; a workspace without sessions is
    /// left on the fresh session.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the journal cannot be read.
    pub fn resume_latest(&mut self) -> Result<Option<String>, InterpreterError> {
        let mut latest: Option<(u64, String)> = None;
        for summary in self.sessions()? {
            if summary.id == self.session && summary.preview.is_none() {
                continue;
            }
            let session = summary.id.clone();
            let cursor = {
                let session = session.clone();
                self.project(move |projection| projection.latest_cursor(&session))?
            };
            let newer = match &latest {
                Some((best, _session)) => cursor > *best,
                None => true,
            };
            if newer {
                latest = Some((cursor, session));
            }
        }
        let Some((_cursor, session)) = latest else {
            return Ok(None);
        };
        self.session = session.clone();
        self.name = self.current_name()?;
        self.recover_interrupted_calls()?;
        Ok(Some(session))
    }

    /// Returns the current session's name from the journal.
    fn current_name(&self) -> Result<Option<String>, InterpreterError> {
        let session = self.session.clone();
        self.project(move |projection| Ok(projection.session_names()?.remove(&session)))
    }

    /// Names or unnames the current session. A name another session already
    /// carries is refused when it is visible here; two attached clients can
    /// still race, and resolution then reports the name as ambiguous.
    fn rename(&mut self, name: Option<&str>) -> Result<(), InterpreterError> {
        let name = match name {
            Some(name) => Some(validate_session_name(name)?),
            None => None,
        };
        if let Some(name) = &name {
            let taken = self.sessions()?.into_iter().any(|summary| {
                summary.id != self.session && summary.name.as_deref() == Some(name.as_str())
            });
            if taken {
                return Err(SessionError::invalid(format!(
                    "session name {name} is already in use"
                ))
                .into());
            }
        }
        let event = session_name_event(&self.session, name.as_deref(), now_ms()?);
        self.append_event(event)?;
        self.name = name;
        Ok(())
    }

    /// Stops the runtime actor.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the actor did not stop cleanly.
    pub fn shutdown(self) -> Result<(), InterpreterError> {
        self.backend
            .shutdown()
            .map_err(|error| session_error(error.to_string()))
    }

    /// Describes where turns run, for the prompt header.
    #[must_use]
    pub fn backend_description(&self) -> String {
        self.backend.describe()
    }

    fn text(
        &mut self,
        text: String,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let text = self.shell_prompt(text)?;
        let turn = self.next_turn();
        let started = Instant::now();
        emit(InterpreterEvent::TurnStarted {
            turn,
            input: text.clone(),
        });
        self.cancellation.store(false, Ordering::SeqCst);
        let source = self.backend.progress();
        let submitted = self
            .backend
            .submit_turn(
                &text,
                &self.agent,
                &self.session,
                self.revision.revision_id(),
                &self.invocation,
            )
            .map_err(|error| session_error(error.to_string()))?;
        self.follow_submitted(submitted, source, turn, started, &mut || Ok(()), emit)
    }

    pub(crate) fn follow_job(
        &mut self,
        job: &Value,
        poll: &mut dyn FnMut() -> Result<(), InterpreterError>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let queue = job
            .get("queue_item_id")
            .and_then(Value::as_str)
            .ok_or_else(|| session_error("the job has no queue identity"))?;
        let run = job
            .get("run_id")
            .and_then(Value::as_str)
            .ok_or_else(|| session_error("the job has no run identity"))?;
        let submitted = super::SubmittedTurn {
            queue_item_id: queue
                .parse::<QueueItemId>()
                .map_err(|error| session_error(error.to_string()))?,
            run_id: run.to_owned(),
        };
        let turn = self.next_turn().saturating_sub(1).max(1);
        emit(InterpreterEvent::TurnStarted {
            turn,
            input: job["objective"].as_str().unwrap_or_default().to_owned(),
        });
        self.follow_submitted(
            submitted,
            super::backend::ProgressSource::Remote { after: 0 },
            turn,
            Instant::now(),
            poll,
            emit,
        )
    }

    fn follow_submitted(
        &mut self,
        submitted: super::SubmittedTurn,
        mut source: super::backend::ProgressSource,
        turn: u64,
        started: Instant,
        poll: &mut dyn FnMut() -> Result<(), InterpreterError>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let shell = self.invocation.is_shell();
        let queue_item_id = submitted.queue_item_id.clone();
        if let Some(name) = self.pending_name.take()
            && let Err(InterpreterError::Session(error)) = self.rename(Some(&name))
        {
            emit(InterpreterEvent::Error(error.to_string()));
        }
        let mut streamed = false;
        let mut pending_text = String::new();
        let mut cancel_requested = false;
        let mut activity = ActivityTracker::new();
        activity.start(ActivityKind::Thinking { attempt: 1 }, emit);
        let attempt = loop {
            poll()?;
            if let Some(poll) = &mut self.question_poll {
                poll(&self.session)?;
            }
            if self.cancellation.load(Ordering::SeqCst) && !cancel_requested {
                cancel_requested = true;
                self.backend
                    .cancel_turn(&submitted, &self.session)
                    .map_err(|error| session_error(error.to_string()))?;
            }
            let progress = self.backend.poll_progress(&mut source, &queue_item_id);
            let mut reported = false;
            for update in progress {
                reported = true;
                match update {
                    TurnProgress::Observation(observation) => {
                        let completed_tool = match &observation {
                            Observation::ToolCallFinished {
                                name: _,
                                capability_id: _,
                                status: _,
                                result: _,
                            } => true,
                            Observation::TextDelta { text: _ } => {
                                streamed = true;
                                false
                            }
                            Observation::ToolCallStarted {
                                name: _,
                                capability_id: _,
                                input: _,
                            }
                            | Observation::ReasoningDelta { text: _ }
                            | Observation::Status { status: _, text: _ } => false,
                        };
                        if !completed_tool {
                            activity.observe(&observation, emit);
                        }
                        for event in progress_events(observation) {
                            emit_shell_progress(event, shell, &mut pending_text, emit);
                        }
                        if completed_tool {
                            activity.tool_finished(emit);
                        }
                    }
                    TurnProgress::Event(event) => {
                        if event.session_id.as_deref() != Some(self.session.as_str()) {
                            continue;
                        }
                        let completed_tool = event.event_type == TOOL_COMPLETED_EVENT
                            || event.event_type == TOOL_FAILED_EVENT;
                        if !completed_tool {
                            activity.observe_event(&event, &queue_item_id, emit);
                        }
                        for output in recorded_output(&event) {
                            if let RecordedOutput::AssistantText(_text) = &output {
                                streamed = true;
                            }
                            emit_shell_progress(
                                InterpreterEvent::from(output),
                                shell,
                                &mut pending_text,
                                emit,
                            );
                        }
                        if completed_tool {
                            activity.observe_event(&event, &queue_item_id, emit);
                        }
                    }
                }
            }
            if reported {
                continue;
            }
            if let Some(attempt) = self.finished_turn(&queue_item_id)? {
                let Some(attempt) = attempt else {
                    activity.finish(emit);
                    emit(InterpreterEvent::TurnFinished {
                        turn,
                        outcome: TurnOutcome::Cancelled,
                        steps: 0,
                        elapsed_millis: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                    });
                    self.cancellation.store(false, Ordering::SeqCst);
                    return Ok(InterpreterOutcome::Continue);
                };
                break attempt;
            }
            activity.tick(emit);
            std::thread::sleep(PROGRESS_POLL);
        };
        activity.finish(emit);
        let run_id = attempt
            .run_id()
            .map(|run| run.as_str().to_owned())
            .unwrap_or_default();
        let events = self.run_events(&run_id)?;
        if !streamed && !shell {
            for event in &events {
                if event.event_type != MODEL_CALL_EVENT {
                    continue;
                }
                let content = event
                    .payload
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !content.is_empty() {
                    emit(InterpreterEvent::AssistantText(content.to_owned()));
                }
            }
        }
        let mut outcome = match attempt.status() {
            AttemptStatus::Completed => TurnOutcome::Succeeded,
            AttemptStatus::Cancelled => TurnOutcome::Cancelled,
            AttemptStatus::Failed => {
                emit(InterpreterEvent::Error(
                    attempt.error().unwrap_or("the turn failed").to_owned(),
                ));
                TurnOutcome::Failed
            }
            AttemptStatus::Running => TurnOutcome::Failed,
        };
        if events
            .iter()
            .any(|event| event.event_type == "ansi.job.blocked")
        {
            outcome = TurnOutcome::Blocked;
            emit(InterpreterEvent::Error(
                "a strict filter needs a decision; run it with a controlling terminal".to_owned(),
            ));
        }
        if events
            .iter()
            .any(|event| event.event_type == "ansi.job.interrupted")
        {
            outcome = TurnOutcome::Failed;
            emit(InterpreterEvent::Error(
                "the runtime stopped; effects may be incomplete and were not replayed".to_owned(),
            ));
        }
        if shell && outcome == TurnOutcome::Succeeded {
            let answer = crate::host::projection::completed_answer(&events).and_then(|answer| {
                answer.ok_or("The shell turn ended without a retained final answer.")
            });
            match answer {
                Ok(answer) => {
                    if !answer.is_empty() {
                        emit(InterpreterEvent::AssistantText(answer.to_owned()));
                    }
                }
                Err(error) => {
                    outcome = TurnOutcome::Failed;
                    emit(InterpreterEvent::Error(error.to_owned()));
                }
            }
        }
        let mut steps = 0;
        for event in &events {
            if event.event_type == MODEL_CALL_EVENT {
                steps += 1;
            }
        }
        emit(InterpreterEvent::TurnFinished {
            turn,
            outcome,
            steps,
            elapsed_millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
        self.cancellation.store(false, Ordering::SeqCst);
        Ok(InterpreterOutcome::Continue)
    }

    /// Returns the turn's last attempt once its queue item is terminal. A
    /// failed attempt that dispatch will retry leaves the turn open.
    fn finished_turn(
        &self,
        queue_item_id: &QueueItemId,
    ) -> Result<Option<Option<Attempt>>, InterpreterError> {
        let id = queue_item_id.clone();
        let terminal = self
            .backend
            .query(move |dispatch| {
                let items = dispatch.list_queue_items()?;
                Ok(items.iter().any(|item| {
                    item.id() == &id
                        && matches!(
                            item.status(),
                            QueueItemStatus::Completed
                                | QueueItemStatus::Cancelled
                                | QueueItemStatus::DeadLettered
                        )
                }))
            })
            .map_err(|error| session_error(error.to_string()))?;
        if !terminal {
            return Ok(None);
        }
        let queue_item_id = queue_item_id.clone();
        let attempts = self
            .backend
            .query(|dispatch| dispatch.list_attempts())
            .map_err(|error| session_error(error.to_string()))?;
        let mut latest: Option<Attempt> = None;
        for attempt in attempts {
            if attempt.queue_item_id() != &queue_item_id {
                continue;
            }
            let newer = match &latest {
                Some(previous) => attempt.attempt_number() >= previous.attempt_number(),
                None => true,
            };
            if newer {
                latest = Some(attempt);
            }
        }
        Ok(Some(latest))
    }

    fn run_events(&self, run_id: &str) -> Result<Vec<Event>, InterpreterError> {
        let run_id = run_id.to_owned();
        self.project(move |projection| projection.run_events(&run_id))
    }

    fn session_events(&self, session: &str) -> Result<Vec<Event>, InterpreterError> {
        let session = session.to_owned();
        self.project(move |projection| projection.session_events(&session))
    }

    /// Runs one projection query on the actor's dispatch connection.
    fn project<T>(
        &self,
        query: impl FnOnce(Projection<'_>) -> Result<T, ansi_dispatch::DispatchError> + Send + 'static,
    ) -> Result<T, InterpreterError>
    where
        T: Send + 'static,
    {
        self.backend
            .query(move |dispatch| query(Projection::new(dispatch)))
            .map_err(|error| session_error(error.to_string()))
    }

    fn append_event(&self, event: Event) -> Result<(), InterpreterError> {
        self.backend
            .append(event)
            .map_err(|error| session_error(error.to_string()))
    }

    /// Leases the session's plugins to a person's shell.
    ///
    /// A person may run every installed plugin; their command is its own
    /// approval. A plugin store that cannot be read is reported once and
    /// leaves the shell without plugins.
    fn plugin_lease(&mut self) -> Option<ShellLease> {
        let plugins = self.plugins.as_ref()?;
        let installed = match plugins.installed() {
            Ok(installed) => installed,
            Err(error) => {
                self.pending_notices.push(format!(
                    "plugins are unavailable: {error}; reinstall with ansi plugins install"
                ));
                return None;
            }
        };
        if installed.is_empty() {
            return None;
        }
        let mut grants = BTreeMap::new();
        for plugin in &installed {
            grants.insert(
                plugin.manifest.name.as_str().to_owned(),
                ansi_plugin::Grants::new([
                    ansi_plugin::Permission::Read,
                    ansi_plugin::Permission::Write,
                ]),
            );
        }
        let request = LeaseRequest {
            session_id: self.session.clone(),
            source: ansi_plugin::Source::Human,
            source_label: "user".to_owned(),
            grants,
            web_search: None,
            event_id: None,
            journal: Arc::clone(&self.plugin_journal),
        };
        let leased = plugins
            .service()
            .map_err(|error| error.to_string())
            .and_then(|service| service.lease(request).map_err(|error| error.to_string()));
        match leased {
            Ok(lease) => Some(lease),
            Err(error) => {
                self.pending_notices
                    .push(format!("plugins are unavailable: {error}"));
                None
            }
        }
    }

    /// Appends the plugin calls a person's shell made, once it has returned.
    ///
    /// The service journals from its own thread through a channel; the facts
    /// reach the journal here, on the session's thread, in order.
    fn append_plugin_facts(&self) -> Result<(), InterpreterError> {
        while let Ok((event_id, draft)) = self.plugin_facts.try_recv() {
            let event = Event::from_draft(&event_id, now_ms()?, draft);
            self.append_event(event)?;
        }
        Ok(())
    }

    /// Returns this session's turns: its queue items in the order they were queued.
    fn turns(&self, session: &str) -> Result<Vec<QueueItem>, InterpreterError> {
        let session = session.to_owned();
        self.project(move |projection| projection.turns(&session))
    }

    fn turn_input(&self, item: &QueueItem) -> Result<String, InterpreterError> {
        let item = item.clone();
        self.project(move |projection| projection.turn_input(&item))
    }

    fn turn_run(&self, item: &QueueItem) -> Result<Option<String>, InterpreterError> {
        let item = item.clone();
        self.project(move |projection| projection.turn_run(&item))
    }

    fn selected_turn(&self, number: u64) -> Result<Option<QueueItem>, InterpreterError> {
        let session = self.session.clone();
        self.project(move |projection| projection.turn(&session, number))
    }

    fn history(&self) -> Result<Vec<TurnSummary>, InterpreterError> {
        let session = self.session.clone();
        self.project(move |projection| projection.history(&session))
    }

    fn show(
        &self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let session = self.session.clone();
        let turn = self.project(move |projection| projection.turn_inspection(&session, number))?;
        let Some(turn) = turn else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        self.emit_inspection(InterpreterInspection::Turn(Box::new(turn)), emit)
    }

    fn output(
        &self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        let session = self.session.clone();
        let output = self.project(move |projection| projection.command_output(&session, number))?;
        let Some(output) = output else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(());
        };
        self.emit_inspection(InterpreterInspection::CommandOutput(Box::new(output)), emit)
    }

    fn request(
        &self,
        turn: Option<u64>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<Option<RequestInspection>, InterpreterError> {
        let number = match turn {
            Some(number) => number,
            None => self.next_turn().saturating_sub(1),
        };
        let model = host_model::resolve(self.agent.model.as_ref(), &self.workspace, &self.session)
            .map(|resolved| resolved.selection)
            .ok();
        let provider = model
            .as_ref()
            .map(|model| model.api.clone())
            .unwrap_or_default();
        let model = model.map(|model| model.name).unwrap_or_default();
        let session = self.session.clone();
        let request = self
            .project(move |projection| projection.request(&session, number, &provider, &model))?;
        if request.is_none() {
            emit(InterpreterEvent::Error(match turn {
                Some(turn) => format!("turn {turn} has no model request"),
                None => "no model request has been sent".to_owned(),
            }));
        }
        Ok(request)
    }

    fn context(&self) -> Result<ContextPreview, InterpreterError> {
        let session = self.session.clone();
        let timeline = self
            .backend
            .query(move |dispatch| {
                Ok(timeline::session_timeline(
                    dispatch,
                    &session,
                    Some(u64::MAX),
                ))
            })
            .map_err(|error| session_error(error.to_string()))?
            .map_err(|error| session_error(error.to_string()))?;
        let tool_profile =
            host_model::resolve(self.agent.model.as_ref(), &self.workspace, &self.session)
                .map(|resolved| resolved.selection.tool_profile)
                .unwrap_or(ToolProfile::Native);
        let mut tools = Vec::new();
        for capability in tool_profile.resolve(&ansi_agent::native_capabilities()) {
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": capability.model_name,
                    "description": capability.model_description,
                    "parameters": capability.model_input_schema,
                },
            }));
        }
        let input = PromptInput {
            timeline,
            system: Some(instructions_with_skills(&self.agent, &self.workspace)),
            tools,
            ..PromptInput::default()
        };
        let environment = PromptEnvironment {
            working_directory: self.workspace.display().to_string(),
            calendar_date: Utc::now().date_naive().to_string(),
        };
        let prompt =
            build_prompt(&input, &environment).map_err(|error| session_error(error.to_string()))?;
        let mut messages = Vec::new();
        let mut characters = 0;
        let mut system_prompt = String::new();
        for message in prompt.model_input.messages {
            characters += Value::Object(message.clone()).to_string().chars().count();
            if message.get("role").and_then(Value::as_str) == Some("system") {
                system_prompt = message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                continue;
            }
            messages.push(Value::Object(message));
        }
        Ok(ContextPreview {
            system_prompt,
            messages,
            tools: prompt.model_input.tools,
            estimated_input_tokens: characters.div_ceil(4),
        })
    }

    fn sessions(&self) -> Result<Vec<InterpreterSessionSummary>, InterpreterError> {
        let first_items = self.project(|projection| projection.first_turns())?;
        let mut names = self.project(|projection| projection.session_names())?;
        let mut sessions = Vec::new();
        for (session, item) in first_items {
            if !self.belongs_to_workspace(&item)? {
                continue;
            }
            sessions.push(InterpreterSessionSummary {
                name: names.remove(&session),
                id: session.clone(),
                preview: Some(self.turn_input(&item)?),
                current: session == self.session,
            });
        }
        for (session, workspace) in self.project(|projection| projection.shell_bindings())? {
            if workspace != self.workspace || sessions.iter().any(|summary| summary.id == session) {
                continue;
            }
            sessions.push(InterpreterSessionSummary {
                name: names.remove(&session),
                current: session == self.session,
                id: session,
                preview: None,
            });
        }
        if !sessions.iter().any(|summary| summary.current) {
            sessions.push(InterpreterSessionSummary {
                id: self.session.clone(),
                name: self.name.clone(),
                preview: None,
                current: true,
            });
        }
        Ok(sessions)
    }

    fn shell_prompt(&mut self, instruction: String) -> Result<String, InterpreterError> {
        let mut observations = Vec::new();
        let mut omitted = 0;
        if self.invocation.is_shell() {
            let session = self.session.clone();
            let records = self.project(move |projection| {
                let mut after = 0;
                for event in projection.session_events(&session)? {
                    if timeline::user_message(&event).is_some() {
                        after = event.cursor.unwrap_or(after);
                    }
                }
                projection.shell_commands(&session, after)
            })?;
            let mut bytes = 0;
            for record in records.into_iter().rev() {
                if record.actor != "human" || record.completed_ms.is_none() {
                    continue;
                }
                let value = serde_json::to_value(&record)
                    .map_err(|error| session_error(error.to_string()))?;
                let size = value.to_string().len();
                if bytes + size > SHELL_OBSERVATION_LIMIT {
                    omitted += 1;
                    continue;
                }
                observations.push(value);
                bytes += size;
            }
            observations.reverse();
        }
        let input = self.input_evidence.take();
        if observations.is_empty() && input.is_none() && omitted == 0 {
            return Ok(instruction);
        }
        let mut message = String::from("{\"observations\":");
        message.push_str(
            &serde_json::to_string(&observations)
                .map_err(|error| session_error(error.to_string()))?,
        );
        message.push_str(&format!(",\"observations_omitted\":{omitted}"));
        message.push_str(",\"stdin\":");
        let input = input.map(|content| json!({"source": "stdin", "content": content}));
        message.push_str(
            &serde_json::to_string(&input).map_err(|error| session_error(error.to_string()))?,
        );
        message.push_str(",\"instruction\":");
        message.push_str(
            &serde_json::to_string(&instruction)
                .map_err(|error| session_error(error.to_string()))?,
        );
        message.push('}');
        Ok(message)
    }

    fn belongs_to_workspace(&self, item: &QueueItem) -> Result<bool, InterpreterError> {
        let Some(revision_id) = item.project_revision() else {
            return Ok(false);
        };
        if revision_id == self.revision.revision_id() {
            return Ok(true);
        }
        let revision = self
            .revisions
            .load(revision_id)
            .map_err(|error| session_error(error.to_string()))?;
        Ok(revision.is_some_and(|revision| revision.project_root() == self.workspace))
    }

    fn resolve_session(&self, selector: &str) -> Result<String, InterpreterError> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(SessionError::invalid("session id cannot be empty").into());
        }
        let sessions = self.sessions()?;
        let mut named = Vec::new();
        let mut prefixed = Vec::new();
        for summary in sessions {
            if summary.id == selector {
                return Ok(summary.id);
            }
            if summary.name.as_deref() == Some(selector) {
                named.push(summary.id.clone());
            }
            if summary.id.starts_with(selector) {
                prefixed.push(summary.id);
            }
        }
        let matches = if named.is_empty() { prefixed } else { named };
        match matches.as_slice() {
            [session] => Ok(session.clone()),
            [] => Err(SessionError::not_found(format!(
                "session {selector} does not exist in this workspace"
            ))
            .into()),
            _several => {
                Err(SessionError::invalid(format!("session {selector} is ambiguous")).into())
            }
        }
    }

    fn switch(&mut self, selector: &str) -> Result<InterpreterOutcome, InterpreterError> {
        let session = self.resolve_session(selector)?;
        if session == self.session {
            return Ok(InterpreterOutcome::Continue);
        }
        self.session = session.clone();
        self.name = self.current_name()?;
        self.recover_interrupted_calls()?;
        Ok(InterpreterOutcome::SessionChanged(session))
    }

    fn fork(
        &mut self,
        number: u64,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        let Some(item) = self.selected_turn(number)? else {
            emit(InterpreterEvent::Error(format!(
                "turn {number} does not exist"
            )));
            return Ok(InterpreterOutcome::Continue);
        };
        let mut parent_cursor = 0;
        if let Some(run) = self.turn_run(&item)? {
            for event in self.run_events(&run)? {
                parent_cursor = parent_cursor.max(event.cursor.unwrap_or(0));
            }
        }
        if let Some(event) = self.event(item.event_id())? {
            parent_cursor = parent_cursor.max(event.cursor.unwrap_or(0));
        }
        let fork = fresh_session_id();
        let event = Event::from_draft(
            &format!("fork_{}", Uuid::new_v4()),
            now_ms()?,
            DraftEvent {
                event_type: FORK_EVENT.to_owned(),
                source: "user".to_owned(),
                payload: json!({
                    "parent_session": self.session,
                    "parent_cursor": parent_cursor,
                    "turn": number,
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
                idempotency_key: None,
                caused_by: Some(item.event_id().to_owned()),
                session_id: Some(fork.clone()),
                run_id: None,
                turn_id: None,
            },
        );
        self.append_event(event)?;
        self.session = fork.clone();
        self.name = None;
        Ok(InterpreterOutcome::SessionChanged(fork))
    }

    fn event(&self, id: &str) -> Result<Option<Event>, InterpreterError> {
        let id = id.to_owned();
        self.backend
            .query(move |dispatch| dispatch.get_event(&id))
            .map_err(|error| session_error(error.to_string()))
    }

    fn shell(
        &mut self,
        input: ShellInput,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match input {
            ShellInput::Inherited(invocation) => {
                let lease = self.plugin_lease();
                let environment = lease
                    .as_ref()
                    .map(|lease| lease.environment.clone())
                    .unwrap_or_default();
                let status = self
                    .host
                    .run_shell(&invocation, &self.workspace, &environment);
                if let (Some(plugins), Some(lease)) = (&self.plugins, &lease)
                    && let Some(service) = plugins.started()
                {
                    service.release(&lease.token);
                }
                self.append_plugin_facts()?;
                let status = status?;
                let process = match &invocation {
                    UserShellInvocation::Interactive => "shell".to_owned(),
                    UserShellInvocation::Command(command) => command.clone(),
                };
                if let Some(message) = status.failure_message(&process) {
                    emit(InterpreterEvent::Error(message));
                }
            }
            ShellInput::Captured(command) => {
                emit(InterpreterEvent::ShellCommand(command.clone()));
                let lease = self.plugin_lease();
                let environment = lease
                    .as_ref()
                    .map(|lease| lease.environment.clone())
                    .unwrap_or_default();
                let finished = run_captured(&command, &self.workspace, &environment);
                if let (Some(plugins), Some(lease)) = (&self.plugins, &lease)
                    && let Some(service) = plugins.started()
                {
                    service.release(&lease.token);
                }
                self.append_plugin_facts()?;
                emit(InterpreterEvent::CommandResult(compact_command_result(
                    &finished,
                )));
                let event = Event::from_draft(
                    &format!("shell_{}", Uuid::new_v4()),
                    now_ms()?,
                    DraftEvent {
                        event_type: SHELL_EVENT.to_owned(),
                        source: "user".to_owned(),
                        payload: shell_payload(&finished),
                        idempotency_key: None,
                        caused_by: None,
                        session_id: Some(self.session.clone()),
                        run_id: None,
                        turn_id: None,
                    },
                );
                self.append_event(event)?;
            }
        }
        Ok(InterpreterOutcome::Continue)
    }

    fn diff(
        &mut self,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        if !self.host.can_show_workspace_diff() {
            emit(InterpreterEvent::Notice(
                "the workspace diff needs a terminal".to_owned(),
            ));
            return Ok(InterpreterOutcome::Continue);
        }
        let status = self.host.show_workspace_diff(&self.workspace)?;
        if let Some(message) = status.failure_message("git diff") {
            emit(InterpreterEvent::Error(message));
        }
        Ok(InterpreterOutcome::Continue)
    }

    fn emit_inspection(
        &self,
        inspection: InterpreterInspection,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<(), InterpreterError> {
        emit(InterpreterEvent::Inspection(inspection));
        Ok(())
    }

    /// Marks tool calls the previous process accepted but never finished.
    ///
    /// A crash between a tool call and its result leaves the call without a
    /// result event. The result is recorded as interrupted, the model sees it
    /// on the next turn, and the person is told. Nothing is re-run.
    fn recover_interrupted_calls(&mut self) -> Result<(), InterpreterError> {
        let events = self.session_events(&self.session)?;
        let mut started: BTreeMap<String, Event> = BTreeMap::new();
        for event in &events {
            let Some(call_id) = event.payload.get("tool_call_id").and_then(Value::as_str) else {
                continue;
            };
            if event.event_type == TOOL_STARTED_EVENT {
                started.insert(call_id.to_owned(), event.clone());
            }
            if event.event_type == TOOL_COMPLETED_EVENT || event.event_type == TOOL_FAILED_EVENT {
                started.remove(call_id);
            }
        }
        let session_active = self.session_is_running()?;
        if session_active {
            return Ok(());
        }
        let session = self.session.clone();
        let records = self.project(move |projection| projection.shell_commands(&session, 0))?;
        for mut record in records {
            if record.actor != "agent" || record.completed_ms.is_some() {
                continue;
            }
            record.completed_ms = Some(now_ms()?);
            record.outcome = if record.executed {
                "unknown"
            } else {
                "not_executed"
            }
            .to_owned();
            self.append_event(shell_command_event(&self.session, &record))?;
        }
        for (call_id, call) in started {
            let name = call
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned();
            let mut payload = json!({
                "tool_call_id": call_id,
                "name": name,
                "status": "interrupted",
                "result": {
                    "ok": false,
                    "error": {
                        "code": "interrupted",
                        "message": "the session ended before this call returned; its outcome is unknown",
                    },
                },
                "_timeline_type": "tool_result",
            })
            .as_object()
            .cloned()
            .unwrap_or_default();
            if let Some(capability_id) = call.payload.get("capability_id") {
                payload.insert("capability_id".to_owned(), capability_id.clone());
            }
            let event = Event::from_draft(
                &format!("interrupted_{}", Uuid::new_v4()),
                now_ms()?,
                DraftEvent {
                    event_type: TOOL_FAILED_EVENT.to_owned(),
                    source: "ansi".to_owned(),
                    payload,
                    idempotency_key: None,
                    caused_by: Some(call.id.clone()),
                    session_id: call.session_id.clone(),
                    run_id: call.run_id.clone(),
                    turn_id: call.turn_id.clone(),
                },
            );
            self.append_event(event)?;
            self.pending_notices.push(format!(
                "the previous session ended while {name} was running; its outcome is unknown and it was not re-run"
            ));
        }
        Ok(())
    }

    fn session_is_running(&self) -> Result<bool, InterpreterError> {
        let session = parse_id::<SessionId>(&self.session)?;
        let status = self
            .backend
            .query(move |dispatch| Ok(dispatch.session_status(&session).ok()))
            .map_err(|error| session_error(error.to_string()))?;
        Ok(status.is_some_and(|session| session.active_run_id().is_some()))
    }
}

impl SessionHost for InteractiveHost {
    fn submit(
        &mut self,
        request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        for notice in std::mem::take(&mut self.pending_notices) {
            emit(InterpreterEvent::Notice(notice));
        }
        match request {
            InterpreterRequest::Text(text) => self.text(text, emit),
            InterpreterRequest::Shell(input) => self.shell(input, emit),
            InterpreterRequest::Command(command) => match command {
                InterpreterCommand::History => {
                    let history = self.history()?;
                    self.emit_inspection(InterpreterInspection::History(history), emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Show(number) => {
                    self.show(number, emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Output(number) => {
                    self.output(number, emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Fork(number) => self.fork(number, emit),
                InterpreterCommand::Sessions => {
                    let sessions = self.sessions()?;
                    self.emit_inspection(InterpreterInspection::Sessions(sessions), emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Switch(selector) => match self.switch(&selector) {
                    Ok(outcome) => Ok(outcome),
                    Err(InterpreterError::Session(error)) => {
                        emit(InterpreterEvent::Error(error.to_string()));
                        Ok(InterpreterOutcome::Continue)
                    }
                    Err(error) => Err(error),
                },
                InterpreterCommand::Name(name) => match self.rename(name.as_deref()) {
                    Ok(()) => {
                        let notice = match &self.name {
                            Some(name) => format!("session named {name}"),
                            None => "session name cleared".to_owned(),
                        };
                        emit(InterpreterEvent::Notice(notice));
                        Ok(InterpreterOutcome::SessionChanged(self.session.clone()))
                    }
                    Err(InterpreterError::Session(error)) => {
                        emit(InterpreterEvent::Error(error.to_string()));
                        Ok(InterpreterOutcome::Continue)
                    }
                    Err(error) => Err(error),
                },
                InterpreterCommand::Context => {
                    let preview = self.context()?;
                    self.emit_inspection(InterpreterInspection::Context(Box::new(preview)), emit)?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Skills => {
                    let inspection = SkillInspection {
                        available: self.skills.skills.clone(),
                        diagnostics: self.skills.diagnostics.clone(),
                    };
                    self.emit_inspection(
                        InterpreterInspection::Skills(Box::new(inspection)),
                        emit,
                    )?;
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Request(turn) => {
                    if let Some(request) = self.request(turn, emit)? {
                        self.emit_inspection(
                            InterpreterInspection::Request(Box::new(request)),
                            emit,
                        )?;
                    }
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::RequestDiff { before, after } => {
                    let earlier = self.request(Some(before), emit)?;
                    let later = self.request(Some(after), emit)?;
                    if let (Some(earlier), Some(later)) = (earlier, later) {
                        self.emit_inspection(
                            InterpreterInspection::RequestDiff {
                                before: Box::new(earlier),
                                after: Box::new(later),
                            },
                            emit,
                        )?;
                    }
                    Ok(InterpreterOutcome::Continue)
                }
                InterpreterCommand::Diff => self.diff(emit),
            },
        }
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::SeqCst);
    }

    fn cancellation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancellation)
    }

    fn skill_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for skill in &self.skills.skills {
            names.push(skill.name.clone());
        }
        names
    }

    fn next_turn(&self) -> u64 {
        let turns = self
            .turns(&self.session)
            .map(|turns| turns.len())
            .unwrap_or(0);
        u64::try_from(turns).unwrap_or(u64::MAX).saturating_add(1)
    }

    fn session_name(&self) -> &str {
        &self.session
    }

    fn session_display_name(&self) -> &str {
        self.name
            .as_deref()
            .or(self.pending_name.as_deref())
            .unwrap_or(&self.session)
    }
}

/// Checks a session name the way every entry point does: trimmed, 1 to 64
/// characters, none of them control characters.
pub fn validate_session_name(name: &str) -> Result<String, SessionError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(SessionError::invalid("session name cannot be empty"));
    }
    if name.chars().count() > 64 {
        return Err(SessionError::invalid(
            "session name cannot exceed 64 characters",
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(SessionError::invalid(
            "session name cannot contain control characters",
        ));
    }
    Ok(name.to_owned())
}

/// Builds the fact that names a session, or clears its name when `name` is
/// `None`.
#[must_use]
pub fn session_name_event(session: &str, name: Option<&str>, now_ms: i64) -> Event {
    Event::from_draft(
        &format!("name_{}", Uuid::new_v4()),
        now_ms,
        DraftEvent {
            event_type: NAME_EVENT.to_owned(),
            source: "user".to_owned(),
            payload: json!({ "name": name })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            idempotency_key: None,
            caused_by: None,
            session_id: Some(session.to_owned()),
            run_id: None,
            turn_id: None,
        },
    )
}

/// Builds the built-in interactive agent. Skills are not part of its
/// instructions: every agent gets its skill catalog at invocation time, see
/// [`instructions_with_skills`].
pub(crate) fn built_in_agent(
    instructions: Option<&str>,
    step_budget: StepBudget,
) -> Result<AgentSpec, InterpreterError> {
    let body = instructions
        .unwrap_or(DEFAULT_INSTRUCTIONS)
        .trim()
        .to_owned();
    let max_model_calls = match step_budget {
        StepBudget::Unlimited => usize::MAX,
        StepBudget::Limited(limit) => limit.get(),
    };
    let source = format!(
        "---\nname: Interactive\ndescription: Answers a person in an ansi session.\nsession: shared\nmax_model_calls: {max_model_calls}\nretry:\n  max_attempts: 1\n---\n{body}\n"
    );
    parse_agent(INTERACTIVE_AGENT, source.as_bytes())
        .map_err(|error| session_error(format!("cannot build the interactive agent: {error}")))
}

/// The skills a workspace offers, and what discovery had to skip.
#[derive(Clone, Debug, Default)]
pub(crate) struct SkillCatalog {
    /// Every usable skill, project skills before global ones.
    pub skills: Vec<SkillSummary>,
    /// A `SKILL.md` that does not parse, or a name an earlier root already
    /// took, one line each.
    pub diagnostics: Vec<String>,
}

/// Discovers `skills/<name>/SKILL.md` in the workspace and under `~/.ansi`.
pub(crate) fn discover_skills(workspace: &Path) -> SkillCatalog {
    let mut roots = vec![(workspace.join("skills"), "project")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push((PathBuf::from(&home).join(".ansi").join("skills"), "global"));
        roots.push((PathBuf::from(&home).join(".ansi").join("plugins"), "plugin"));
    }
    let mut catalog = SkillCatalog::default();
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (root, scope) in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for directory in paths {
            let path = directory.join("SKILL.md");
            let Ok(source) = fs::read(&path) else {
                continue;
            };
            let fallback = directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let skill = match parse_skill(&fallback, &source) {
                Ok(skill) => skill,
                Err(error) => {
                    catalog
                        .diagnostics
                        .push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            if let Some(earlier) = seen.get(&skill.name) {
                catalog.diagnostics.push(format!(
                    "{}: skill {} is shadowed by {}",
                    path.display(),
                    skill.name,
                    earlier.display()
                ));
                continue;
            }
            seen.insert(skill.name.clone(), path.clone());
            catalog.skills.push(SkillSummary {
                name: skill.name,
                description: skill.description,
                path,
                scope: scope.to_owned(),
            });
        }
    }
    catalog
}

/// Returns the agent's instructions followed by the skills it may use, so
/// the model knows what exists and where to read it. An agent without a
/// `skills:` list sees every discovered skill; a list selects by name.
#[must_use]
pub fn instructions_with_skills(agent: &AgentSpec, workspace: &Path) -> String {
    let catalog = discover_skills(workspace);
    let selected: Vec<&SkillSummary> = catalog
        .skills
        .iter()
        .filter(|skill| agent.skills_inherit || agent.skills.contains(&skill.name))
        .collect();
    let mut instructions = agent.instructions.trim().to_owned();
    instructions.push_str(&skills_section(&selected));
    instructions
}

fn skills_section(skills: &[&SkillSummary]) -> String {
    let mut section = String::new();
    if skills.is_empty() {
        return section;
    }
    section
        .push_str("\n\nSkills available in this workspace; read a skill's file before using it:\n");
    for skill in skills {
        section.push_str(&format!(
            "- {}: {} ({})\n",
            skill.name,
            skill.description,
            skill.path.display()
        ));
    }
    section
}

/// Reports every declared skill the workspace does not offer, so an agent's
/// author hears about a typo when the revision loads rather than never.
pub(crate) fn unknown_skills(
    workspace: &Path,
    agents: &BTreeMap<String, AgentSpec>,
) -> Vec<String> {
    let catalog = discover_skills(workspace);
    let mut unknown = Vec::new();
    for agent in agents.values() {
        for name in &agent.skills {
            if !catalog.skills.iter().any(|skill| &skill.name == name) {
                unknown.push(format!(
                    "agent {} declares skill {name:?}, which is not under skills/ in the workspace or ~/.ansi/skills",
                    agent.slug
                ));
            }
        }
    }
    unknown
}

/// Follows a turn's phases so the REPL can show what it is waiting on and
/// for how long. Both backends report the same boundaries, as observations
/// in this process or as committed events from a server.
struct ActivityTracker {
    active: Option<ActiveActivity>,
    running_tools: usize,
    attempt: usize,
}

struct ActiveActivity {
    kind: ActivityKind,
    started: Instant,
    reported_second: u64,
}

impl ActivityTracker {
    fn new() -> Self {
        Self {
            active: None,
            running_tools: 0,
            attempt: 1,
        }
    }

    fn start(&mut self, kind: ActivityKind, emit: &mut dyn FnMut(InterpreterEvent)) {
        self.finish(emit);
        self.active = Some(ActiveActivity {
            kind,
            started: Instant::now(),
            reported_second: 0,
        });
        emit(InterpreterEvent::Activity(InterpreterActivity {
            kind,
            elapsed_millis: 0,
        }));
    }

    fn finish(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        let Some(active) = self.active.take() else {
            return;
        };
        emit(InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: active.kind,
            elapsed_millis: elapsed_millis(active.started),
        }));
    }

    /// Re-reports the active phase once per elapsed second.
    fn tick(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        let Some(active) = &mut self.active else {
            return;
        };
        let elapsed = elapsed_millis(active.started);
        let second = elapsed / 1_000;
        if second <= active.reported_second {
            return;
        }
        active.reported_second = second;
        emit(InterpreterEvent::Activity(InterpreterActivity {
            kind: active.kind,
            elapsed_millis: elapsed,
        }));
    }

    fn observe(&mut self, observation: &Observation, emit: &mut dyn FnMut(InterpreterEvent)) {
        match observation {
            Observation::TextDelta { text } if !text.is_empty() => self.finish(emit),
            Observation::ToolCallStarted {
                name: _,
                capability_id: _,
                input: _,
            } => self.tool_started(emit),
            Observation::ToolCallFinished {
                name: _,
                capability_id: _,
                status: _,
                result: _,
            } => self.tool_finished(emit),
            Observation::TextDelta { text: _ }
            | Observation::ReasoningDelta { text: _ }
            | Observation::Status { status: _, text: _ } => {}
        }
    }

    fn observe_event(
        &mut self,
        event: &Event,
        queue_item_id: &QueueItemId,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) {
        match event.event_type.as_str() {
            TOOL_STARTED_EVENT => self.tool_started(emit),
            TOOL_COMPLETED_EVENT | TOOL_FAILED_EVENT => self.tool_finished(emit),
            MODEL_CALL_EVENT => {
                let content = event
                    .payload
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !content.is_empty() {
                    self.finish(emit);
                }
            }
            ATTEMPT_STARTED_EVENT => {
                let same_item = event.payload.get("queue_item_id").and_then(Value::as_str)
                    == Some(queue_item_id.as_str());
                let attempt = event
                    .payload
                    .get("attempt_number")
                    .and_then(Value::as_u64)
                    .and_then(|number| usize::try_from(number).ok())
                    .unwrap_or(1);
                if same_item && attempt > self.attempt {
                    self.attempt = attempt;
                    self.running_tools = 0;
                    self.start(ActivityKind::Thinking { attempt }, emit);
                }
            }
            _other => {}
        }
    }

    fn tool_started(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        self.running_tools = self.running_tools.saturating_add(1);
        if self.running_tools == 1 {
            self.start(ActivityKind::Running, emit);
        }
    }

    fn tool_finished(&mut self, emit: &mut dyn FnMut(InterpreterEvent)) {
        self.running_tools = self.running_tools.saturating_sub(1);
        if self.running_tools == 0 {
            self.start(
                ActivityKind::Thinking {
                    attempt: self.attempt,
                },
                emit,
            );
        }
    }
}

fn elapsed_millis(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn emit_shell_progress(
    event: InterpreterEvent,
    shell: bool,
    pending: &mut String,
    emit: &mut dyn FnMut(InterpreterEvent),
) {
    if !shell {
        emit(event);
        return;
    }
    match event {
        InterpreterEvent::AssistantDelta(text) => pending.push_str(&text),
        InterpreterEvent::AssistantText(text) => *pending = text,
        event @ (InterpreterEvent::ShellCommand(_) | InterpreterEvent::ActionStarted(_)) => {
            if !pending.is_empty() {
                emit(InterpreterEvent::AssistantText(std::mem::take(pending)));
            }
            emit(event);
        }
        event => emit(event),
    }
}

/// Turns a live observation into the events the REPL renders.
fn progress_events(observation: Observation) -> Vec<InterpreterEvent> {
    match observation {
        Observation::TextDelta { text } => vec![InterpreterEvent::AssistantDelta(text)],
        Observation::ReasoningDelta { text: _ } => Vec::new(),
        Observation::Status { status: _, text } => vec![InterpreterEvent::Status(text)],
        Observation::ToolCallStarted {
            name,
            capability_id,
            input,
        } => vec![tool_started(capability_id.as_ref(), &name, &input)],
        Observation::ToolCallFinished {
            name,
            capability_id,
            status: _,
            result,
        } => tool_finished(capability_id.as_ref(), &name, &result),
    }
}

/// Runs a captured shell command for the person, not the model.
fn run_captured(
    command: &str,
    workspace: &Path,
    environment: &BTreeMap<String, String>,
) -> CommandFinished {
    let started = Instant::now();
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(workspace)
        .envs(environment)
        .output();
    let duration_millis = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match output {
        Ok(output) => {
            let (stdout, stdout_truncated) = bounded(&String::from_utf8_lossy(&output.stdout));
            let (stderr, stderr_truncated) = bounded(&String::from_utf8_lossy(&output.stderr));
            let termination = match output.status.code() {
                Some(code) => CommandTermination::Exited { code },
                None => CommandTermination::Signaled {
                    signal: std::os::unix::process::ExitStatusExt::signal(&output.status),
                },
            };
            CommandFinished {
                command: command.to_owned(),
                termination,
                duration_millis,
                stdout,
                stdout_truncated,
                stderr,
                stderr_truncated,
            }
        }
        Err(error) => CommandFinished {
            command: command.to_owned(),
            termination: CommandTermination::Exited { code: -1 },
            duration_millis,
            stdout: String::new(),
            stdout_truncated: false,
            stderr: error.to_string(),
            stderr_truncated: false,
        },
    }
}

fn bounded(text: &str) -> (String, bool) {
    ansi_agent::bounded_output(text, CAPTURE_LIMIT)
}

/// Renders a captured shell run as a user message for the model's timeline.
fn shell_payload(finished: &CommandFinished) -> Map<String, Value> {
    let status = match finished.termination {
        CommandTermination::Exited { code } => format!("exit status {code}"),
        CommandTermination::Signaled { signal: _ } => "terminated by signal".to_owned(),
        CommandTermination::TimedOut => "timed out".to_owned(),
    };
    let mut content = format!("I ran `{}` in the workspace ({status}).", finished.command);
    if !finished.stdout.is_empty() {
        content.push_str(&format!("\n\nstdout:\n{}", finished.stdout));
    }
    if !finished.stderr.is_empty() {
        content.push_str(&format!("\n\nstderr:\n{}", finished.stderr));
    }
    json!({
        "command": finished.command,
        "status": status,
        "content": content,
        "_timeline_type": "user_message",
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

fn fresh_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = derive(Domain::SessionName, identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
}

fn now_ms() -> Result<i64, InterpreterError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| session_error(error.to_string()))?;
    i64::try_from(duration.as_millis()).map_err(|error| session_error(error.to_string()))
}

fn parse_id<T: FromStr>(text: &str) -> Result<T, InterpreterError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(text).map_err(|error| session_error(error.to_string()))
}

fn session_error(message: impl Into<String>) -> InterpreterError {
    SessionError::io(message).into()
}

/// The facts a person's shell produced, waiting for the session's thread.
type PluginFacts = mpsc::Receiver<(String, DraftEvent)>;

/// Hands the service's facts to the session's thread.
struct ChannelJournal {
    sender: Mutex<mpsc::Sender<(String, DraftEvent)>>,
}

impl PluginJournal for ChannelJournal {
    fn record(&self, event_id: &str, draft: &DraftEvent) -> Result<(), String> {
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sender
            .send((event_id.to_owned(), draft.clone()))
            .map_err(|_error| "the session is gone".to_owned())
    }
}

/// Prepares a plugin service for a REPL attached to a server, which is
/// another process and cannot share the server's.
fn own_plugin_service() -> Result<Arc<LazyPluginService>, InterpreterError> {
    let config = ServiceConfig::for_this_process()
        .map_err(|error| session_error(format!("plugin service: {error}")))?;
    Ok(Arc::new(LazyPluginService::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invocation_context_requires_an_explicit_mode_and_absolute_directory() {
        assert_eq!(InvocationContext::from_value(None), Ok(None));
        for value in [
            json!(null),
            json!({}),
            json!({"cwd": "/workspace"}),
            json!({"mode": "shell", "cwd": "relative"}),
            json!({"mode": "unknown", "cwd": "/workspace"}),
            json!({"mode": "shell", "cwd": "/workspace", "extra": true}),
        ] {
            assert!(
                InvocationContext::from_value(Some(&value)).is_err(),
                "{value}"
            );
        }
        for mode in ["shell", "standalone"] {
            let context = InvocationContext::from_value(Some(&json!({
                "mode": mode, "cwd": "/workspace",
            })))
            .unwrap()
            .unwrap();
            assert_eq!(context.is_shell(), mode == "shell");
            assert_eq!(context.cwd(), Path::new("/workspace"));
        }
    }

    fn workspace_with_skill() -> tempfile::TempDir {
        let workspace = tempfile::tempdir().expect("workspace");
        let release = workspace.path().join("skills").join("release");
        fs::create_dir_all(&release).expect("skill directory");
        fs::write(
            release.join("SKILL.md"),
            "---\nname: release\ndescription: Cuts a release.\n---\nTag and push.\n",
        )
        .expect("skill file");
        workspace
    }

    #[test]
    fn the_built_in_agent_sees_every_workspace_skill() {
        let workspace = workspace_with_skill();
        let agent = built_in_agent(Some("Be brief."), StepBudget::Unlimited).expect("agent parses");

        assert_eq!(agent.slug, INTERACTIVE_AGENT);
        assert!(agent.tools_inherit);
        assert!(agent.skills_inherit);
        let instructions = instructions_with_skills(&agent, workspace.path());
        assert!(instructions.starts_with("Be brief."));
        assert!(instructions.contains("release: Cuts a release."));
    }

    #[test]
    fn a_declared_agent_sees_only_the_skills_it_names() {
        let workspace = workspace_with_skill();
        let listed = parse_agent(
            "map",
            b"---\nname: Map\ndescription: Maps.\nskills: [release]\n---\nDraw maps.\n",
        )
        .expect("agent parses");
        let none = parse_agent(
            "plain",
            b"---\nname: Plain\ndescription: Plain.\nskills: []\n---\nDo plain things.\n",
        )
        .expect("agent parses");

        assert!(instructions_with_skills(&listed, workspace.path()).contains("release:"));
        assert_eq!(
            instructions_with_skills(&none, workspace.path()),
            "Do plain things."
        );
        let mut agents = BTreeMap::new();
        let typo = parse_agent(
            "typo",
            b"---\nname: Typo\ndescription: Typo.\nskills: [relaese]\n---\nOops.\n",
        )
        .expect("agent parses");
        agents.insert("typo".to_owned(), typo);
        let unknown = unknown_skills(workspace.path(), &agents);
        assert_eq!(unknown.len(), 1);
        assert!(unknown[0].contains("relaese"), "{unknown:?}");
    }
}
