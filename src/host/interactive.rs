//! Connects interactive session clients to local or detached runtimes.
//!
//! The interpreter uses the same session operations for submission, inspection,
//! interruption, and observation in either mode. Local execution can deliver live
//! model deltas; remote execution follows retained journal events. Frontend
//! disconnection is independent of turn cancellation and runtime lifetime.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ansi_agent::Observation;
use ansi_dispatch::{
    Attempt, AttemptStatus, Dispatch, DispatchError, QueueItem, QueueItemId, QueueItemStatus,
};
use ansi_journal::{AppendOutcome, DraftEvent, Event};
use ansi_manifest::{AgentSpec, parse_agent, parse_skill};
use ansi_substrate::{Domain, Object, derive};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::host::backend::{Backend, TurnProgress};
use crate::host::projection::{MODEL_CALL_EVENT, Projection, tool_finished, tool_started};
use crate::host::timeline::{self, NAME_EVENT};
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
    ShellCommandRecord, append_session_event, session_name_event, shell_binding_event,
    shell_command_event, validate_session_name,
};
mod invocation;
pub use invocation::{ExternalExecution, InvocationContext};
mod sessions;
mod skills;
mod turn;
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
pub struct FollowedTurn {
    /// The child's queue item, the turn being followed.
    pub queue_item_id: String,
    /// The run executing that turn.
    pub run_id: String,
    /// The objective shown as the turn's input.
    pub objective: String,
}

/// Runs interactive sessions on the runtime without a server.
pub struct InteractiveHost {
    backend: Backend,
    frontend: String,
    revision: ProjectRevision,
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
    guard: Option<tempfile::TempDir>,
    invocation: InvocationContext,
    input_evidence: Option<String>,
    question_poll: Option<QuestionPoll>,
}

/// Answers questions a followed turn asks, given the session id.
pub type QuestionPoll = Box<dyn FnMut(&str) -> Result<(), InterpreterError>>;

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
            guard: None,
            input_evidence: None,
            question_poll: None,
        };
        host.name = host.current_name()?;
        Ok(host)
    }

    /// Returns the id this frontend presents to the runtime.
    #[must_use]
    pub fn frontend_id(&self) -> &str {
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
        Ok(self.backend.observer_journal()?)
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
        let (backend, local_server, compiled) = match attach_to {
            Some(socket) => (Backend::attach(&socket)?, None, None),
            None => {
                let (revision, agent) = compile_once(&workspace)?;
                let server = LocalServer::start(&workspace, &database, revision.clone())?;
                let backend = Backend::attach(server.socket())?;
                (backend, Some(server), Some((revision, agent)))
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
            local_server,
            workspace,
            agent,
            session: String::new(),
            name: None,
            pending_name,
            cancellation: Arc::new(AtomicBool::new(false)),
            disconnected: Arc::default(),
            skills,
            guard: None,
            input_evidence: None,
            question_poll: None,
        };
        match session {
            Some(selector) => {
                let session = host.resolve_session(&selector)?;
                host.session = session;
                host.name = host.current_name()?;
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

    /// Returns the project revision the session's turns are pinned to.
    #[must_use]
    pub fn revision_id(&self) -> &str {
        self.revision.revision_id()
    }

    /// Installs the callback that answers questions while a turn is followed.
    pub fn set_question_poll(&mut self, poll: QuestionPoll) {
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

    /// Describes the backend for the prompt header: `local` when this
    /// process started the server, else the server it attached to.
    #[must_use]
    pub fn backend_description(&self) -> String {
        if self.local_server.is_some() {
            "local".to_owned()
        } else {
            format!("attached to {}", self.backend.instance_id())
        }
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
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the runtime refuses the turn.
    pub fn submit_text(&mut self, text: String) -> Result<super::SubmittedTurn, InterpreterError> {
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

    /// Follows a child's turn to its outcome, emitting its progress.
    ///
    /// # Errors
    ///
    /// Returns [`InterpreterError`] when the turn cannot be followed.
    pub fn follow_turn(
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
}

impl SessionHost for InteractiveHost {
    fn submit(
        &mut self,
        request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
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

pub(crate) fn fresh_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let nonce = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let identity = format!("{nanos}:{}:{nonce}", std::process::id());
    let address = derive(Domain::SessionName, identity.as_bytes()).to_hex();
    format!("session-{}", &address[..16])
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
    super::RuntimeError,
    serde_json::Error,
    std::time::SystemTimeError,
);
