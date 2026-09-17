//! Connects interactive session clients to local or detached runtimes.
//!
//! The interpreter uses the same session operations for submission, inspection,
//! interruption, and observation in either mode. Local execution can deliver live
//! model deltas; remote execution follows retained journal events. Frontend
//! disconnection is independent of turn cancellation and runtime lifetime.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ansi_agent::Observation;
use ansi_dispatch::{
    Attempt, AttemptStatus, Dispatch, DispatchError, QueueItem, QueueItemId, QueueItemStatus,
    SessionId,
};
use ansi_journal::{AppendOutcome, DraftEvent, Event};
use ansi_manifest::{AgentSpec, parse_agent, parse_skill};
use ansi_substrate::{Domain, Object, derive};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::host::backend::{Backend, TurnProgress};
use crate::host::projection::{
    MODEL_CALL_EVENT, Projection, TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT,
    tool_finished, tool_started,
};
use crate::host::timeline::{self, FORK_EVENT, NAME_EVENT};
use crate::host::{JournalRead, LocalServer, ProjectRevision, host_model};
use crate::interpreter::{
    ActivityKind, InterpreterActivity, InterpreterCommand, InterpreterError, InterpreterEvent,
    InterpreterInspection, InterpreterOutcome, InterpreterRequest, InterpreterSessionSummary,
    SessionHost, SkillInspection, SkillSummary, StepBudget, TurnOutcome,
};
use crate::transcript::SessionError;

mod activity;
use activity::*;
mod events;
pub use events::{
    ShellCommandRecord, append_session_event, shell_binding_event, shell_command_event,
};
mod skills;
pub use skills::instructions_with_skills;
pub(crate) use skills::{SkillCatalog, discover_skills, unknown_skills};
#[cfg(test)]
mod tests;

/// Names the built-in agent every plain `ansi` session runs.
pub const INTERACTIVE_AGENT: &str = "interactive";
const DEFAULT_INSTRUCTIONS: &str = "You are an expert coding assistant working inside ansi, an interactive session in the user's workspace. Use the tools to read, search, edit, and run things rather than guessing. Read a file before editing it. Keep working until the task is complete, then finish with a concise summary and the checks you ran.";
const PROGRESS_POLL: Duration = Duration::from_millis(50);
const SHELL_OBSERVATION_LIMIT: usize = 32_768;
static SESSION_NONCE: AtomicU64 = AtomicU64::new(0);

/// Retains external-execution metadata from older session records.
///
/// The runtime no longer delegates execution to the client. These fields remain
/// readable so existing sessions can resume with the runtime's current backend.
///
/// # Examples
///
/// ```
/// use ansi::host::interactive::ExternalExecution;
///
/// let execution = ExternalExecution {
///     instructions: "Commands run in the connected client's environment.".to_owned(),
/// };
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalExecution {
    /// Stores the former client's execution instructions for historical inspection.
    pub instructions: String,
}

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
        /// Delegates command execution to the connected client.
        #[serde(
            default,
            alias = "staged",
            deserialize_with = "deserialize_external_execution",
            skip_serializing_if = "Option::is_none"
        )]
        external_execution: Option<ExternalExecution>,
    },
    /// Runs an isolated child while retaining its explicit supervision lineage.
    #[serde(alias = "job")]
    Delegated {
        /// Keeps execution rooted in the child's snapshot.
        cwd: PathBuf,
        /// Makes admission facts atomic with the executable session message.
        #[serde(rename = "delegation", alias = "job")]
        child: Box<super::runtime_services::Delegation>,
    },
}

fn deserialize_external_execution<'de, D>(
    deserializer: D,
) -> Result<Option<ExternalExecution>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredExecution {
        Policy(ExternalExecution),
        Legacy(bool),
    }
    match Option::<StoredExecution>::deserialize(deserializer)? {
        Some(StoredExecution::Policy(execution)) => Ok(Some(execution)),
        Some(StoredExecution::Legacy(true)) => Ok(Some(ExternalExecution {
            instructions: "Commands execute through the connected external client.".to_owned(),
        })),
        Some(StoredExecution::Legacy(false)) | None => Ok(None),
    }
}

impl InvocationContext {
    pub(crate) fn cwd(&self) -> &Path {
        match self {
            Self::Standalone { cwd } | Self::Shell { cwd, .. } | Self::Delegated { cwd, .. } => cwd,
        }
    }

