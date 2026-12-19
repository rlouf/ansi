//! Reactively routes durable native runtime ingress and agent work.
//!
//! Threads, and where async runs:
//!
//! - The actor (`runtime/actor.rs`) is one plain thread. It owns the writing
//!   database connection and a mailbox of `RuntimeCommand`s, and never
//!   blocks on async work.
//! - Each claimed turn, egress delivery, and mounted operation runs on a
//!   worker thread of its own, reporting back through the mailbox. A worker
//!   that needs async I/O, a turn's model calls or a web search, blocks on
//!   the host's one shared I/O runtime (`host/io_runtime.rs`).
//! - Three services own a runtime because dropping it is how they stop:
//!   the plugin service, whose MCP connections and mounted tools share its
//!   small multi-thread runtime, the namespace server on its thread, and
//!   the local server on its own.
//! - Observers learn of commits through [`RuntimeWake`], a tokio `watch`
//!   the actor signals once per batch, before any caller hears its reply.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi_dispatch::{
    AttemptCompletion, AttemptFailure, AttemptFailureCode, ClaimToken, Dispatch, QueueClaim,
    QueueItemId, QueueLane, RetryPolicy, Route, RuntimeEventIdentity,
};
use ansi_journal::{DraftEvent, Event, EventFilter};
use ansi_manifest::AgentSpec;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{broadcast, watch};
use uuid::Uuid;

use crate::plugins::{LazyPluginService, PluginService, ServiceConfig};
use crate::{
    CancellationToken, ProjectRevision, ProjectRevisionStore, Scheduler, SystemClock, UuidIdSource,
    model,
};
use crate::{InvocationContext, timeline};

pub(crate) use ansi_frontend::builtin_agent;
mod completion;
pub(crate) use ansi_frontend::io_runtime;
pub use completion::{CompletionHandoffError, CompletionHandoffErrorKind, attempt_completion};
pub mod runtime_services;

mod actor;
pub use actor::Lanes;
use actor::*;
mod agent_execution;
use agent_execution::*;
pub(super) use agent_execution::{AgentEventSink, agent_base_directory};
pub use agent_execution::{AgentProgress, PLAN9_RUNNER_GUIDE};
/// The fake MCP server the integration tests use, for tests of plugin calls.
#[cfg(test)]
#[allow(dead_code, unused_imports)]
#[path = "../../../tests/support/mcp.rs"]
mod mcp_support;
mod session_control;
pub(crate) use session_control::Selector;

#[cfg(test)]
mod tests;
use session_control::{
    append_child_fact, record_child_results, recover_interrupted_children, recover_open_calls,
    session_control, session_read,
};

const DUE_ADVANCE_LIMIT: usize = 128;
const AGENT_CAPACITY: usize = 4;
const INTERACTIVE_CAPACITY: usize = 2;
const SUBAGENT_CAPACITY: usize = 8;
const AGENT_LEASE_MS: u64 = 60_000;
const AGENT_HEARTBEAT_MS: i64 = 15_000;
const AGENT_WORKER_NAME: &str = "native-agent";
const SCHEDULE_TICK_INTERVAL_MS: i64 = 30_000;

/// Whether a session-control request only reads, so a server may answer it
/// from a journal reader instead of the actor's mailbox.
#[must_use]
pub fn session_read_action(params: &Map<String, Value>) -> bool {
    crate::SessionEnvelope::parse(params.clone()).is_ok_and(|envelope| envelope.request.is_read())
}

/// Answers a read-only session-control request against a journal reader.
///
/// # Errors
///
/// Returns [`RuntimeError`] when the request is malformed or names an unknown
/// session.
pub fn answer_session_read(
    dispatch: &Dispatch,
    params: Map<String, Value>,
) -> Result<Value, RuntimeError> {
    let envelope = crate::SessionEnvelope::parse(params).map_err(RuntimeError::new)?;
    answer_parsed_read(dispatch, &envelope.request)
}

