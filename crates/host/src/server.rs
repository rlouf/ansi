//! Serves the runtime to its clients as a namespace on one socket.
//!
//! A server owns the runtime actor for one state directory and binds the
//! runtime's socket, where a client attaches by session id to a session's
//! own directory or by no name to the root: the journal, the project's
//! revisions, session control, plugin leases, the runtime's status, and its
//! `ctl`. The [`ApplicationState`] holds what those files answer with.
//!
//! Requests that only read the journal are answered by a pool of read-only
//! connections rather than the actor, so a frontend's read completes while
//! the actor is busy committing or refreshing work.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ansi_journal::DraftEvent;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::builtin_agent::{INTERACTIVE_AGENT, built_in_agent};
use crate::journal_read::SharedReaders;
use crate::runtime_services::RuntimePaths;
use crate::session_request::{Message, SessionEnvelope, SessionRequest};
use crate::{ProjectRevision, Runtime, RuntimeError};
use ansi_interpreter::StepBudget;

pub(crate) mod agents;
pub(crate) mod documents;
mod http;
pub mod lifecycle;
mod listeners;
mod local;
mod owned;
mod root;

pub use lifecycle::{
    DaemonStatus, ReloadReport, StatusReport, ensure_runtime, ensure_runtime_with_exe,
    lease_is_held, probe_runtime, reload_runtime, runtime_status, served_socket, status_report,
    stop_runtime, wait_for_shutdown,
};
pub use local::LocalServer;
pub use owned::{OwnedRuntime, OwnedRuntimeStart, OwnershipError};

/// The runtime actor plus everything the namespace's root files answer with.
pub struct ApplicationState {
    database: PathBuf,
    workspace: PathBuf,
    active_project: PathBuf,
    revision: Mutex<ProjectRevision>,
    revisions: super::ProjectRevisionStore,
    runtime: Runtime,
    readers: Arc<SharedReaders>,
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
        let readers = runtime.readers();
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

    /// Returns the canonical workspace directory this state serves.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Reads one stream consumer's persisted cursor (`0` when absent).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the consumer name is invalid or SQLite fails.
    pub(crate) fn consumer_cursor(&self, name: &str) -> Result<u64, RuntimeError> {
        let name = name.to_owned();
        self.read_journal(move |dispatch| dispatch.consumer_cursor(&name))
    }

    /// Updates one stream consumer's persisted cursor through the actor.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the consumer name is invalid or SQLite fails.
    pub(crate) fn set_consumer_cursor(&self, name: &str, cursor: u64) -> Result<u64, RuntimeError> {
        let name = name.to_owned();
        let now_ms = crate::runtime::current_time_ms()?;
        self.runtime
            .mutate(move |dispatch| dispatch.set_consumer_cursor(&name, cursor, now_ms))??;
        Ok(cursor)
    }