    pub(crate) fn is_shell(&self) -> bool {
        match self {
            Self::Shell { .. } | Self::Delegated { .. } => true,
            Self::Standalone { .. } => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn external_execution(&self) -> Option<&ExternalExecution> {
        match self {
            Self::Shell {
                external_execution, ..
            } => external_execution.as_ref(),
            Self::Standalone { .. } | Self::Delegated { .. } => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn strict_filter(&self) -> bool {
        match self {
            Self::Shell { strict_filter, .. } => *strict_filter,
            Self::Delegated { child, .. } => child.strict_filter,
            Self::Standalone { .. } => false,
        }
    }

    pub(crate) fn from_value(value: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        let mut value = value.clone();
        if let Value::Object(fields) = &mut value {
            fields.remove("frontend_id");
        }
        let context: Self = serde_json::from_value(value)
            .map_err(|error| format!("invalid invocation context: {error}"))?;
        if !context.cwd().is_absolute() {
            return Err("invocation cwd must be absolute".to_owned());
        }
        Ok(Some(context))
    }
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
    /// Overrides the selected agent's model profile for this host's turns.
    pub model: Option<ansi_manifest::ModelSpec>,
    /// Resumes an existing session instead of starting a fresh one.
    pub session: Option<String>,
    /// Names the session with its first turn.
    pub name: Option<String>,
    /// Caps the model calls one turn may use.
    pub step_budget: StepBudget,
}

/// A child to follow: its queue item and run, and the objective shown as the
/// turn's input.
#[derive(Clone, Debug)]
pub(crate) struct FollowedTurn {
    pub(crate) queue_item_id: String,
    pub(crate) run_id: String,
    pub(crate) objective: String,
}

/// Runs interactive sessions on the runtime without a server.
pub struct InteractiveHost {
    backend: Backend,
    frontend: String,
    revision: ProjectRevision,
    /// The socket this host reads and writes through.
    socket: PathBuf,
    /// The server this process started for a local or ephemeral run.
    local_server: Option<LocalServer>,
    workspace: PathBuf,
    agent: AgentSpec,
    session: String,
    name: Option<String>,
    pending_name: Option<String>,
    cancellation: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    skills: SkillCatalog,
    pending_notices: Vec<String>,
    guard: Option<tempfile::TempDir>,
    invocation: InvocationContext,
    input_evidence: Option<String>,
    question_poll: Option<QuestionPoll>,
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

    /// Attaches a frontend using the session's retained project and execution
    /// context, reading everything through the server at `socket`: the store,
    /// the revision archive, and the workspace stay wherever the server runs.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the server refuses the connection,
    /// the selector matches no session or several, or the session's pinned
    /// revision is no longer retained.
    pub fn connect_session(socket: &Path, selector: &str) -> Result<Self, InterpreterError> {
        let backend = Backend::attach(socket)?;
        let selector = selector.to_owned();
        let (session, item, event) = backend.query(move |dispatch| {
            let projection = Projection::new(dispatch);
            let sessions = projection.first_turns()?;
            let names = projection.session_names()?;
            let mut found = None;
            for (id, item) in sessions {
                if id == selector {
                    found = Some((id, item));
                    break;
                }
                if id.starts_with(&selector) || names.get(&id) == Some(&selector) {
                    if found.is_some() {
                        return Err(DispatchError::InvalidCoordinationInput {
                            field: "ambiguous session",
                        });
                    }
                    found = Some((id, item));
                }
            }
            let (id, item) = found.ok_or(DispatchError::InvalidCoordinationInput {
                field: "session not found",
            })?;
            let event = dispatch.get_event(item.event_id())?.ok_or({
                DispatchError::InvalidCoordinationInput {
                    field: "session input missing",
                }
            })?;
            Ok((id, item, event))
        })?;
        let (revision, skills, diagnostics) = backend.fetch_revision(
            item.project_revision()
                .ok_or_else(|| session_error("session revision missing"))?,
            true,
        )?;
        let agent = revision
            .agent(item.target_agent())
            .cloned()
            .ok_or_else(|| session_error("session agent missing"))?;
        let workspace = revision.project_root().to_owned();
        let invocation = InvocationContext::from_value(event.payload.get("context"))
            .map_err(session_error)?
            .unwrap_or_else(|| InvocationContext::Standalone {
                cwd: super::runtime::agent_base_directory(&agent, &workspace),
            });
        let mut host = Self {
            backend,
            frontend: format!("frontend-{}", Uuid::new_v4()),
            revision,
            socket: socket.to_path_buf(),
            local_server: None,
            skills: SkillCatalog {
                skills,
                diagnostics,
            },
            workspace,
            agent,
            session,
            invocation,
            name: None,
            pending_name: None,
            cancellation: Arc::default(),
            disconnected: Arc::default(),
            pending_notices: Vec::new(),
            guard: None,
            input_evidence: None,
            question_poll: None,
        };
        host.name = host.current_name()?;
        Ok(host)
    }

    pub(crate) fn frontend_id(&self) -> &str {
        &self.frontend
    }

    /// Opens an independent journal reader for a background observer: a
    /// second connection to the same server, so the observer reads nothing
    /// from disk either.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the server refuses the connection.
    pub fn observer_journal(&self) -> Result<Box<dyn JournalRead + Send>, InterpreterError> {
        let client = super::remote::IpcClient::connect(&self.socket)?;
        Ok(Box::new(super::journal_read::JournalClient::new(client)))
    }

    fn start(
        config: InteractiveConfig,
        attach_to: Option<PathBuf>,
    ) -> Result<Self, InterpreterError> {
        let InteractiveConfig {
            workspace,
            database,
            agent,
            model,
            session,
            name,
            step_budget,
        } = config;
        let workspace = fs::canonicalize(&workspace).map_err(|error| {
            session_error(format!(
                "cannot resolve workspace {}: {error}",
                workspace.display()
            ))
        })?;
        let compile = |workspace: &Path| -> Result<(ProjectRevision, AgentSpec), InterpreterError> {
            match agent {
                InteractiveAgent::BuiltIn { instructions } => {
                    let spec = built_in_agent(instructions.as_deref(), step_budget)?;
                    let spec = agent_with_model(spec, model.as_ref())?;
                    let mut agents = BTreeMap::new();
                    agents.insert(spec.slug.clone(), spec.clone());
                    let revision = ProjectRevision::from_agents(workspace, agents)?;
                    Ok((revision, spec))
                }
                InteractiveAgent::Declared(slug) => {
                    let mut agents = ProjectRevision::load_agents(workspace)?;
                    let Some(spec) = agents.remove(&slug) else {
                        return Err(SessionError::not_found(format!(
                            "agent {slug} is not declared in {}",
                            workspace.join("agents").display()
                        ))
                        .into());
                    };
                    let spec = agent_with_model(spec, model.as_ref())?;
                    agents.insert(slug, spec.clone());
                    let revision = ProjectRevision::from_agents(workspace, agents)?;
                    Ok((revision, spec))
                }
            }
        };
        let mut compile = Some(compile);
        let mut compile_once = |workspace: &Path| {
            compile
                .take()
                .expect("the revision is compiled at most once")(workspace)
        };
        let (backend, socket, local_server, compiled) = match attach_to {
            Some(socket) => {
                let backend = Backend::attach(&socket)?;
                (backend, socket, None, None)
            }
            None => {
                let (revision, agent) = compile_once(&workspace)?;
                let server = LocalServer::start(&workspace, &database, revision.clone())?;
                let mut backend = Backend::attach(server.socket())?;
                backend.mark_local();
                let socket = server.socket().to_path_buf();
                (backend, socket, Some(server), Some((revision, agent)))
            }
        };
        let retained_child = match session.as_deref() {
            Some(id) => {
                let id = id.to_owned();
                backend
                    .query(|journal| super::runtime_services::delegations(journal))?
                    .into_iter()
                    .find(|child| child.session_id == id)
            }
            None => None,
        };
        let workspace = match &retained_child {
            Some(child) => fs::canonicalize(&child.workspace.directory).map_err(|error| {
                session_error(format!(
                    "cannot resolve workspace {}: {error}",
                    child.workspace.directory.display()
                ))
            })?,
            None => workspace,
        };
        let pending_name = match name {
            Some(name) => Some(validate_session_name(&name)?),
            None => None,
        };
        if retained_child.is_some() && model.is_some() {
            return Err(session_error(
                "cannot override a retained job's pinned model",
            ));
        }
        let (revision, agent, skills) = if let Some(child) = &retained_child {
            let (revision, skills, diagnostics) = backend
                .fetch_revision(&child.revision_id, true)
                .map_err(|error| {
                    session_error(format!("the job's pinned revision is unavailable: {error}"))
                })?;
            let agent = revision
                .agent(&child.agent)
                .cloned()
                .ok_or_else(|| session_error("the job's agent is absent"))?;
            (
                revision,
                agent,
                SkillCatalog {
                    skills,
                    diagnostics,
                },
            )
        } else {
            let skills = discover_skills(&workspace);
            let (revision, agent) = match compiled {
                Some(compiled) => compiled,
                None => compile_once(&workspace)?,
            };
            backend.record_revision(&revision)?;
            (revision, agent, skills)
        };
        let mut host = Self {
            invocation: match retained_child {
                Some(child) => InvocationContext::Delegated {
                    cwd: child.workspace.cwd.clone(),
                    child: Box::new(child),
                },
                None => InvocationContext::Standalone {
                    cwd: super::runtime::agent_base_directory(&agent, &workspace),
                },
            },
            backend,
            frontend: format!("frontend-{}", Uuid::new_v4()),
            revision,
            socket,
            local_server,
            workspace,
            agent,
            session: String::new(),
            name: None,
            pending_name,
            cancellation: Arc::new(AtomicBool::new(false)),
            disconnected: Arc::default(),
            skills,
            pending_notices: Vec::new(),
            guard: None,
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
        Ok(host)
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
            | InvocationContext::Delegated { cwd: directory, .. } => *directory = cwd,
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
        self.backend.shutdown()?;
        if let Some(server) = self.local_server {
            server.shutdown()?;
        }
        Ok(())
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
        let submitted = self.backend.submit_turn(
            &text,
            &self.agent,
            &self.session,
            self.revision.revision_id(),
            &self.invocation,
            &self.frontend,
        )?;
        self.follow_submitted(submitted, source, turn, started, &mut || Ok(()), emit)
    }

    /// Submits a background turn and persists its requested session name.
    pub(crate) fn submit_text(
        &mut self,
        text: String,
    ) -> Result<super::SubmittedTurn, InterpreterError> {
        let text = self.shell_prompt(text)?;
        self.cancellation.store(false, Ordering::SeqCst);
        let submitted = self.backend.submit_turn(
            &text,
            &self.agent,
            &self.session,
            self.revision.revision_id(),
            &self.invocation,
            &self.frontend,
        )?;
        if let Some(name) = self.pending_name.take() {
            self.rename(Some(&name))?;
        }
        Ok(submitted)
    }

    pub(crate) fn follow_turn(
        &mut self,
        child: &FollowedTurn,
        poll: &mut dyn FnMut() -> Result<(), InterpreterError>,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        self.backend.subscribe(&self.session)?;
        let submitted = super::SubmittedTurn {
            queue_item_id: child.queue_item_id.parse::<QueueItemId>()?,
            run_id: child.run_id.clone(),
        };
        let turn = self.next_turn().saturating_sub(1).max(1);
        emit(InterpreterEvent::TurnStarted {
            turn,
            input: child.objective.clone(),
        });
        self.follow_submitted(
            submitted,
            super::backend::ProgressSource::replay(),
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
        let mut subagents = if shell {
            None
        } else {
            Some(self.backend.query(|journal| {
                super::subagents::Subagents::new(journal, &self.session, &submitted)
            })?)
        };
        let mut subagent_counts = crate::interpreter::SubagentActivity::default();
        let mut subagent_refresh = Instant::now();
        activity.start(ActivityKind::Thinking { attempt: 1 }, emit);
        let attempt = loop {
            if self.disconnected.load(Ordering::SeqCst) {
                return Ok(InterpreterOutcome::Continue);
            }
            poll()?;
            if subagent_refresh.elapsed() >= std::time::Duration::from_secs(1) {
                if let Some(subagents) = &mut subagents {
                    let counts = self.backend.query(|journal| subagents.read(journal))?;
                    if counts != subagent_counts {
                        emit(InterpreterEvent::Subagents(counts));
                        subagent_counts = counts;
                    }
                }
                subagent_refresh = Instant::now();
            }
            if let Some(poll) = &mut self.question_poll {
                poll(&self.session)?;
            }
            if self.cancellation.load(Ordering::SeqCst) && !cancel_requested {
                cancel_requested = true;
                self.backend.cancel_turn(&submitted, &self.session)?;
            }
            // The phase is re-reported before anything can end it, so a phase
            // that lasted a second is shown to have, whenever it ended.
            activity.tick(emit);
            // Once the journal says the turn is over, the follower is drained
            // to the end of what the turn reported before the loop leaves.
            let finished = self.finished_turn(&queue_item_id)?;
            let progress = if finished.is_some() {
                self.backend.settle(&mut source, &submitted)
            } else {
                self.backend.poll_progress(&mut source, &submitted)
            };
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
                    TurnProgress::Message(text) => {
                        streamed = true;
                        activity.finish(emit);
                        emit_shell_progress(
                            InterpreterEvent::AssistantText(text),
                            shell,
                            &mut pending_text,
                            emit,
                        );
                    }
                    TurnProgress::AttemptStarted { attempt } => {
                        if let Some(subagents) = &mut subagents {
                            self.backend
                                .query(|journal| subagents.refresh_runs(journal, &queue_item_id))?;
                        }
                        activity.attempt_started(attempt, emit);
                    }
                    TurnProgress::Failed(reason) => {
                        emit_shell_progress(
                            InterpreterEvent::Error(reason),
                            shell,
                            &mut pending_text,
                            emit,
                        );
                    }
                }
            }
            if reported {
                continue;
            }
            if let Some(attempt) = finished {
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
        let terminal = self.backend.query(move |dispatch| {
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
        })?;
        if !terminal {
            return Ok(None);
        }
        let queue_item_id = queue_item_id.clone();
        let attempts = self.backend.query(|dispatch| dispatch.list_attempts())?;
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
                let value = serde_json::to_value(&record)?;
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
        message.push_str(&serde_json::to_string(&observations)?);
        message.push_str(&format!(",\"observations_omitted\":{omitted}"));
        message.push_str(",\"stdin\":");
        let input = input.map(|content| json!({"source": "stdin", "content": content}));
        message.push_str(&serde_json::to_string(&input)?);
        message.push_str(",\"instruction\":");
        message.push_str(&serde_json::to_string(&instruction)?);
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
            .backend
            .fetch_revision(revision_id, false)
            .ok()
            .map(|(revision, _skills, _diagnostics)| revision);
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
            .query(move |dispatch| Ok(dispatch.session_status(&session).ok()))?;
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
            InterpreterRequest::Command(InterpreterCommand::Fork(number)) => {
                self.fork(number, emit)
            }
            InterpreterRequest::Command(InterpreterCommand::Skills) => {
                let inspection = SkillInspection {
                    available: self.skills.skills.clone(),
                    diagnostics: self.skills.diagnostics.clone(),
                };
                self.emit_inspection(InterpreterInspection::Skills(Box::new(inspection)), emit)?;
                Ok(InterpreterOutcome::Continue)
            }
        }
    }

    fn cancel(&mut self) {
        self.cancellation.store(true, Ordering::SeqCst);
    }

    fn disconnection_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.disconnected)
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

fn agent_with_model(
    agent: AgentSpec,
    model: Option<&ansi_manifest::ModelSpec>,
) -> Result<AgentSpec, InterpreterError> {
    let Some(model) = model else {
        return Ok(agent);
    };
    let mut lines = agent.source.split_inclusive('\n');
    let _delimiter = lines.next();
    let mut metadata = String::new();
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        metadata.push_str(line);
    }
    let mut metadata: yaml_serde::Mapping = yaml_serde::from_str(&metadata)
        .map_err(|error| session_error(format!("cannot read agent metadata: {error}")))?;
    metadata.insert(
        yaml_serde::Value::String("model".to_owned()),
        yaml_serde::Value::String(model.profile().to_owned()),
    );
    let metadata = yaml_serde::to_string(&metadata)
        .map_err(|error| session_error(format!("cannot write agent metadata: {error}")))?;
    let source = format!("---\n{metadata}---\n{}", agent.instructions);
    parse_agent(&agent.slug, source.as_bytes())
        .map_err(|error| session_error(format!("cannot override the agent model: {error}")))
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
    let duration = SystemTime::now().duration_since(UNIX_EPOCH)?;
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

/// Lets `?` carry a host failure into the frontend as a session error.
macro_rules! session_error_from {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for InterpreterError {
            fn from(error: $error) -> Self {
                session_error(error.to_string())
            }
        }
    )*};
}

session_error_from!(
    ansi_dispatch::RuntimeIdParseError,
    super::BackendError,
    super::ProjectError,
    super::RemoteError,
    super::RuntimeError,
    serde_json::Error,
    std::time::SystemTimeError,
);
