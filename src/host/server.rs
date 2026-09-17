//! Serves the runtime to ipc-v0 clients over the application socket.
//!
//! A server owns the runtime actor for one state directory and answers the
//! runtime's client methods: the agent list, a project reload, ingress,
//! status, and the session methods a REPL attaches through. Every committed
//! journal event is pushed to connected clients as an `event` notification,
//! which is how an attached REPL follows a turn without polling the socket.
//!
//! Requests that only read the journal are answered by a pool of read-only
//! connections rather than the actor, so a frontend's read completes while
//! the actor is busy committing or refreshing work.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ansi_dispatch::{
    CancellationIdentities, RunId, RuntimeEventIdentity, SessionId, SessionMessageIdentities,
    SessionMessageRequest,
};
use ansi_ipc::{
    ErrorObject, INVALID_PARAMS, METHOD_NOT_FOUND, Request, Retryability, SERVER_ERROR,
};
use ansi_journal::{DraftEvent, EventFilter};
use serde_json::{Map, Value, json};

use crate::host::interactive::{INTERACTIVE_AGENT, built_in_agent};
use crate::host::journal_read::JournalReaders;
use crate::host::runtime_services::RuntimePaths;
use crate::host::{
    LocalSocketConfig, LocalSocketError, LocalSocketServer, NotificationHandle, ProjectRevision,
    Runtime, RuntimeError,
};
use crate::interpreter::StepBudget;

const NOTIFY_POLL: Duration = Duration::from_millis(50);
/// Read-only connections answering journal reads beside the actor.
const READER_CONNECTIONS: usize = 4;

/// The runtime actor plus everything the application socket answers with.
pub struct ApplicationState {
    database: PathBuf,
    workspace: PathBuf,
    active_project: PathBuf,
    revision: Mutex<ProjectRevision>,
    revisions: super::ProjectRevisionStore,
    runtime: Runtime,
    readers: JournalReaders,
}

impl ApplicationState {
    /// Builds the workspace's revision, with the built-in interactive agent
    /// added so attached REPLs have an agent to run as, and starts the runtime.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the workspace has no loadable agents or
    /// the runtime cannot start.
    pub fn start(workspace: &Path, paths: &RuntimePaths) -> Result<Self, RuntimeError> {
        Self::start_with_runtime(workspace, paths, |database, revision| {
            Runtime::start(database, revision)
        })
    }

    /// Hosts explicit session work without activating unrelated schedules.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the workspace or runtime cannot be opened.
    pub(crate) fn start_sessions(
        workspace: &Path,
        paths: &RuntimePaths,
    ) -> Result<Self, RuntimeError> {
        Self::start_with_runtime(workspace, paths, |database, revision| {
            Runtime::start_interactive(database, revision)
        })
    }

    /// Hosts explicit session work for a revision the client already
    /// compiled, as a local or ephemeral run does inside its own process.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the runtime cannot be opened.
    pub fn start_sessions_for(
        workspace: &Path,
        paths: &RuntimePaths,
        revision: ProjectRevision,
    ) -> Result<Self, RuntimeError> {
        Self::start_with_revision(workspace, paths, revision, |database, revision| {
            Runtime::start_interactive(database, revision)
        })
    }

    fn start_with_runtime(
        workspace: &Path,
        paths: &RuntimePaths,
        start: fn(&Path, ProjectRevision) -> Result<Runtime, RuntimeError>,
    ) -> Result<Self, RuntimeError> {
        let workspace = std::fs::canonicalize(workspace)
            .map_err(|error| RuntimeError::new(format!("cannot resolve workspace: {error}")))?;
        let revision = served_revision(&workspace)?;
        Self::start_with_revision(&workspace, paths, revision, start)
    }