pub(crate) fn answer_parsed_read(
    dispatch: &Dispatch,
    request: &crate::SessionRequest,
) -> Result<Value, RuntimeError> {
    let children = crate::runtime_services::delegations(dispatch)?;
    session_read(dispatch, &children, request)?.encode()
}

/// Reports a native runtime failure: what went wrong, and the lower-level
/// error it came from when there was one.
#[derive(Debug)]
pub struct RuntimeError {
    detail: String,
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl RuntimeError {
    pub(crate) fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            source: None,
        }
    }

    fn context(self, operation: &str) -> Self {
        Self {
            detail: format!("{operation}: {self}"),
            source: Some(Box::new(self)),
        }
    }
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for RuntimeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// Lets `?` carry a lower-level failure into the runtime: its message
/// becomes the runtime's, and the error itself stays as the source.
macro_rules! runtime_error_from {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for RuntimeError {
            fn from(error: $error) -> Self {
                Self {
                    detail: error.to_string(),
                    source: Some(Box::new(error)),
                }
            }
        }
    )*};
}

runtime_error_from!(
    session_control::Rejection,
    ansi_dispatch::DispatchError,
    ansi_dispatch::RetryPolicyError,
    ansi_dispatch::RuntimeIdParseError,
    ansi_dispatch::SessionError,
    ansi_substrate::CanonicalJsonError,
    crate::plugins::PluginStoreError,
    crate::plugins::ServiceError,
    crate::project_revision::ProjectError,
    ansi_interpreter::SessionError,
    crate::runtime_services::SchedulerError,
    ansi_interpreter::InterpreterError,
    serde_json::Error,
    std::io::Error,
    std::string::FromUtf8Error,
    std::time::SystemTimeError,
);

/// Reports the result of one durably accepted ingress event.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct IngressResult {
    /// Contains the retained event identity.
    pub event_id: String,
    /// Monotonic journal cursor assigned to the retained event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    /// Reports whether this call appended a new durable event.
    pub inserted: bool,
    /// Counts the durable agent routes retained for the event.
    pub route_count: usize,
}

pub use ansi_session::{RuntimeHealth, RuntimeStatus};
/// Carries a coalescing local notification after durable work commits.
#[derive(Clone)]
pub struct RuntimeWake {
    sender: watch::Sender<u64>,
    /// Reads parked at the end of a journal file, woken with the epoch.
    readers: ansi_ninep::Wake,
}

impl RuntimeWake {
    fn new(readers: ansi_ninep::Wake) -> (Self, watch::Receiver<u64>) {
        let (sender, receiver) = watch::channel(0_u64);
        (Self { sender, readers }, receiver)
    }

    /// Returns a receiver for future wake epochs.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.sender.subscribe()
    }

    /// The signal a file served from the journal parks on.
    pub(crate) fn readers(&self) -> ansi_ninep::Wake {
        self.readers.clone()
    }

    fn signal(&self) -> u64 {
        let next = self.sender.borrow().saturating_add(1);
        self.sender.send_replace(next);
        self.readers.wake();
        next
    }

    fn epoch(&self) -> u64 {
        *self.sender.borrow()
    }
}

/// Where a run's transient observations go: every subscriber, and every
/// read parked at the end of a `progress` file.
#[derive(Clone)]
pub(super) struct ProgressSink {
    sender: broadcast::Sender<AgentProgress>,
    readers: ansi_ninep::Wake,
}

impl ProgressSink {
    fn new(readers: ansi_ninep::Wake) -> Self {
        let (sender, _initial_receiver) = broadcast::channel(256);
        Self { sender, readers }
    }

    pub(super) fn send(&self, update: AgentProgress) {
        let _receivers = self.sender.send(update);
        self.readers.wake();
    }

    #[cfg(test)]
    fn subscribe(&self) -> broadcast::Receiver<AgentProgress> {
        self.sender.subscribe()
    }
}