    /// Lists all persisted `(consumer_name, cursor)` pairs.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when SQLite fails.
    pub(crate) fn list_consumer_cursors(&self) -> Result<Vec<(String, u64)>, RuntimeError> {
        self.read_journal(|dispatch| dispatch.list_consumer_cursors())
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

    /// One session-control request from a client: what `ansi ls` and
    /// the session files send. Reads are answered from the reader pool;
    /// writes go to the actor.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the request is refused or fails.
    pub fn session_control(&self, params: Map<String, Value>) -> Result<Value, RuntimeError> {
        if params
            .get("action")
            .and_then(Value::as_str)
            .is_some_and(|action| action.starts_with('_'))
        {
            return Err(RuntimeError::new(
                "this operation belongs to the runtime executor",
            ));
        }
        if params.contains_key("origin") || params.contains_key("caller_session") {
            return Err(RuntimeError::new(
                "the request origin is set by the runtime, not by clients",
            ));
        }
        let envelope = crate::SessionEnvelope::parse(params).map_err(RuntimeError::new)?;
        if envelope.request.is_read() {
            return self.readers.read_runtime(|dispatch| {
                crate::runtime::answer_parsed_read(dispatch, &envelope.request)
            })?;
        }
        self.runtime.session_request(envelope)
    }

    /// The runtime's identity and what it serves: the active project's
    /// status, maintenance health, and any readable queue and timer state.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the active project cannot be read.
    pub(crate) fn status_document(&self) -> Result<Value, RuntimeError> {
        let project = self.revision()?.status();
        let (runtime, runtime_error) = match self.runtime.status() {
            Ok(status) => (Some(status), None),
            Err(error) => (None, Some(error.to_string())),
        };
        Ok(json!({
            "pid": std::process::id(),
            "project": project,
            "runtime": runtime,
            "runtime_error": runtime_error,
            "health": self.runtime.health(),
        }))
    }

    /// Checks what a release must do before it becomes permanent: it answers
    /// its status with counters it can read, no maintenance failure is
    /// pending, and it reads the head of the journal. A runtime that exists
    /// has already opened the store, built the projections and recovered
    /// interrupted work.
    ///
    /// # Errors
    ///
    /// Returns the first cause found.
    pub fn self_check(&self) -> Result<(), String> {
        self.status_document().map_err(|error| error.to_string())?;
        self.runtime
            .status()
            .map_err(|error| format!("the runtime counters cannot be read: {error}"))?;
        if let Some(error) = self.runtime.health().error {
            return Err(error);
        }
        self.runtime
            .query(|dispatch| dispatch.head().map(drop))
            .map_err(|error| error.to_string())?
            .map_err(|error| format!("the head of the journal cannot be read: {error}"))
    }

    /// Reloads the workspace's declared agents and serves them, as
    /// `ansi runtime serve` beside a running runtime asks.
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
        self.runtime.reload(replacement.clone())?;
        replacement.write(&self.active_project)?;
        *revision = replacement;
        Ok(serde_json::to_value(revision.status())?)
    }

    /// Holds new turns back for `for_ms` so that running turns can reach
    /// their boundary before a restart. The drain ends by itself.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the runtime actor is not running.
    pub(crate) fn drain(&self, for_ms: i64) -> Result<Value, RuntimeError> {
        self.runtime.drain(for_ms)?;
        Ok(serde_json::json!({"draining": true, "for_ms": for_ms.max(0)}))
    }

    /// Ends a drain and starts the turns it held back.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the runtime actor is not running.
    pub(crate) fn resume(&self) -> Result<Value, RuntimeError> {
        self.runtime.resume()?;
        Ok(serde_json::json!({"draining": false}))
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
        let workspace = self.workspace();
        let installed = plugins.installed_for_workspace(Some(workspace))?;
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
        let revision_id = self
            .revision
            .lock()
            .ok()
            .map(|revision| revision.revision_id().to_owned());
        let request = crate::plugins::LeaseRequest {
            session_id: session.to_owned(),
            tool_context: crate::services::Context::with_runtime(
                session.to_owned(),
                "human".into(),
                self.database.clone(),
                Some(self.runtime.event_sink()),
                self.runtime.readers(),
            )
            .with_caller(None, revision_id, None),
            source: ansi_plugin::Source::Human,
            source_label: "user".to_owned(),
            grants,
            web_search: None,
            event_id: None,
            journal: self.runtime.fact_journal(),
        };
        let lease = plugins
            .service()?
            .lease_owned_for_workspace(request, pid, Some(workspace))?;
        Ok(json!({"lease_id": lease.id, "path": lease.path}))
    }