    fn start_with_revision(
        workspace: &Path,
        paths: &RuntimePaths,
        revision: ProjectRevision,
        start: fn(&Path, ProjectRevision) -> Result<Runtime, RuntimeError>,
    ) -> Result<Self, RuntimeError> {
        let workspace = std::fs::canonicalize(workspace)
            .map_err(|error| RuntimeError::new(format!("cannot resolve workspace: {error}")))?;
        revision.write(paths.active_project())?;
        let runtime = start(paths.dispatch(), revision.clone())?;
        let readers = JournalReaders::open(paths.dispatch(), READER_CONNECTIONS)?;
        Ok(Self {
            database: paths.dispatch().to_path_buf(),
            workspace,
            active_project: paths.active_project().to_path_buf(),
            revision: Mutex::new(revision),
            revisions: super::ProjectRevisionStore::new(
                paths
                    .dispatch()
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("revisions"),
            ),
            runtime,
            readers,
        })
    }

    /// Returns the runtime this state serves.
    #[must_use]
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Returns the served revision.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the revision lock is poisoned.
    pub fn revision(&self) -> Result<ProjectRevision, RuntimeError> {
        self.revision
            .lock()
            .map(|revision| revision.clone())
            .map_err(|_poisoned| RuntimeError::new("the active project state is unavailable"))
    }

    /// Stops the runtime actor.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the actor did not stop cleanly.
    pub fn shutdown(&self) -> Result<(), RuntimeError> {
        self.runtime.shutdown()
    }

    /// Answers one application-socket request.
    pub fn handle(&self, request: Request) -> Result<Value, ErrorObject> {
        match request.method.as_str() {
            "agents.list" => self.without_parameters(&request, Self::active_project),
            "project.reload" => self.without_parameters(&request, Self::reload),
            "ansi.runtime.serve" => self.without_parameters(&request, Self::serve_project),
            "ansi.sessions" => self
                .session_control(request.params)
                .map_err(|error| application_error("session_control_rejected", error)),
            "ansi.plugin.lease" => self.plugin_lease(request.params),
            "ansi.plugin.release" => self.plugin_release(request.params),
            "events.publish" => self.publish(request.params),
            "events.list" => self.list_events(request.params),
            "runtime.status" => self.runtime_status(),
            "session.start" => self.session_start(request.params),
            "session.send" => self.session_send(request.params),
            "session.status" => self.session_status(request.params),
            "session.list" => self.session_list(),
            "session.cancel" => self.session_cancel(request.params),
            "ansi.journal.read" => self.journal_read(request.params),
            "ansi.project.revision" => self.project_revision(request.params),
            "ansi.project.record" => self.project_record(request.params),
            _other => Err(ErrorObject::new(METHOD_NOT_FOUND, "Method not found", None)),
        }
    }

    fn without_parameters(
        &self,
        request: &Request,
        handler: fn(&Self) -> Result<Value, ErrorObject>,
    ) -> Result<Value, ErrorObject> {
        if !request.params.is_empty() {
            return Err(ErrorObject::protocol(
                INVALID_PARAMS,
                "unexpected_parameters",
                format!("method {:?} does not accept parameters", request.method),
            ));
        }
        handler(self)
    }