/// Owns Dispatch and agent lanes.
pub struct Runtime {
    sender: mpsc::Sender<RuntimeCommand>,
    wake: RuntimeWake,
    progress: ProgressSink,
    health: watch::Receiver<RuntimeHealth>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    plugins: Arc<LazyPluginService>,
    readers: Arc<crate::journal_read::SharedReaders>,
    namespace: Arc<crate::services::namespace::Namespace>,
    /// The id of the revision the runtime serves, which a person's sessions
    /// name to plugin servers.
    revision_id: Arc<Mutex<String>>,
}

impl Runtime {
    /// Returns the plugin service this runtime serves its shells with.
    pub fn plugins(&self) -> Arc<LazyPluginService> {
        Arc::clone(&self.plugins)
    }

    /// Returns the shared read-only journal connection pool for this runtime.
    pub(crate) fn readers(&self) -> Arc<crate::journal_read::SharedReaders> {
        Arc::clone(&self.readers)
    }

    /// Returns this runtime's private 9P service namespace.
    pub(crate) fn namespace(&self) -> Arc<crate::services::namespace::Namespace> {
        Arc::clone(&self.namespace)
    }

    /// Serves this runtime's 9P namespace at `path` for clients attaching by session id.
    pub(crate) fn serve_namespace(&self, path: &Path) -> std::io::Result<ansi_ninep::Listener> {
        self.namespace.serve(path)
    }

    /// Mounts `entries` at the root of this runtime's 9P namespace.
    pub(crate) fn mount_root(
        &self,
        entries: Vec<(String, ansi_ninep::Entry)>,
    ) -> std::io::Result<()> {
        self.namespace.mount_root(entries)
    }

    /// Returns a journal that records a person's plugin facts as runtime
    /// ingress, the way `events.publish` records `ansi.*` facts.
    pub(crate) fn fact_journal(&self) -> Arc<dyn crate::plugins::PluginJournal> {
        Arc::new(FactJournal {
            sender: self.sender.clone(),
        })
    }

    /// Returns an event sink routed through this runtime's actor mailbox.
    pub(crate) fn event_sink(&self) -> AgentEventSink {
        AgentEventSink {
            sender: self.sender.clone(),
        }
    }

    /// Opens a durable Dispatch actor with the built-in Rust agent executor.
    pub fn start(
        database_path: impl AsRef<Path>,
        revision: ProjectRevision,
    ) -> Result<Self, RuntimeError> {
        Self::start_builtin(database_path.as_ref(), revision, Lanes::server())
    }

    /// Opens an actor for human turns and delegated children.
    ///
    /// Scheduled and event-triggered work remains reserved for the server.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the database or the actor cannot start.
    pub fn start_interactive(
        database_path: impl AsRef<Path>,
        revision: ProjectRevision,
    ) -> Result<Self, RuntimeError> {
        Self::start_builtin(database_path.as_ref(), revision, Lanes::interactive_only())
    }

    fn start_builtin(
        database_path: &Path,
        revision: ProjectRevision,
        lanes: Lanes,
    ) -> Result<Self, RuntimeError> {
        let readers = Arc::new(crate::journal_read::SharedReaders::new(
            database_path.to_path_buf(),
        ));
        let namespace = crate::services::namespace::Namespace::new()?;
        let (agent_runner, environment) =
            built_in_agent_runner(database_path, Arc::clone(&readers), Arc::clone(&namespace))?;
        let runtime = Self::start_inner(
            database_path,
            revision,
            Some(agent_runner),
            lanes,
            readers,
            namespace,
        )?;
        runtime.mount_agents(&environment)?;
        runtime.configure_context(&environment)?;
        runtime.configure_direct_sessions(&environment, database_path)?;
        Ok(runtime)
    }

