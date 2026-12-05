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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ansi_agent::Observation;
use ansi_dispatch::{
    Attempt, AttemptStatus, DispatchError, QueueItem, QueueItemId, QueueItemStatus,
};
use ansi_journal::Event;
use ansi_manifest::{AgentSpec, parse_agent};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::backend::{Backend, TurnProgress};
use crate::projection::{MODEL_CALL_EVENT, Projection, tool_finished, tool_started};
use crate::timeline;
use crate::{JournalRead, ProjectRevision, model};
use ansi_interpreter::SessionError;
use ansi_interpreter::{
    ActivityKind, InterpreterActivity, InterpreterCommand, InterpreterError, InterpreterEvent,
    InterpreterInspection, InterpreterOutcome, InterpreterRequest, InterpreterSessionSummary,
    SessionHost, SkillInspection, StepBudget, TurnOutcome,
};

mod activity;
mod commands;
use crate::builtin_agent::built_in_agent;
use crate::session_facts::*;
use activity::*;
pub use ansi_session::invocation::{ExternalExecution, InvocationContext};
mod sessions;
mod subagents;
mod turn;
use crate::skills::{SkillCatalog, discover_skills_with_private_roots};
#[cfg(test)]
mod tests;

const PROGRESS_POLL: Duration = Duration::from_millis(50);
const SHELL_OBSERVATION_LIMIT: usize = 32_768;

/// Selects which agent an interactive session runs as.
#[derive(Clone, Debug)]
pub enum InteractiveAgent {
    /// The default agent (`~/.ansi/agents/default` when present and no
    /// instructions override is given, otherwise the built-in interactive agent).
    BuiltIn {
        /// Replaces the default instructions when set.
        instructions: Option<String>,
    },
    /// Always runs the pure built-in interactive agent, bypassing any
    /// `~/.ansi/agents/default`.
    Raw {
        /// Replaces the default instructions when set.
        instructions: Option<String>,
    },
    /// An agent declared in the workspace's `agents` directory or `~/.ansi/agents`.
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

/// Owns a local runtime for the lifetime of an interactive client.
pub trait LocalRuntime: Sized {
    /// Starts a session-only runtime for a compiled revision.
    fn start(workspace: &Path, database: &Path, revision: ProjectRevision) -> Result<Self, String>;
    /// Returns the public namespace socket.
    fn socket(&self) -> &Path;
    /// Stops the owned runtime and waits for cleanup.
    fn shutdown(self) -> Result<(), String>;
}

/// Provides private guest bindings only to in-process embedders.
pub trait EmbeddedRuntime: LocalRuntime {
    /// Binds the embedded guest to its session actor.
    fn private_namespace_binding(&self, session: &str) -> std::io::Result<(PathBuf, String)>;
}

/// Drives an interactive session through the runtime namespace.
pub struct InteractiveHost<S: LocalRuntime> {
    backend: Backend,
    frontend: String,
    revision: ProjectRevision,
    /// The server this process started for a local or ephemeral run.
    local_server: Option<S>,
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
}

impl<S: LocalRuntime> InteractiveHost<S> {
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
        let entries = backend.session_index()?;
        let session = match crate::select_session(
            entries
                .iter()
                .filter(|entry| entry.turns > 0)
                .map(|entry| (entry.id.as_str(), entry.name.as_deref())),
            selector,
        ) {
            crate::Selection::Unique(id) => id,
            crate::Selection::Ambiguous => {
                return Err(session_error(format!(
                    "ambiguous session {selector:?}; use a longer prefix"
                )));
            }
            crate::Selection::None => {
                return Err(session_error(format!("session not found: {selector:?}")));
            }
        };
        let session_for_query = session.clone();
        let (item, event) = backend.query(move |dispatch| {
            let item = dispatch
                .session_queue_items(&session_for_query)?
                .into_iter()
                .next()
                .ok_or(DispatchError::InvalidCoordinationInput {
                    field: "session not found",
                })?;
            let event = dispatch.get_event(item.event_id())?.ok_or({
                DispatchError::InvalidCoordinationInput {
                    field: "session input missing",
                }
            })?;
            Ok((item, event))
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
                cwd: crate::agent_base_directory(&agent, &workspace),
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
        };
        host.name = host.current_name()?;
        Ok(host)
    }