    /// One session-control request from a client: what `ansi sessions` and
    /// the session files send. Reads are answered from the reader pool with
    /// the actor's published executor view; writes go to the actor.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the request is refused or fails.
    pub(crate) fn session_control(
        &self,
        params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        if params
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| action.starts_with('_'))
        {
            return Err(RuntimeError::new(
                "this operation belongs to the runtime executor",
            ));
        }
        if params.contains_key("origin") {
            return Err(RuntimeError::new(
                "the request origin is set by the runtime, not by clients",
            ));
        }
        if crate::host::runtime::session_read_action(&params) {
            let executors = self.runtime.executor_views();
            return self.readers.read(move |dispatch| {
                crate::host::runtime::answer_session_read(dispatch, &executors, params)
            })?;
        }
        self.runtime.session_control(params)
    }

    /// The runtime's identity and what it serves: the active project's
    /// status and the durable queue and timer state.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the runtime cannot report.
    pub(crate) fn status_document(&self) -> Result<Value, RuntimeError> {
        Ok(json!({
            "pid": std::process::id(),
            "project": self.revision()?.status(),
            "runtime": self.runtime.status()?,
        }))
    }

    /// Reloads the workspace's declared agents and serves them, as
    /// `ansi serve` beside a running runtime asks.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the workspace cannot be loaded.
    pub(crate) fn serve_workspace(&self) -> Result<Value, RuntimeError> {
        let project = self.reload_project()?;
        self.runtime.serve_project()?;
        Ok(project)
    }

    /// Reloads the workspace's declared agents for future ingress.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the workspace cannot be loaded.
    pub(crate) fn reload_project(&self) -> Result<Value, RuntimeError> {
        let replacement = served_revision(&self.workspace)?;
        let mut revision = self
            .revision
            .lock()
            .map_err(|_poisoned| RuntimeError::new("the active project state is unavailable"))?;
        replacement.write(&self.active_project)?;
        self.runtime.reload(replacement.clone())?;
        *revision = replacement;
        Ok(serde_json::to_value(revision.status())?)
    }

    /// Leases the plugin programs for a person's shell `pid` in `session`;
    /// the reply names the lease and the owner-only file holding its secret,
    /// including when no plugins are installed.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the plugin service is unavailable.
    pub(crate) fn lease_plugins(&self, session: &str, pid: u32) -> Result<Value, RuntimeError> {
        let plugins = self.runtime.plugins();
        let installed = plugins
            .installed()
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        let mut grants = std::collections::BTreeMap::new();
        for plugin in &installed {
            grants.insert(
                plugin.manifest.name.as_str().to_owned(),
                ansi_plugin::Grants::new([
                    ansi_plugin::Permission::Read,
                    ansi_plugin::Permission::Write,
                ]),
            );
        }
        let request = crate::host::plugins::LeaseRequest {
            session_id: session.to_owned(),
            tool_context: crate::host::services::Context::new(
                session.to_owned(),
                "human".into(),
                self.database.clone(),
            ),
            source: ansi_plugin::Source::Human,
            source_label: "user".to_owned(),
            grants,
            web_search: None,
            event_id: None,
            journal: self.runtime.fact_journal(),
        };
        let lease = plugins
            .service()
            .map_err(|error| RuntimeError::new(error.to_string()))?
            .lease_owned(request, pid)
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        Ok(json!({"lease_id": lease.id, "path": lease.path}))
    }

    /// Ends a person's lease by the id the lease reply named.
    pub(crate) fn release_plugins(&self, lease_id: &str) -> Value {
        if let Some(service) = self.runtime.plugins().started() {
            service.release_owned(lease_id);
        }
        json!({"released": true})
    }

    fn active_project(&self) -> Result<Value, ErrorObject> {
        let revision = self
            .revision()
            .map_err(|error| application_error("project_state_poisoned", error))?;
        serde_json::to_value(revision.status())
            .map_err(|error| application_error("project_status_encoding_failed", error))
    }

    fn reload(&self) -> Result<Value, ErrorObject> {
        let replacement = served_revision(&self.workspace)
            .map_err(|error| application_error("project_reload_rejected", error))?;
        let mut revision = self.revision.lock().map_err(|_poisoned| {
            application_error(
                "project_state_poisoned",
                "the active project state is unavailable",
            )
        })?;
        replacement
            .write(&self.active_project)
            .map_err(|error| application_error("project_activation_failed", error))?;
        self.runtime
            .reload(replacement.clone())
            .map_err(|error| application_error("project_runtime_reload_failed", error))?;
        *revision = replacement;
        serde_json::to_value(revision.status())
            .map_err(|error| application_error("project_status_encoding_failed", error))
    }

    fn serve_project(&self) -> Result<Value, ErrorObject> {
        self.serve_workspace()
            .map_err(|error| application_error("project_activation_failed", error))
    }

    /// Provides filesystem helpers to a person's shell in another process.
    ///
    /// The reply names the lease and the owner-only file holding its
    /// secret, including when no plugins are installed.
    fn plugin_lease(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let session = params
            .get("session")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_parameter("session"))?;
        let pid = params
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| invalid_parameter("pid"))?;
        self.lease_plugins(session, pid)
            .map_err(|error| application_error("plugins_unavailable", error))
    }

    /// Ends a person's lease by the id the lease reply named.
    fn plugin_release(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let lease_id = params
            .get("lease_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_parameter("lease_id"))?;
        Ok(self.release_plugins(lease_id))
    }

    fn publish(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        self.publish_fact(params)
            .map_err(|error| application_error("ingress_rejected", error))
    }

    /// Appends one fact a client states, `type` and `payload` with the
    /// optional `source`, `idempotency_key`, `caused_by`, `session_id`,
    /// `run_id`, and `turn_id`, as runtime ingress.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when a field is malformed or ingress refuses it.
    pub(crate) fn publish_fact(&self, params: Map<String, Value>) -> Result<Value, RuntimeError> {
        let _revision = self
            .revision
            .lock()
            .map_err(|_poisoned| RuntimeError::new("the active project revision is unavailable"))?;
        let event_type = params
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| RuntimeError::new("a fact needs a type"))?;
        let payload = params
            .get("payload")
            .and_then(Value::as_object)
            .ok_or_else(|| RuntimeError::new("a fact needs a payload object"))?
            .clone();
        let optional = |field: &str| -> Result<Option<String>, RuntimeError> {
            match params.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
                Some(_other) => Err(RuntimeError::new(format!(
                    "{field} must be a non-empty string"
                ))),
            }
        };
        let result = self.runtime.ingest(DraftEvent {
            event_type: event_type.to_owned(),
            source: optional("source")?.unwrap_or_else(|| "ansi:client".to_owned()),
            payload,
            idempotency_key: optional("idempotency_key")?,
            caused_by: optional("caused_by")?,
            session_id: optional("session_id")?,
            run_id: optional("run_id")?,
            turn_id: optional("turn_id")?,
        })?;
        Ok(serde_json::to_value(result)?)
    }

    /// Answers one named journal read from the reader pool.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the pool is gone or the read fails.
    pub(crate) fn answer_read(
        &self,
        read: &str,
        params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        let read = read.to_owned();
        Ok(self.readers.read(move |dispatch| {
            super::journal_read::answer_journal_read(dispatch, &read, &params)
        })??)
    }

    /// A retained revision by id: the active one, or one the store holds.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the store cannot be read.
    pub(crate) fn load_revision(
        &self,
        revision_id: &str,
    ) -> Result<Option<ProjectRevision>, RuntimeError> {
        let active = self.revision()?;
        if active.revision_id() == revision_id {
            return Ok(Some(active));
        }
        Ok(self.revisions.load(revision_id)?)
    }

    /// Retains a revision a frontend compiled, so its turns can pin it.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the store refuses it.
    pub(crate) fn record_revision(&self, revision: &ProjectRevision) -> Result<(), RuntimeError> {
        Ok(self.revisions.record(revision)?)
    }

    fn list_events(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let filter = EventFilter {
            event_type: optional_string(&params, "type")?,
            session_id: optional_string(&params, "session_id")?,
            run_id: optional_string(&params, "run_id")?,
            after_cursor: params.get("after_cursor").and_then(Value::as_u64),
            limit: params
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|limit| usize::try_from(limit).ok()),
            ..EventFilter::default()
        };
        let events = self
            .readers
            .read(move |dispatch| dispatch.list_events(&filter))
            .map_err(|error| application_error("dispatch_unavailable", error))?
            .map_err(|error| application_error("events_unavailable", error))?;
        let next_cursor = events.last().and_then(|event| event.cursor);
        Ok(json!({"events": events, "next_cursor": next_cursor}))
    }

    fn runtime_status(&self) -> Result<Value, ErrorObject> {
        let status = self
            .runtime
            .status()
            .map_err(|error| application_error("dispatch_status_unavailable", error))?;
        serde_json::to_value(status)
            .map_err(|error| application_error("dispatch_status_encoding_failed", error))
    }

    /// Answers one journal read for an attached frontend that never opens the store.
    fn journal_read(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let read = required_string(&params, "read")?;
        let arguments = params
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let result = self
            .answer_read(&read, arguments)
            .map_err(|error| application_error("journal_read_failed", error))?;
        Ok(json!({"result": result}))
    }

    /// Returns one retained revision with the skills its project root offers,
    /// so an attached frontend can load a session's pinned context without
    /// reading the archive or the workspace itself.
    fn project_revision(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let revision_id = required_string(&params, "revision_id")?;
        let revision = self
            .load_revision(&revision_id)
            .map_err(|error| application_error("revision_unavailable", error))?
            .ok_or_else(|| application_error("revision_unknown", &revision_id))?;
        let with_skills = params
            .get("skills")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let skills = if with_skills {
            super::interactive::discover_skills(revision.project_root())
        } else {
            super::interactive::SkillCatalog::default()
        };
        Ok(json!({
            "revision": revision,
            "skills": skills.skills,
            "diagnostics": skills.diagnostics,
        }))
    }

    /// Retains a revision an attached frontend compiled, so its turns can pin it.
    fn project_record(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let revision: ProjectRevision = params
            .get("revision")
            .cloned()
            .ok_or_else(|| invalid_parameter("revision"))
            .and_then(|value| {
                serde_json::from_value(value).map_err(|_error| invalid_parameter("revision"))
            })?;
        self.revisions
            .record(&revision)
            .map_err(|error| application_error("revision_rejected", error))?;
        Ok(json!({"revision_id": revision.revision_id()}))
    }

    fn session_start(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let message = required_string(&params, "message")?;
        let agent =
            optional_string(&params, "agent")?.unwrap_or_else(|| INTERACTIVE_AGENT.to_owned());
        let session = optional_string(&params, "session_id")?
            .unwrap_or_else(|| format!("session-{}", uuid::Uuid::new_v4()));
        let revision = self.request_revision(&params)?;
        if revision.agent(&agent).is_none() {
            return Err(application_error(
                "agent_unknown",
                format!("agent {agent:?} is not served by this runtime"),
            ));
        }
        self.submit(
            message,
            agent,
            session,
            revision.revision_id().to_owned(),
            optional_string(&params, "idempotency_key")?,
            params.get("context").cloned(),
        )
    }

    fn session_send(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let message = required_string(&params, "message")?;
        let session = required_string(&params, "session_id")?;
        let lookup = session.clone();
        let items = self
            .readers
            .read(move |dispatch| {
                super::journal_read::JournalRead::session_queue_items(dispatch, &lookup)
            })
            .map_err(|error| application_error("dispatch_unavailable", error))?
            .map_err(|error| application_error("queue_unavailable", error))?;
        let Some(first) = items.first() else {
            return Err(application_error(
                "session_unknown",
                format!("session {session:?} has no turns yet; use session.start"),
            ));
        };
        let agent = first.target_agent().to_owned();
        let revision = self.request_revision(&params)?;
        if revision.agent(&agent).is_none() {
            return Err(application_error(
                "agent_unknown",
                format!("agent {agent:?} is not in the requested revision"),
            ));
        }
        self.submit(
            message,
            agent,
            session,
            revision.revision_id().to_owned(),
            optional_string(&params, "idempotency_key")?,
            params.get("context").cloned(),
        )
    }

    fn request_revision(
        &self,
        params: &Map<String, Value>,
    ) -> Result<ProjectRevision, ErrorObject> {
        let Some(identity) = optional_string(params, "revision_id")? else {
            return self
                .revision()
                .map_err(|error| application_error("project_state_poisoned", error));
        };
        self.revisions
            .load(&identity)
            .map_err(|error| application_error("project_revision_unavailable", error))?
            .ok_or_else(|| {
                application_error(
                    "project_revision_unknown",
                    "the requested revision has not been retained",
                )
            })
    }

    fn submit(
        &self,
        message: String,
        agent: String,
        session: String,
        revision_id: String,
        idempotency_key: Option<String>,
        context: Option<Value>,
    ) -> Result<Value, ErrorObject> {
        let session_id =
            SessionId::from_str(&session).map_err(|_error| invalid_parameter("session_id"))?;
        let run_id = RunId::from_str(&format!("run-{}", uuid::Uuid::new_v4()))
            .map_err(|error| application_error("run_identity", error))?;
        let revision = self
            .revisions
            .load(&revision_id)
            .map_err(|error| application_error("project_revision_unavailable", error))?
            .ok_or_else(|| {
                application_error("project_revision_unknown", "the revision was not retained")
            })?;
        let locks = revision
            .agent(&agent)
            .map(|agent| agent.locks.clone())
            .unwrap_or_default();
        let mut request =
            SessionMessageRequest::new(message, agent, session_id, revision_id, run_id)
                .with_lock_keys(locks);
        let invocation = super::InvocationContext::from_value(context.as_ref())
            .map_err(|error| application_error("invalid_invocation_context", error))?;
        if let Some(super::InvocationContext::Delegated { .. }) = invocation {
            return Err(application_error(
                "invalid_invocation_context",
                "jobs require validated admission",
            ));
        }
        if let Some(Value::Object(context)) = context {
            request = request.with_context(context);
        }
        if let Some(key) = idempotency_key {
            request = request.with_idempotency_key(key);
        }
        let now = now_ms().map_err(|error| application_error("clock", error))?;
        let identities = SessionMessageIdentities::new(
            runtime_identity(now)?,
            runtime_identity(now)?,
            runtime_identity(now)?,
        );
        let submitted = self
            .runtime
            .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
            .map_err(|error| application_error("dispatch_unavailable", error))?
            .map_err(|error| application_error("session_message_rejected", error))?;
        Ok(json!({
            "event_id": submitted.event_id(),
            "queue_item_id": submitted.queue_item_id().as_str(),
            "agent_id": submitted.agent_id(),
            "session_id": submitted.session_id().as_str(),
            "run_id": submitted.run_id().as_str(),
            "status": "queued",
        }))
    }

    fn session_status(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let session = required_string(&params, "session_id")?;
        let session_id =
            SessionId::from_str(&session).map_err(|_error| invalid_parameter("session_id"))?;
        let status = self
            .readers
            .read(move |dispatch| dispatch.session_status(&session_id))
            .map_err(|error| application_error("dispatch_unavailable", error))?
            .map_err(|error| application_error("session_unknown", error))?;
        serde_json::to_value(status)
            .map_err(|error| application_error("session_encoding_failed", error))
    }

    fn session_list(&self) -> Result<Value, ErrorObject> {
        let sessions = self
            .readers
            .read(|dispatch| dispatch.list_sessions())
            .map_err(|error| application_error("dispatch_unavailable", error))?
            .map_err(|error| application_error("sessions_unavailable", error))?;
        Ok(json!({"sessions": sessions}))
    }

    fn session_cancel(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let run = required_string(&params, "run_id")?;
        let run_id = RunId::from_str(&run).map_err(|_error| invalid_parameter("run_id"))?;
        let session = optional_string(&params, "session_id")?;
        let reason = optional_string(&params, "reason")?;
        let now = now_ms().map_err(|error| application_error("clock", error))?;
        let identities =
            CancellationIdentities::new(runtime_identity(now)?, runtime_identity(now)?);
        let outcome = self
            .runtime
            .mutate(move |dispatch| {
                dispatch.cancel_run(&run_id, session.as_deref(), reason.as_deref(), identities)
            })
            .map_err(|error| application_error("dispatch_unavailable", error))?
            .map_err(|error| application_error("cancellation_rejected", error))?;
        if let Some(queue_item_id) = outcome.queue_item_id() {
            self.runtime
                .cancel_active_run(queue_item_id)
                .map_err(|error| application_error("dispatch_unavailable", error))?;
        }
        Ok(json!({
            "cancelled": outcome.changed(),
            "changed": outcome.changed(),
            "run_id": run,
            "queue_item_id": outcome.queue_item_id().map(|id| id.as_str()),
            "session_id": params.get("session_id").cloned().unwrap_or(Value::Null),
            "status": format!("{:?}", outcome.status()).to_lowercase(),
            "terminal_status": Value::Null,
        }))
    }
}