    /// Gives every session's namespace an `/agents` directory backed by this
    /// runtime: creation and steering go through the actor, reads through a
    /// read-only connection.
    fn mount_agents(
        &self,
        environment: &crate::environment::Environment,
    ) -> Result<(), RuntimeError> {
        let directories = self.session_directories();
        environment
            .mount_for_sessions(Arc::new(move |session: &str| {
                crate::services::namespace::SessionMounts {
                    entries: vec![("sessions".to_owned(), directories.mount(session))],
                    actions: directories.actions(session),
                }
            }))
            .map_err(|error| RuntimeError::new(format!("cannot mount /sessions: {error}")))
    }

    /// Connects every session's `/context/` control and object views to this
    /// runtime's actor mailbox (for durable writes) and read-only journal pool.
    fn configure_context(
        &self,
        environment: &crate::environment::Environment,
    ) -> Result<(), RuntimeError> {
        let backend = crate::services::context::ContextBackend {
            sink: AgentEventSink {
                sender: self.sender.clone(),
            },
            readers: self.readers(),
        };
        environment
            .set_context_backend(backend)
            .map_err(|error| RuntimeError::new(format!("cannot configure /context: {error}")))
    }

    /// Wires direct interactive PTY sessions (`ansi run <claude|codex|bash>`) so
    /// each session receives `/skills` and authorized `/tools` (MCP plugins)
    /// without mounting `/context/`.
    fn configure_direct_sessions(
        &self,
        environment: &Arc<crate::environment::Environment>,
        database: &Path,
    ) -> Result<(), RuntimeError> {
        let env_weak = Arc::downgrade(environment);
        let plugins = Arc::clone(&self.plugins);
        let sink = AgentEventSink {
            sender: self.sender.clone(),
        };
        let readers = self.readers();
        let database = database.to_path_buf();
        let revision_id = Arc::clone(&self.revision_id);
        environment
            .set_direct_session_preparer(Arc::new(move |session_id: &str, workspace: &Path| {
                let Some(environment) = env_weak.upgrade() else {
                    return Err(std::io::Error::other("runtime stopped"));
                };
                environment.configure_context(session_id, false)?;
                // A person runs this session; the workspace's `ansi.toml`
                // says what it may write, and an unreadable one protects
                // the default paths.
                let read_only = crate::project_config::ProjectConfig::load(workspace)
                    .map(|config| config.sandbox.read_only)
                    .unwrap_or_else(|_| crate::project_config::SandboxConfig::default().read_only);
                environment.configure_read_only(session_id, &read_only)?;
                let interactive_agent = crate::builtin_agent::built_in_agent(
                    None,
                    ansi_interpreter::StepBudget::Unlimited,
                )
                .map_err(|error| std::io::Error::other(error.to_string()))?;
                let mounted_skills =
                    crate::skills::collect_mounted_skills(&interactive_agent, workspace, &[])
                        .map_err(std::io::Error::other)?;
                environment.configure_skills(session_id, mounted_skills)?;

                let served = revision_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let context = crate::services::Context::with_runtime(
                    session_id.to_owned(),
                    format!("run-{}", Uuid::new_v4()),
                    database.clone(),
                    Some(sink.clone()),
                    Arc::clone(&readers),
                )
                .with_caller(None, Some(served), None);
                environment.configure_tool("web", "search", context.clone(), None)?;
                let mut discovered = crate::plugins::DiscoveredPlugins::default();
                if let Ok(inventory) = plugins.inventory_for_workspace(Some(workspace))
                    && !inventory.is_empty()
                    && let Ok(service) = plugins.service()
                {
                    let mut grants = BTreeMap::new();
                    for plugin in inventory.plugins {
                        grants.insert(
                            plugin.manifest.name.as_str().to_owned(),
                            ansi_plugin::Grants::new([
                                ansi_plugin::Permission::Read,
                                ansi_plugin::Permission::Write,
                            ]),
                        );
                    }
                    for invalid in inventory.invalid {
                        grants.insert(
                            invalid.name,
                            ansi_plugin::Grants::new([ansi_plugin::Permission::Read]),
                        );
                    }
                    if let Ok(found) = service.discover_filesystem_tools(
                        &grants,
                        ansi_plugin::Source::Human,
                        Some(workspace),
                    ) {
                        discovered = found;
                    }
                }
                environment.configure_mcp_with_unavailable(
                    context,
                    discovered.tools,
                    discovered.unavailable,
                )?;
                Ok(())
            }))
            .map_err(|error| {
                RuntimeError::new(format!("cannot configure direct PTY sessions: {error}"))
            })
    }