    /// Returns the id this frontend presents to the runtime.
    #[must_use]
    pub fn frontend_id(&self) -> &str {
        &self.frontend
    }

    /// Returns the private guest 9P socket and actor binding for the current
    /// session when this host owns a local runtime.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the session's actor cannot be bound.
    pub fn private_namespace_binding(&self) -> std::io::Result<Option<(PathBuf, String)>>
    where
        S: EmbeddedRuntime,
    {
        self.local_server
            .as_ref()
            .map(|server| server.private_namespace_binding(&self.session))
            .transpose()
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
                InteractiveAgent::Raw { instructions } => {
                    let spec = built_in_agent(instructions.as_deref(), step_budget)?;
                    let spec = agent_with_model(spec, model.as_ref())?;
                    let mut agents = BTreeMap::new();
                    agents.insert(spec.slug.clone(), spec.clone());
                    let revision = ProjectRevision::from_agents(workspace, agents)?;
                    Ok((revision, spec))
                }
                InteractiveAgent::BuiltIn { instructions } => {
                    let (spec, assets) = if instructions.is_none()
                        && let Some(default_agent) = ProjectRevision::load_default_global_agent()?
                    {
                        let spec = agent_with_step_budget(default_agent.spec, step_budget)?;
                        (spec, default_agent.assets)
                    } else {
                        (
                            built_in_agent(instructions.as_deref(), step_budget)?,
                            Default::default(),
                        )
                    };
                    let spec = agent_with_model(spec, model.as_ref())?;
                    let mut agents = BTreeMap::new();
                    agents.insert(spec.slug.clone(), spec.clone());
                    let mut agent_assets = BTreeMap::new();
                    if !assets.is_empty() {
                        agent_assets.insert(spec.slug.clone(), assets);
                    }
                    let revision =
                        ProjectRevision::from_agents_with_assets(workspace, agents, agent_assets)?;
                    Ok((revision, spec))
                }
                InteractiveAgent::Declared(slug) => {
                    let Some(loaded) = ProjectRevision::load_agents_for_slug(workspace, &slug)?
                    else {
                        return Err(SessionError::not_found(format!(
                            "agent {slug} is not declared in {}",
                            workspace.join("agents").display()
                        ))
                        .into());
                    };
                    let mut agents = loaded.agents;
                    let spec = agent_with_model(loaded.selected, model.as_ref())?;
                    agents.insert(slug, spec.clone());
                    let revision =
                        ProjectRevision::from_agents_with_assets(workspace, agents, loaded.assets)?;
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
                let server =
                    S::start(&workspace, &database, revision.clone()).map_err(session_error)?;
                let backend = Backend::attach(server.socket())?;
                (backend, Some(server), Some((revision, agent)))
            }
        };
        let retained_child = match session.as_deref() {
            Some(id) => {
                let id = id.to_owned();
                backend
                    .query(|journal| crate::runtime_services::delegations(journal))?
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
            let (revision, agent) = match compiled {
                Some(compiled) => compiled,
                None => compile_once(&workspace)?,
            };
            let private_roots = revision
                .agent_assets(&agent.slug)
                .map(|assets| assets.skill_roots.as_slice())
                .unwrap_or(&[]);
            let skills = discover_skills_with_private_roots(&workspace, private_roots);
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
                    cwd: crate::agent_base_directory(&agent, &workspace),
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

    /// Returns the name of the model the session's agent resolves to, when
    /// a profile is configured.
    #[must_use]
    pub fn model_name(&self) -> Option<String> {
        model::selection(self.agent.model.as_ref(), &self.workspace)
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
            server.shutdown().map_err(session_error)?;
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
    pub fn submit_text(&mut self, text: String) -> Result<crate::SubmittedTurn, InterpreterError> {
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

    /// Returns the runtime 9P socket path this host is connected to.
    pub fn socket(&self) -> &Path {
        self.backend.socket()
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
        let submitted = crate::SubmittedTurn {
            queue_item_id: child
                .queue_item_id
                .parse::<QueueItemId>()
                .map_err(|error| session_error(error.to_string()))?,
            run_id: child.run_id.clone(),
        };
        let turn = self.next_turn().saturating_sub(1).max(1);
        emit(InterpreterEvent::TurnStarted {
            turn,
            input: child.objective.clone(),
        });
        self.follow_submitted(
            submitted,
            crate::backend::ProgressSource::replay(),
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

impl<S: LocalRuntime> SessionHost for InteractiveHost<S> {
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
            InterpreterRequest::Command(InterpreterCommand::Model(profile)) => {
                self.handle_model(profile, emit)
            }
            InterpreterRequest::Command(InterpreterCommand::Diff) => self.handle_diff(emit),
            InterpreterRequest::Command(InterpreterCommand::Compact(focus)) => {
                self.handle_compact(focus, emit)
            }
            InterpreterRequest::Command(InterpreterCommand::Cost) => self.handle_cost(emit),
            InterpreterRequest::Command(InterpreterCommand::Show(target)) => {
                self.handle_show(target, emit)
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

fn agent_with_model(
    agent: AgentSpec,
    model: Option<&ansi_manifest::ModelSpec>,
) -> Result<AgentSpec, InterpreterError> {
    let Some(profile) = model.and_then(ansi_manifest::ModelSpec::profile) else {
        return Ok(agent);
    };
    let mut metadata = frontmatter_mapping(&agent.source)?;
    let model_key = yaml_serde::Value::String("model".to_owned());
    match metadata.get_mut(&model_key) {
        Some(yaml_serde::Value::Mapping(mapping)) => {
            mapping.insert(
                yaml_serde::Value::String("profile".to_owned()),
                yaml_serde::Value::String(profile.to_owned()),
            );
        }
        _ => {
            metadata.insert(model_key, yaml_serde::Value::String(profile.to_owned()));
        }
    }
    rebuild_agent_with_frontmatter(&agent, &metadata, "cannot override the agent model")
}

fn agent_with_step_budget(
    agent: AgentSpec,
    step_budget: StepBudget,
) -> Result<AgentSpec, InterpreterError> {
    let StepBudget::Limited(limit) = step_budget else {
        return Ok(agent);
    };
    let mut metadata = frontmatter_mapping(&agent.source)?;
    let limits_key = yaml_serde::Value::String("limits".to_owned());
    if let Some(yaml_serde::Value::Mapping(limits)) = metadata.get_mut(&limits_key) {
        limits.remove(yaml_serde::Value::String("steps".to_owned()));
    }
    metadata.insert(
        yaml_serde::Value::String("max_model_calls".to_owned()),
        yaml_serde::Value::Number(yaml_serde::Number::from(limit.get())),
    );
    rebuild_agent_with_frontmatter(&agent, &metadata, "cannot apply step budget")
}

fn frontmatter_mapping(source: &str) -> Result<yaml_serde::Mapping, InterpreterError> {
    let mut lines = source.split_inclusive('\n');
    let _delimiter = lines.next();
    let mut metadata = String::new();
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        metadata.push_str(line);
    }
    let parsed: yaml_serde::Value = yaml_serde::from_str(&metadata)
        .map_err(|error| session_error(format!("cannot read agent metadata: {error}")))?;
    match parsed {
        yaml_serde::Value::Null => Ok(yaml_serde::Mapping::new()),
        yaml_serde::Value::Mapping(mapping) => Ok(mapping),
        _ => Err(session_error("agent frontmatter must be a mapping")),
    }
}

fn rebuild_agent_with_frontmatter(
    agent: &AgentSpec,
    metadata: &yaml_serde::Mapping,
    context: &str,
) -> Result<AgentSpec, InterpreterError> {
    let metadata = yaml_serde::to_string(metadata)
        .map_err(|error| session_error(format!("cannot write agent metadata: {error}")))?;
    let source = format!("---\n{metadata}---\n{}", agent.instructions);
    parse_agent(&agent.slug, source.as_bytes())
        .map_err(|error| session_error(format!("{context}: {error}")))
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

session_error_from!(crate::BackendError,);