/// A running server: the state, its sockets, and the notifier that pushes
/// committed events to clients.
pub struct Server {
    state: Arc<ApplicationState>,
    application: LocalSocketServer,
    control: LocalSocketServer,
    notifier: tokio::task::JoinHandle<()>,
    progress_notifier: tokio::task::JoinHandle<()>,
    namespace: ansi_ninep::Listener,
    instance_id: String,
    socket_dir: PathBuf,
}

impl Server {
    /// Binds both sockets over an already started state.
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when a socket cannot be bound.
    pub async fn bind(
        state: Arc<ApplicationState>,
        paths: &RuntimePaths,
        instance_id: &str,
    ) -> Result<Self, LocalSocketError> {
        crate::host::runtime_services::prepare_socket_dir(paths).map_err(|error| {
            LocalSocketError::new("socket_directory", paths.socket_dir(), error.to_string())
        })?;
        let handler_state = Arc::clone(&state);
        let application = LocalSocketServer::bind(
            paths.socket(),
            LocalSocketConfig::application(instance_id),
            move |request| handler_state.handle(request),
        )
        .await?;
        let control = match LocalSocketServer::bind(
            paths.control_socket(),
            LocalSocketConfig::control(instance_id),
            |_request| {
                Err(ErrorObject::new(
                    METHOD_NOT_FOUND,
                    "the control socket answers only protocol methods",
                    None,
                ))
            },
        )
        .await
        {
            Ok(control) => control,
            Err(error) => {
                let _cleanup = application.shutdown().await;
                return Err(error);
            }
        };
        let namespace = match crate::host::environment::serve_namespace(
            paths.dispatch(),
            paths.namespace_socket(),
        ) {
            Ok(namespace) => namespace,
            Err(error) => {
                let _cleanup = control.shutdown().await;
                let _cleanup = application.shutdown().await;
                return Err(LocalSocketError::new(
                    "bind",
                    paths.namespace_socket(),
                    error.to_string(),
                ));
            }
        };
        let shutdown_requests = control.host_shutdown_sender();
        if let Err(error) = crate::host::environment::mount_root(
            paths.dispatch(),
            crate::host::root::entries(
                &state,
                instance_id,
                Arc::new(move || {
                    shutdown_requests.send_replace(true);
                }),
            ),
        ) {
            drop(namespace);
            let _cleanup = control.shutdown().await;
            let _cleanup = application.shutdown().await;
            return Err(LocalSocketError::new(
                "bind",
                paths.namespace_socket(),
                format!("cannot mount the namespace root: {error}"),
            ));
        }
        let notifier = tokio::spawn(notify_committed_events(
            Arc::clone(&state),
            application.notifications_handle(),
        ));
        let progress_notifier = tokio::spawn(notify_progress(
            Arc::clone(&state),
            application.notifications_handle(),
        ));
        Ok(Self {
            state,
            application,
            control,
            notifier,
            progress_notifier,
            namespace,
            instance_id: instance_id.to_owned(),
            socket_dir: paths.socket_dir().to_path_buf(),
        })
    }