    /// The directories of this runtime's sessions, as `/agents` shows them:
    /// what every actor mounts, and what the namespace root serves a trusted
    /// client under `sessions/`.
    pub(crate) fn session_directories(&self) -> Arc<crate::agents::Directories> {
        let control_sender = self.sender.clone();
        let control: crate::agents::SessionControl = Arc::new(move |envelope| {
            let (reply, receiver) = mpsc::channel();
            control_sender
                .send(RuntimeCommand::SessionControl { envelope, reply })
                .map_err(|_error| RuntimeError::new("the runtime actor is not running"))?;
            receiver
                .recv()
                .map_err(|_error| RuntimeError::new("the runtime actor stopped during a request"))??
                .encode()
        });
        crate::agents::Directories::new(self.readers(), control, self.streams())
    }

    fn start_inner(
        database_path: &Path,
        revision: ProjectRevision,
        agent_runner: Option<Arc<AgentRunner>>,
        lanes: Lanes,
        readers: Arc<crate::journal_read::SharedReaders>,
        namespace: Arc<crate::services::namespace::Namespace>,
    ) -> Result<Self, RuntimeError> {
        let lanes = lanes.configured()?;
        let routes = revision.routes()?;
        let scheduler = Scheduler::from_agents(revision.agents())?;
        let archive_parent = database_path.parent().ok_or_else(|| {
            RuntimeError::new("the native dispatch database has no parent directory")
        })?;
        let archive = ProjectRevisionStore::new(archive_parent.join("revisions"));
        archive.record(&revision)?;
        let revision_id = Arc::new(Mutex::new(revision.revision_id().to_owned()));
        let mut dispatch = Dispatch::open(database_path)
            .map_err(|error| RuntimeError::new(format!("cannot open native dispatch: {error}")))?;
        // The release that recovers the store is the release on record.
        dispatch
            .record_release(&ansi_dispatch::Release::current(), current_time_ms()?)
            .map_err(|error| RuntimeError::new(format!("cannot record the release: {error}")))?;
        recover_interrupted_children(&mut dispatch)?;
        recover_open_calls(&mut dispatch)?;
        let plugins = ServiceConfig::for_this_process()
            .map_err(|error| RuntimeError::new(format!("plugin service: {error}")))?;
        let plugins = Arc::new(LazyPluginService::with_namespace(
            plugins,
            Arc::clone(&namespace),
        ));
        let (sender, receiver) = mpsc::channel();
        // One signal wakes every read parked at the end of a session file,
        // whether a commit or an observation is what arrived.
        let readers_wake = ansi_ninep::Wake::new();
        let (wake, _initial_receiver) = RuntimeWake::new(readers_wake.clone());
        let progress = ProgressSink::new(readers_wake);
        let (health_sender, health) = watch::channel(RuntimeHealth::default());
        let next_schedule_tick_ms = current_time_ms()?;
        let actor_wake = wake.clone();
        let actor_sender = sender.clone();
        let actor_progress = progress.clone();
        let actor_plugins = Arc::clone(&plugins);
        #[cfg(test)]
        let inputs = tests::clock::current();
        let thread = thread::Builder::new()
            .name("ansi-dispatch".to_owned())
            .spawn(move || {
                #[cfg(test)]
                tests::clock::install(inputs);
                run_actor(ActorConfig {
                    dispatch,
                    project: ServedProject {
                        revision,
                        routes,
                        scheduler,
                        next_schedule_tick_ms,
                        archive,
                    },
                    receiver,
                    sender: actor_sender,
                    wake: actor_wake,
                    progress: actor_progress,
                    agent_runner,
                    lanes,
                    plugins: actor_plugins,
                    health: health_sender,
                })
            })
            .map_err(|error| RuntimeError::new(format!("cannot start dispatch actor: {error}")))?;
        Ok(Self {
            sender,
            wake,
            progress,
            health,
            thread: Mutex::new(Some(thread)),
            plugins,
            readers,
            namespace,
            revision_id,
        })
    }