    /// Ends a person's lease by the id the lease reply named.
    pub(crate) fn release_plugins(&self, lease_id: &str) -> Value {
        if let Some(service) = self.runtime.plugins().started() {
            service.release_owned(lease_id);
        }
        json!({"released": true})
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
        for field in ["run_id", "turn_id"] {
            if params.get(field).is_some_and(|value| !value.is_null()) {
                return Err(RuntimeError::new(
                    "run_id and turn_id are assigned by the runtime, not by clients",
                ));
            }
        }
        let source = optional("source")?.unwrap_or_else(|| "ansi:client".to_owned());
        let idempotency_key = optional("idempotency_key")?;
        let caused_by = optional("caused_by")?;
        let session_id = optional("session_id")?;
        let delivery = optional("delivery")?;

        if let Some(session_id) = session_id {
            return self.publish_to_session(
                &session_id,
                event_type,
                payload,
                idempotency_key,
                caused_by,
                delivery.as_deref(),
            );
        }

        if delivery.is_some() {
            return Err(RuntimeError::new(
                "delivery mode requires a target session_id",
            ));
        }

        let result = self.runtime.ingest(DraftEvent {
            event_type: event_type.to_owned(),
            source,
            payload,
            idempotency_key,
            caused_by,
            session_id: None,
            run_id: None,
            turn_id: None,
        })?;
        Ok(serde_json::to_value(result)?)
    }

    fn resolve_target_session(&self, selector: &str) -> Result<String, RuntimeError> {
        let resolved =
            self.read_journal(|db| crate::runtime::Selector::Named(selector).select(db))?;
        match resolved {
            crate::Selection::Unique(id) => Ok(id),
            crate::Selection::Ambiguous => Err(RuntimeError::new(format!(
                "ambiguous session ID {selector:?}; use a longer prefix"
            ))),
            crate::Selection::None => Ok(selector.to_owned()),
        }
    }

    fn publish_to_session(
        &self,
        session_id: &str,
        event_type: &str,
        payload: Map<String, Value>,
        idempotency_key: Option<String>,
        caused_by: Option<String>,
        delivery: Option<&str>,
    ) -> Result<Value, RuntimeError> {
        let session_id = self.resolve_target_session(session_id)?;
        let (delivered, request) = match delivery.unwrap_or("queue") {
            "cancel" => (
                "cancelled",
                SessionRequest::Cancel {
                    id: session_id.clone(),
                    run: None,
                    reason: None,
                    cascade: false,
                },
            ),
            mode @ ("queue" | "steer") => {
                let text = session_event_content(event_type, &payload);
                if mode == "steer"
                    && self.runtime.push_steer(
                        &session_id,
                        ansi_agent::SteerMessage {
                            content: text.clone(),
                            event_id: caused_by,
                            event_type: event_type.to_owned(),
                        },
                    )?
                {
                    return Ok(json!({"session_id":session_id,"delivered":"steered"}));
                }
                (
                    "queued",
                    SessionRequest::Send(Message {
                        id: session_id.clone(),
                        text,
                        key: idempotency_key,
                        ..Message::default()
                    }),
                )
            }
            other => {
                return Err(RuntimeError::new(format!(
                    "delivery must be 'queue', 'steer', or 'cancel', got {other:?}"
                )));
            }
        };
        let reply = self.runtime.session_request(SessionEnvelope {
            request,
            origin: None,
            caller_session: None,
        })?;
        Ok(json!({"session_id":session_id,"delivered":delivered,"result":reply}))
    }