    /// Returns the instance id both sockets identify themselves with.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Returns the served state.
    #[must_use]
    pub fn state(&self) -> &Arc<ApplicationState> {
        &self.state
    }

    /// Returns a receiver that turns true when a client asked the host to stop.
    #[must_use]
    pub fn host_shutdown(&self) -> tokio::sync::watch::Receiver<bool> {
        self.control.host_shutdown()
    }

    /// Reports whether either socket listener stopped.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.application.is_finished() || self.control.is_finished()
    }

    /// Closes both sockets, removes their directory, and stops the notifier;
    /// the runtime is left to the caller.
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when a socket did not close cleanly.
    pub async fn shutdown(self) -> Result<(), LocalSocketError> {
        self.notifier.abort();
        self.progress_notifier.abort();
        drop(self.namespace);
        let control = self.control.shutdown().await;
        let application = self.application.shutdown().await;
        let _removed = std::fs::remove_dir(&self.socket_dir);
        control.and(application)
    }
}

/// Pushes every transient observation from an active run to connected
/// clients as an `ansi.progress` notification, so a frontend following its
/// own turn streams text and tool activity without waiting for the journal.
async fn notify_progress(state: Arc<ApplicationState>, notifications: NotificationHandle) {
    let mut progress = state.runtime.subscribe_progress();
    loop {
        match progress.recv().await {
            Ok(update) => {
                let Ok(update) = serde_json::to_value(&update) else {
                    continue;
                };
                let mut params = Map::new();
                params.insert("progress".to_owned(), update);
                let _receivers = notifications.notify("ansi.progress", params);
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_skipped)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Pushes every event committed after startup to connected clients, in order.
async fn notify_committed_events(state: Arc<ApplicationState>, notifications: NotificationHandle) {
    let mut cursor = state
        .readers
        .read(|dispatch| {
            dispatch.list_events(&EventFilter {
                newest_first: true,
                limit: Some(1),
                ..EventFilter::default()
            })
        })
        .ok()
        .and_then(|events| events.ok())
        .and_then(|events| events.first().and_then(|event| event.cursor));
    let mut wake = state.runtime.subscribe();
    loop {
        let after = cursor;
        let events = state
            .readers
            .read(move |dispatch| {
                dispatch.list_events(&EventFilter {
                    after_cursor: after,
                    ..EventFilter::default()
                })
            })
            .ok()
            .and_then(|events| events.ok())
            .unwrap_or_default();
        for event in events {
            cursor = event.cursor.or(cursor);
            let _receivers = notifications.notify_event(&event);
        }
        tokio::select! {
            changed = wake.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep(NOTIFY_POLL) => {}
        }
    }
}

/// Loads the workspace's declared agents and adds the built-in interactive
/// agent when the workspace does not declare one of its own.
fn served_revision(workspace: &Path) -> Result<ProjectRevision, RuntimeError> {
    let mut agents = if workspace.join("agents").exists() {
        ProjectRevision::load_agents(workspace)?
    } else {
        Default::default()
    };
    if !agents.contains_key(INTERACTIVE_AGENT) {
        let agent = built_in_agent(None, StepBudget::Unlimited)?;
        agents.insert(agent.slug.clone(), agent);
    }
    ProjectRevision::from_agents(workspace, agents).map_err(RuntimeError::from)
}

fn application_error(code: &str, detail: impl std::fmt::Display) -> ErrorObject {
    ErrorObject::application(SERVER_ERROR, code, detail.to_string(), Retryability::Final)
}

fn invalid_parameter(field: &str) -> ErrorObject {
    ErrorObject::protocol(
        INVALID_PARAMS,
        "invalid_parameters",
        format!("parameter {field:?} is invalid"),
    )
}

fn required_string(params: &Map<String, Value>, field: &str) -> Result<String, ErrorObject> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| invalid_parameter(field))
}

fn optional_string(
    params: &Map<String, Value>,
    field: &str,
) -> Result<Option<String>, ErrorObject> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
        Some(_other) => Err(invalid_parameter(field)),
    }
}

fn runtime_identity(now: i64) -> Result<RuntimeEventIdentity, ErrorObject> {
    RuntimeEventIdentity::new(format!("runtime_{}", uuid::Uuid::new_v4()), now)
        .map_err(|error| application_error("identity", error))
}

fn now_ms() -> Result<i64, String> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    i64::try_from(duration.as_millis()).map_err(|error| error.to_string())
}