    #[cfg(test)]
    pub(crate) fn start_without_agents_for_test(
        database_path: impl AsRef<Path>,
        revision: ProjectRevision,
    ) -> Result<Self, RuntimeError> {
        let readers = Arc::new(crate::journal_read::SharedReaders::new(
            database_path.as_ref().to_path_buf(),
        ));
        let namespace = crate::services::namespace::Namespace::new()?;
        Self::start_inner(
            database_path.as_ref(),
            revision,
            None,
            Lanes::server(),
            readers,
            namespace,
        )
    }

    #[cfg(test)]
    pub(crate) fn event_sink_for_test(&self) -> AgentEventSink {
        AgentEventSink {
            sender: self.sender.clone(),
        }
    }

    #[cfg(test)]
    fn start_with_test_agent_runner(
        database_path: impl AsRef<Path>,
        revision: ProjectRevision,
        agent_runner: Arc<AgentRunner>,
    ) -> Result<Self, RuntimeError> {
        Self::start_with_test_lanes(database_path, revision, agent_runner, Lanes::server())
    }

    #[cfg(test)]
    fn start_with_test_lanes(
        database_path: impl AsRef<Path>,
        revision: ProjectRevision,
        agent_runner: Arc<AgentRunner>,
        lanes: Lanes,
    ) -> Result<Self, RuntimeError> {
        let readers = Arc::new(crate::journal_read::SharedReaders::new(
            database_path.as_ref().to_path_buf(),
        ));
        let namespace = crate::services::namespace::Namespace::new()?;
        Self::start_inner(
            database_path.as_ref(),
            revision,
            Some(agent_runner),
            lanes,
            readers,
            namespace,
        )
    }

    #[cfg(test)]
    fn start_interactive_with_test_agent_runner(
        database_path: impl AsRef<Path>,
        revision: ProjectRevision,
        agent_runner: Arc<AgentRunner>,
    ) -> Result<Self, RuntimeError> {
        let readers = Arc::new(crate::journal_read::SharedReaders::new(
            database_path.as_ref().to_path_buf(),
        ));
        let namespace = crate::services::namespace::Namespace::new()?;
        Self::start_inner(
            database_path.as_ref(),
            revision,
            Some(agent_runner),
            Lanes::interactive_only(),
            readers,
            namespace,
        )
    }