    /// Re-enqueues a terminal failed, cancelled, or dead-lettered queue item
    /// through the runtime actor so workers immediately claim it again.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the id is invalid, the item cannot be
    /// requeued, or the runtime actor stops.
    pub(crate) fn requeue_queue_item(
        &self,
        params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        let queue_item_id = params
            .get("queue_item_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| RuntimeError::new("requeue requires a non-empty queue_item_id"))?;
        let queue_item_id: ansi_dispatch::QueueItemId = queue_item_id.parse()?;
        let force = params
            .get("force")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
            .try_into()
            .map_err(|_error| RuntimeError::new("current time overflows i64 milliseconds"))?;
        let identity = ansi_dispatch::RuntimeEventIdentity::new(
            format!("runtime_{}", uuid::Uuid::new_v4()),
            now_ms,
        )?;
        let event = self.runtime.mutate(move |dispatch| {
            dispatch.requeue_queue_item(&queue_item_id, identity, force)
        })??;
        Ok(serde_json::to_value(event)?)
    }

    /// Runs one read on the reader pool, beside the actor.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when no reader can open or the read fails.
    pub fn read_journal<T>(
        &self,
        read: impl FnOnce(&ansi_dispatch::Dispatch) -> Result<T, ansi_dispatch::DispatchError>,
    ) -> Result<T, RuntimeError> {
        Ok(self.readers.read_runtime(read)??)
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
}

/// A running server: the state, its 9P socket, supervised plugin listeners,
/// and optional HTTP/SSE bridge.
pub struct Server {
    state: Arc<ApplicationState>,
    namespace: ansi_ninep::Listener,
    listeners: Option<listeners::ListenerSupervisor>,
    http: Option<http::HttpBridge>,
    host_shutdown: watch::Sender<bool>,
    instance_id: String,
    socket_dir: PathBuf,
}

impl Server {
    /// Binds the runtime's socket over an already started state and mounts
    /// the root files for it.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the socket cannot be bound.
    pub async fn bind(
        state: Arc<ApplicationState>,
        paths: &RuntimePaths,
        instance_id: &str,
    ) -> Result<Self, RuntimeError> {
        Self::bind_with_options(state, paths, instance_id, false).await
    }

    /// Binds the runtime's socket and, when `start_http` is `true` and
    /// `ansi.toml` configures `[http]`, starts the HTTP/SSE bridge and plugin
    /// listener supervisor.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the socket or HTTP bridge cannot bind.
    pub(crate) async fn bind_with_options(
        state: Arc<ApplicationState>,
        paths: &RuntimePaths,
        instance_id: &str,
        start_http: bool,
    ) -> Result<Self, RuntimeError> {
        crate::runtime_services::prepare_socket_dir(paths)
            .map_err(|error| RuntimeError::new(format!("socket directory: {error}")))?;
        let namespace = state
            .runtime()
            .serve_namespace(paths.socket())
            .map_err(|error| {
                RuntimeError::new(format!("cannot bind {}: {error}", paths.socket().display()))
            })?;
        let (host_shutdown, _initial_receiver) = watch::channel(false);
        let requests = host_shutdown.clone();
        state
            .runtime()
            .mount_root(root::entries(
                &state,
                instance_id,
                Arc::new(move || {
                    requests.send_replace(true);
                }),
                state.runtime().session_directories(),
            ))
            .map_err(|error| {
                RuntimeError::new(format!("cannot mount the namespace root: {error}"))
            })?;

        let (listeners, http) = if start_http {
            let installed = state
                .runtime()
                .plugins()
                .installed_for_workspace(Some(state.workspace()))?;
            let supervisor = listeners::ListenerSupervisor::spawn(
                &installed,
                |plugin_dir| state.runtime().plugins().is_trusted_plugin(plugin_dir),
                state.workspace(),
                paths.socket_dir(),
                paths.socket(),
            )?;
            let hook_sockets = supervisor.hook_sockets();
            let config = crate::project_config::ProjectConfig::load(state.workspace())
                .map_err(RuntimeError::new)?;
            let bridge = match config.http {
                Some(http_config) => Some(
                    http::HttpBridge::start(
                        paths.socket().to_path_buf(),
                        state.workspace().to_path_buf(),
                        state.runtime().plugins(),
                        http_config,
                        hook_sockets,
                    )
                    .await?,
                ),
                None => None,
            };
            (Some(supervisor), bridge)
        } else {
            (None, None)
        };

        Ok(Self {
            state,
            namespace,
            listeners,
            http,
            host_shutdown,
            instance_id: instance_id.to_owned(),
            socket_dir: paths.socket_dir().to_path_buf(),
        })
    }

    /// Exposes the same trusted namespace over TCP.
    ///
    /// The caller owns the returned listener. No authentication or TLS is added.
    pub fn serve_tcp(
        &self,
        address: std::net::SocketAddr,
    ) -> std::io::Result<ansi_ninep::TcpService> {
        self.namespace.serve_tcp(address)
    }

    /// Returns the bound HTTP/SSE bridge address when `[http]` is active.
    #[must_use]
    pub fn http_addr(&self) -> Option<std::net::SocketAddr> {
        self.http.as_ref().map(http::HttpBridge::local_addr)
    }

    /// Returns the instance id the socket identifies itself with.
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
    pub fn host_shutdown(&self) -> watch::Receiver<bool> {
        self.host_shutdown.subscribe()
    }

    /// Reports whether the socket stopped accepting connections.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.namespace.is_finished()
    }

    /// Closes the HTTP bridge and 9P socket and removes its directory; the
    /// runtime is left to the caller.
    ///
    /// # Errors
    ///
    /// This never fails today; the signature leaves room for a close that can.
    pub async fn shutdown(self) -> Result<(), RuntimeError> {
        if let Some(http) = self.http {
            http.shutdown().await;
        }
        if let Some(mut listeners) = self.listeners {
            listeners.shutdown();
        }
        drop(self.namespace);
        let _removed = std::fs::remove_dir(&self.socket_dir);
        Ok(())
    }
}

/// Loads the workspace's declared agents and adds the built-in interactive
/// agent when the workspace does not declare one of its own.
fn served_revision(workspace: &Path) -> Result<ProjectRevision, RuntimeError> {
    let mut bundle = if ProjectRevision::declares_agents(workspace) {
        ProjectRevision::load_agent_bundle(workspace)?
    } else {
        Default::default()
    };
    if !bundle.agents.contains_key(INTERACTIVE_AGENT) {
        let agent = built_in_agent(None, StepBudget::Unlimited)?;
        bundle.agents.insert(agent.slug.clone(), agent);
    }
    ProjectRevision::from_agents_with_assets(workspace, bundle.agents, bundle.assets)
        .map_err(RuntimeError::from)
}

fn session_event_content(event_type: &str, payload: &Map<String, Value>) -> String {
    if let Some(text) = payload.get("text").and_then(Value::as_str)
        && !text.is_empty()
    {
        return text.to_owned();
    }
    let body = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    format!("[event:{event_type}] {body}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_remains_readable_when_queue_counters_fail() {
        let temporary = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::for_database(temporary.path().join("ansi.sqlite")).unwrap();
        let state =
            ApplicationState::start_with_runtime(temporary.path(), &paths, |database, revision| {
                Runtime::start_without_agents_for_test(database, revision)
            })
            .unwrap();
        let healthy = state.self_check();
        let connection = rusqlite::Connection::open(paths.dispatch()).unwrap();
        connection
            .execute(
                "ALTER TABLE queue_items RENAME TO unavailable_queue_items",
                [],
            )
            .unwrap();

        let status = state.status_document();
        // A release with counters it cannot read does not pass its self-check.
        let unhealthy = state.self_check();
        connection
            .execute(
                "ALTER TABLE unavailable_queue_items RENAME TO queue_items",
                [],
            )
            .unwrap();
        state.runtime().shutdown().unwrap();

        assert_eq!(healthy, Ok(()));
        assert!(
            unhealthy
                .unwrap_err()
                .contains("the runtime counters cannot be read"),
        );

        let status = status.unwrap();
        assert_eq!(status["pid"], std::process::id());
        assert!(status["project"].is_object());
        assert!(status["health"].is_object());
        assert!(status["runtime"].is_null());
        assert!(
            status["runtime_error"]
                .as_str()
                .unwrap()
                .contains("queue_items")
        );
    }
}