    /// Returns a receiver for every post-commit work notification.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn subscribe_progress(&self) -> broadcast::Receiver<AgentProgress> {
        self.progress.subscribe()
    }

    /// Returns the wake handle signaled whenever durable journal events commit.
    pub(crate) fn readers_wake(&self) -> ansi_ninep::Wake {
        self.wake.readers()
    }

    /// What a session's `events` and `progress` files are served from.
    fn streams(&self) -> crate::agents::Streams {
        let actor = self.sender.clone();
        crate::agents::Streams {
            wake: self.wake.readers(),
            progress: self.progress.sender.clone(),
            // The actor knows what runs and what each turn holds. When it
            // cannot be asked, the read simply waits, as it always did.
            dead_end: Arc::new(move |reader, target| {
                let (reply, receiver) = mpsc::channel();
                actor
                    .send(RuntimeCommand::DeadEnd {
                        reader: reader.to_owned(),
                        target: target.to_owned(),
                        reply,
                    })
                    .ok()?;
                receiver.recv().ok()?.ok().flatten()
            }),
        }
    }

    /// Durably stores and immediately routes one external event.
    pub fn ingest(&self, draft: DraftEvent) -> Result<IngressResult, RuntimeError> {
        self.request(|reply| RuntimeCommand::Ingest { draft, reply })
    }

    /// Delivers a mid-turn steering message to `session_id` if it currently has
    /// an active running turn, returning `true` if accepted for injection or
    /// `false` if the session is idle.
    pub fn push_steer(
        &self,
        session_id: &str,
        message: ansi_agent::SteerMessage,
    ) -> Result<bool, RuntimeError> {
        let (reply, receiver) = mpsc::channel();
        self.sender
            .send(RuntimeCommand::PushSteer {
                session_id: session_id.to_owned(),
                message,
                reply,
            })
            .map_err(|_error| RuntimeError::new("the runtime actor is not running"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the runtime actor stopped during steer"))
    }

    /// Replaces routes for future ingress without changing existing work.
    pub fn reload(&self, revision: ProjectRevision) -> Result<(), RuntimeError> {
        let revision_id = revision.revision_id().to_owned();
        self.request(|reply| RuntimeCommand::Reload { revision, reply })?;
        *self
            .revision_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = revision_id;
        Ok(())
    }

    pub(crate) fn serve_project(&self) -> Result<(), RuntimeError> {
        self.request(|reply| RuntimeCommand::ServeProject { reply })
    }

    #[cfg(test)]
    pub(crate) fn session_control(
        &self,
        params: Map<String, Value>,
    ) -> Result<Value, RuntimeError> {
        self.session_request(crate::SessionEnvelope::parse(params).map_err(RuntimeError::new)?)
    }

    pub(crate) fn session_request(
        &self,
        envelope: crate::SessionEnvelope,
    ) -> Result<Value, RuntimeError> {
        self.request(|reply| RuntimeCommand::SessionControl { envelope, reply })?
            .encode()
    }

    /// Holds new turns back for `for_ms`, so that the turns that run can
    /// reach their boundary before a restart.
    ///
    /// During a drain the runtime starts no new turn, except a delegated
    /// turn whose parent turn runs. Queued work stays queued. The drain ends
    /// by itself after `for_ms`, so a restart that never comes cannot hold
    /// the runtime. A drain is not durable.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the actor is not running.
    pub fn drain(&self, for_ms: i64) -> Result<(), RuntimeError> {
        self.request(|reply| RuntimeCommand::Drain {
            for_ms: Some(for_ms),
            reply,
        })
    }

    /// Ends a drain before its end time and starts the held turns.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the actor is not running.
    pub fn resume(&self) -> Result<(), RuntimeError> {
        self.request(|reply| RuntimeCommand::Drain {
            for_ms: None,
            reply,
        })
    }

    /// Returns durable queue and timer state.
    pub fn status(&self) -> Result<RuntimeStatus, RuntimeError> {
        self.request(|reply| RuntimeCommand::Status { reply })
    }

    /// Returns maintenance health without waiting for the actor or reading the database.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn inspect(runtime: &ansi_host::Runtime) {
    /// if let Some(error) = runtime.health().error {
    ///     eprintln!("Runtime degraded: {error}");
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn health(&self) -> RuntimeHealth {
        self.health.borrow().clone()
    }

    /// Publishes due schedules and starts their routed agent work.
    pub fn tick_schedules(&self, now_ms: i64) -> Result<usize, RuntimeError> {
        self.request(|reply| RuntimeCommand::TickSchedules { now_ms, reply })
    }

    /// Reads durable state through the actor's own dispatch connection.
    /// Queries neither schedule a refresh nor wake observers. Use
    /// [`Self::mutate`] for writes.
    ///
    /// ```compile_fail,E0596
    /// fn invalid(runtime: &ansi_host::Runtime) {
    ///     runtime.query(|db| db.rebuild_projections()).unwrap();
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the actor is not running.
    pub fn query<T>(
        &self,
        query: impl FnOnce(&Dispatch) -> T + Send + 'static,
    ) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
    {
        let (reply, receiver) = mpsc::channel();
        let query = Box::new(move |dispatch: &Dispatch| {
            let _sent = reply.send(query(dispatch));
        });
        self.sender
            .send(RuntimeCommand::Query { query })
            .map_err(|_error| RuntimeError::new("the runtime actor is not running"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the runtime actor stopped during a query"))
    }

    /// Changes durable state through the actor, then lets it pick up new work.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the actor is not running.
    pub fn mutate<T>(
        &self,
        mutation: impl FnOnce(&mut Dispatch) -> T + Send + 'static,
    ) -> Result<T, RuntimeError>
    where
        T: Send + 'static,
    {
        let (reply, receiver) = mpsc::channel();
        let mutation = Box::new(move |dispatch: &mut Dispatch| {
            let _sent = reply.send(mutation(dispatch));
        });
        self.sender
            .send(RuntimeCommand::Mutate { mutation })
            .map_err(|_error| RuntimeError::new("the runtime actor is not running"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the runtime actor stopped during a mutation"))
    }

    /// Stops the actor and asks active agents to cancel.
    pub fn shutdown(&self) -> Result<(), RuntimeError> {
        let result = self.request(|reply| RuntimeCommand::Shutdown { reply });
        let thread = self
            .thread
            .lock()
            .map_err(|_error| RuntimeError::new("the dispatch actor state is unavailable"))?
            .take();
        if let Some(thread) = thread {
            thread
                .join()
                .map_err(|_error| RuntimeError::new("the dispatch actor panicked"))?;
        }
        result
    }

    fn request<T>(
        &self,
        build: impl FnOnce(mpsc::Sender<Result<T, RuntimeError>>) -> RuntimeCommand,
    ) -> Result<T, RuntimeError> {
        let (sender, receiver) = mpsc::channel();
        self.sender
            .send(build(sender))
            .map_err(|_error| RuntimeError::new("the dispatch actor is not running"))?;
        receiver
            .recv()
            .map_err(|_error| RuntimeError::new("the dispatch actor stopped before replying"))?
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _result = self.shutdown();
    }
}

pub(crate) fn current_time_ms() -> Result<i64, RuntimeError> {
    #[cfg(test)]
    if let Some(now) = tests::clock::now() {
        return Ok(now);
    }
    let duration = SystemTime::now().duration_since(UNIX_EPOCH)?;
    duration
        .as_millis()
        .try_into()
        .map_err(|_error| RuntimeError::new("the current time does not fit Unix milliseconds"))
}

fn format_timestamp(timestamp_ms: i64) -> Result<String, RuntimeError> {
    let timestamp = Timestamp::from_millisecond(timestamp_ms)
        .map_err(|_error| RuntimeError::new("the current time is outside the RFC 3339 range"))?;
    Ok(format!("{timestamp:.3}"))
}

fn format_timestamp_now() -> String {
    format!("{:.3}", Timestamp::now())
}

fn next_uuid() -> Uuid {
    #[cfg(test)]
    if let Some(id) = tests::clock::uuid() {
        return id;
    }
    Uuid::new_v4()
}

fn next_event_id(prefix: &str) -> String {
    format!("{prefix}_{}", next_uuid())
}

fn runtime_identity(now_ms: i64) -> RuntimeEventIdentity {
    RuntimeEventIdentity::new(next_event_id("runtime"), now_ms)
        .expect("generated runtime identities are non-empty")
}
