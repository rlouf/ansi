//! Composes operating-system services for the native ansi application.

use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ansi_agent::{AgentProposal, AgentRunResult, RunStopReason};
use ansi_dispatch::{AttemptCompletion, AttemptCompletionDisposition, AttemptControl};
use ansi_ipc::{
    Action, ErrorObject, ErrorResponse, Frame, FrameReader, MAX_FRAME_BYTES, METHOD_NOT_FOUND,
    Message, Notification, PeerIdentity, Request, Role, RuntimeConfig, Session, ShutdownDirection,
    validate_message,
};
use ansi_journal::Event;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, watch};
use tokio::task::{JoinHandle, JoinSet};

pub mod backend;
mod codex_auth;
mod control;
mod environment;
pub mod filesystem;
mod host_model;
pub mod interactive;
pub mod journal_read;
pub mod local_server;
pub mod mcp;
pub(crate) mod observation;
pub mod owned_runtime;
pub mod plugins;
pub mod project_revision;
pub mod projection;
pub mod remote;
pub mod runtime;
pub mod runtime_services;
pub mod server;
pub mod services;
mod shell_backend;
mod subagents;
pub(crate) mod terminal;
mod timeline;

pub use backend::{Backend, BackendError, ProgressSource, SubmittedTurn, TurnProgress};
pub use codex_auth::{CodexAuthError, CredentialStore, codex_credentials};
pub(crate) use control::ControlClient;
pub(crate) use interactive::FollowedTurn;
pub use interactive::{
    INTERACTIVE_AGENT, InteractiveAgent, InteractiveConfig, InteractiveHost, InvocationContext,
    ShellCommandRecord, append_session_event, instructions_with_skills, session_name_event,
    shell_binding_event, shell_command_event, validate_session_name,
};
pub use journal_read::{JournalClient, JournalRead};
pub use local_server::LocalServer;
pub use mcp::{McpClient, McpError};
pub use owned_runtime::{OwnedRuntime, OwnedRuntimeStart, OwnershipError};
pub use project_revision::{
    ActiveAgent, ActiveProjectStatus, ExecutorProfile, ExecutorReuse, Project, ProjectError,
    ProjectRevision, ProjectRevisionStore,
};
pub use projection::Projection;
pub use remote::{EventPush, IpcClient, ProgressPush, RemoteError};
pub use runtime::AgentProgress;
pub use runtime::{IngressResult, Runtime, RuntimeError, RuntimeStatus, RuntimeWake};
pub use runtime_services::{
    CallbackDraftRecorder, CallbackObserver, CancellationToken, ExecutorSelection,
    InvocationInputs, PrepareAgentError, PrepareAgentErrorKind, PreparedAgent, ScheduleStatus,
    Scheduler, SchedulerError, SchedulerErrorKind, SystemClock, UuidIdSource, prepare_agent,
};
pub use server::{ApplicationState, Server};

/// Checks model profiles and verifies their endpoints before runtime startup.
pub async fn check_project_models(revision: &ProjectRevision) -> Result<Vec<String>, String> {
    host_model::check_project(revision).await
}

const LOCAL_NOTIFICATION_CAPACITY: usize = 512;

/// The request that makes a connection follow one session's notifications.
pub const SUBSCRIBE_METHOD: &str = "ansi.events.subscribe";
/// The notification that tells a subscribed client it missed pushes.
pub const GAP_METHOD: &str = "ansi.events.gap";

type LocalRequestHandler = dyn Fn(Request) -> Result<Value, ErrorObject> + Send + Sync + 'static;

/// The session one application connection follows.
///
/// A connection receives no `event` or `ansi.progress` notification until it
/// subscribes. Afterwards it receives the ones belonging to its session, and
/// an [`GAP_METHOD`] notice whenever the server's buffer overtook the
/// connection, naming the last event it did deliver so the client can
/// recover the rest from the journal by cursor.
#[derive(Default)]
struct Subscription {
    session: Option<String>,
    delivered_cursor: Option<u64>,
}

impl Subscription {
    /// Follows the session an [`SUBSCRIBE_METHOD`] request names.
    fn subscribe(&mut self, params: &Map<String, Value>) -> Result<Value, ErrorObject> {
        let session = params
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty());
        let Some(session) = session else {
            return Err(ErrorObject::protocol(
                ansi_ipc::INVALID_PARAMS,
                "invalid_parameter",
                "session_id must be a non-empty string",
            ));
        };
        if self.session.as_deref() != Some(session) {
            self.session = Some(session.to_owned());
            self.delivered_cursor = None;
        }
        Ok(serde_json::json!({"session_id": session}))
    }

    /// Whether a notification belongs to the followed session.
    fn wants(&self, method: &str, params: &Map<String, Value>) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let owner = match method {
            "event" => params
                .get("event")
                .and_then(|event| event.get("session_id")),
            "ansi.progress" => params
                .get("progress")
                .and_then(|progress| progress.get("session_id")),
            _other => return true,
        };
        owner.and_then(Value::as_str) == Some(session.as_str())
    }

    /// Remembers the cursor of a delivered event for a later gap notice.
    fn delivered(&mut self, method: &str, params: &Map<String, Value>) {
        if method != "event" {
            return;
        }
        let cursor = params
            .get("event")
            .and_then(|event| event.get("cursor"))
            .and_then(Value::as_u64);
        if let Some(cursor) = cursor {
            self.delivered_cursor = Some(cursor);
        }
    }

    /// The notice that `dropped` notifications were lost after the last
    /// delivered event; none when nothing is followed.
    fn gap(&self, dropped: u64) -> Option<(String, Map<String, Value>)> {
        self.session.as_ref()?;
        let mut params = Map::new();
        params.insert(
            "after_cursor".to_owned(),
            self.delivered_cursor.map_or(Value::Null, Value::from),
        );
        params.insert("dropped".to_owned(), Value::from(dropped));
        Some((GAP_METHOD.to_owned(), params))
    }
}

/// Selects the protocol surface and shutdown authority of a local socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalSocketPurpose {
    /// Serves application requests and event notifications without host shutdown authority.
    Application,
    /// Serves lifecycle requests and allows a client to request host shutdown.
    Control,
}

/// Configures one local socket with its purpose and shared runtime identity.
///
/// # Examples
///
/// ```
/// let application = ansi::host::LocalSocketConfig::application("instance-1");
/// let control = ansi::host::LocalSocketConfig::control("instance-1");
/// # let _configs = (application, control);
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalSocketConfig {
    purpose: LocalSocketPurpose,
    instance_id: String,
}

impl LocalSocketConfig {
    /// Configures an application endpoint with shutdown disabled.
    pub fn application(instance_id: impl Into<String>) -> Self {
        Self {
            purpose: LocalSocketPurpose::Application,
            instance_id: instance_id.into(),
        }
    }

    /// Configures a client-only lifecycle endpoint with shutdown enabled.
    pub fn control(instance_id: impl Into<String>) -> Self {
        Self {
            purpose: LocalSocketPurpose::Control,
            instance_id: instance_id.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

/// Reports a local client socket setup or lifecycle failure.
///
/// # Examples
///
/// ```
/// # async fn example() {
/// let error = ansi::host::LocalSocketServer::bind(
///     "relative.sock",
///     ansi::host::LocalSocketConfig::application("instance-1"),
///     |_request| Ok::<_, ansi_ipc::ErrorObject>(serde_json::json!({})),
/// )
/// .await
/// .unwrap_err();
/// assert_eq!(error.reason(), "relative_path");
/// # }
/// ```
#[derive(Debug)]
pub struct LocalSocketError {
    reason: &'static str,
    path: PathBuf,
    detail: String,
}

impl LocalSocketError {
    fn new(reason: &'static str, path: &Path, detail: impl Into<String>) -> Self {
        Self {
            reason,
            path: path.to_path_buf(),
            detail: detail.into(),
        }
    }

    /// Returns the stable machine-readable failure class.
    ///
    /// # Examples
    ///
    /// ```
    /// # async fn example() {
    /// let error = ansi::host::LocalSocketServer::bind(
    ///     "relative.sock",
    ///     ansi::host::LocalSocketConfig::application("instance-1"),
    ///     |_request| Ok::<_, ansi_ipc::ErrorObject>(serde_json::json!({})),
    /// )
    /// .await
    /// .unwrap_err();
    /// assert_eq!(error.reason(), "relative_path");
    /// # }
    /// ```
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for LocalSocketError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            reason,
            path,
            detail,
        } = self;
        write!(formatter, "{reason} at '{}': {detail}", path.display())
    }
}

impl std::error::Error for LocalSocketError {}

/// Owns one project-local Unix socket for native client connections.
///
/// The socket accepts the existing `ansi-ipc` client protocol while process
/// ownership remains with the caller. Application endpoints keep `shutdown`
/// disabled; control endpoints report accepted shutdown requests to the host.
///
/// # Examples
///
/// ```no_run
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let path = std::env::temp_dir().join("ansi-example.sock");
/// let server = ansi::host::LocalSocketServer::bind(
///     path,
///     ansi::host::LocalSocketConfig::application("instance-1"),
///     |_request| Ok::<_, ansi_ipc::ErrorObject>(serde_json::json!({})),
/// )
/// .await?;
/// server.shutdown().await?;
/// # Ok(())
/// # }
/// ```
pub struct LocalSocketServer {
    path: PathBuf,
    notifications: broadcast::Sender<(String, Map<String, Value>)>,
    host_shutdown: watch::Sender<bool>,
    shutdown: watch::Sender<bool>,
    task: Option<JoinHandle<Result<(), LocalSocketError>>>,
}

impl LocalSocketServer {
    /// Binds an explicit absolute socket path and starts accepting clients.
    ///
    /// Existing files, symlinks, live sockets, and stale sockets are refused.
    /// The caller must create the parent directory before binding.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let path = std::env::temp_dir().join("ansi-bind-example.sock");
    /// let server = ansi::host::LocalSocketServer::bind(
    ///     path,
    ///     ansi::host::LocalSocketConfig::application("instance-1"),
    ///     |_request| Ok::<_, ansi_ipc::ErrorObject>(serde_json::json!({})),
    /// )
    /// .await?;
    /// server.shutdown().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when the path is relative or occupied, the
    /// listener cannot bind, or owner-only permissions cannot be applied.
    pub async fn bind<H>(
        path: impl AsRef<Path>,
        config: LocalSocketConfig,
        handler: H,
    ) -> Result<Self, LocalSocketError>
    where
        H: Fn(Request) -> Result<Value, ErrorObject> + Send + Sync + 'static,
    {
        let path = path.as_ref().to_path_buf();
        if !path.is_absolute() {
            return Err(LocalSocketError::new(
                "relative_path",
                &path,
                "the local socket path must be absolute",
            ));
        }
        match fs::symlink_metadata(&path) {
            Ok(_metadata) => {
                return Err(LocalSocketError::new(
                    "path_occupied",
                    &path,
                    "the local socket path already exists",
                ));
            }
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    return Err(LocalSocketError::new("inspect", &path, error.to_string()));
                }
            }
        }

        let listener = UnixListener::bind(&path);
        let Ok(listener) = listener else {
            let error = listener.expect_err("the let-else observed a bind error");
            return Err(LocalSocketError::new("bind", &path, error.to_string()));
        };
        let identity = socket_identity(&path);
        let Ok(identity) = identity else {
            let error = identity.expect_err("the let-else observed an identity error");
            return Err(LocalSocketError::new("inspect", &path, error.to_string()));
        };
        let permissions = fs::Permissions::from_mode(0o600);
        let permission_result = fs::set_permissions(&path, permissions);
        let Ok(()) = permission_result else {
            let error = permission_result.expect_err("the let-else observed a permissions error");
            drop(listener);
            let _cleanup = remove_owned_socket(&path, identity);
            return Err(LocalSocketError::new(
                "permissions",
                &path,
                error.to_string(),
            ));
        };

        let handler: Arc<LocalRequestHandler> = Arc::new(handler);
        let (notifications, _notification_receiver) =
            broadcast::channel(LOCAL_NOTIFICATION_CAPACITY);
        let (host_shutdown, _host_shutdown_receiver) = watch::channel(false);
        let (shutdown, shutdown_receiver) = watch::channel(false);
        let task_path = path.clone();
        let task_notifications = notifications.clone();
        let task_host_shutdown = host_shutdown.clone();
        let task = tokio::spawn(async move {
            let result = run_local_listener(
                listener,
                &task_path,
                config,
                handler,
                task_notifications,
                task_host_shutdown,
                shutdown_receiver,
            )
            .await;
            let cleanup = remove_owned_socket(&task_path, identity);
            match (result, cleanup) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(error), Ok(())) => Err(error),
                (Ok(()), Err(error)) => Err(error),
                (Err(error), Err(_cleanup_error)) => Err(error),
            }
        });
        Ok(Self {
            path,
            notifications,
            host_shutdown,
            shutdown,
            task: Some(task),
        })
    }

    /// Subscribes to accepted control requests that should stop the host.
    ///
    /// The value becomes `true` only after the successful control response is
    /// flushed and the connection's write side is closed.
    pub fn host_shutdown(&self) -> watch::Receiver<bool> {
        self.host_shutdown.subscribe()
    }

    /// Reports whether the listener task stopped before explicit shutdown.
    pub fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Broadcasts one committed event to every initialized client.
    ///
    /// Clients recover missed or lagged notifications through `events.list`.
    /// Sending while no client is connected succeeds with a receiver count of
    /// zero.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(server: &ansi::host::LocalSocketServer, event: &ansi_journal::Event) -> Result<(), Box<dyn std::error::Error>> {
    /// let _receivers = server.notify_event(event)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when the event cannot be serialized as a
    /// valid `ansi-ipc` event notification.
    /// Stops the listener and removes only the socket entry that it bound.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # async fn example(server: ansi::host::LocalSocketServer) -> Result<(), ansi::host::LocalSocketError> {
    /// server.shutdown().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when the accept task fails or the owned
    /// socket entry cannot be removed.
    pub async fn shutdown(mut self) -> Result<(), LocalSocketError> {
        let _result = self.shutdown.send(true);
        let Some(task) = self.task.take() else {
            return Ok(());
        };
        match task.await {
            Ok(result) => result,
            Err(error) => Err(LocalSocketError::new("task", &self.path, error.to_string())),
        }
    }

    /// Returns a handle that can push event notifications after the server
    /// itself has been moved elsewhere.
    #[must_use]
    pub fn notifications_handle(&self) -> NotificationHandle {
        NotificationHandle {
            path: self.path.clone(),
            notifications: self.notifications.clone(),
        }
    }

    /// Sends one committed event to every client as an `event` notification.
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when the event cannot be encoded as a
    /// valid notification.
    pub fn notify_event(&self, event: &Event) -> Result<usize, LocalSocketError> {
        NotificationHandle {
            path: self.path.clone(),
            notifications: self.notifications.clone(),
        }
        .notify_event(event)
    }
}

/// Pushes committed events to a socket server's connected clients.
#[derive(Clone)]
pub struct NotificationHandle {
    path: PathBuf,
    notifications: broadcast::Sender<(String, Map<String, Value>)>,
}

impl NotificationHandle {
    /// Sends one committed event to every client as an `event` notification.
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when the event cannot be encoded as a
    /// valid notification.
    pub fn notify_event(&self, event: &Event) -> Result<usize, LocalSocketError> {
        let event = serde_json::to_value(event);
        let Ok(event) = event else {
            let error = event.expect_err("the let-else observed a serialization error");
            return Err(LocalSocketError::new(
                "notification",
                &self.path,
                error.to_string(),
            ));
        };
        let mut params = Map::new();
        params.insert("event".to_owned(), event);
        self.notify("event", params)
    }

    /// Sends one notification with `method` and `params` to every client.
    ///
    /// # Errors
    ///
    /// Returns [`LocalSocketError`] when the notification is not valid ipc-v0.
    pub fn notify(
        &self,
        method: &str,
        params: Map<String, Value>,
    ) -> Result<usize, LocalSocketError> {
        let message = Message::Notification(Notification::new(method, params.clone()));
        let validation = validate_message(&message);
        let Ok(()) = validation else {
            let error = validation.expect_err("the let-else observed an invalid notification");
            return Err(LocalSocketError::new(
                "notification",
                &self.path,
                error.to_string(),
            ));
        };
        match self.notifications.send((method.to_owned(), params)) {
            Ok(receivers) => Ok(receivers),
            Err(_error) => Ok(0),
        }
    }
}

impl fmt::Debug for LocalSocketServer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalSocketServer")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Drop for LocalSocketServer {
    fn drop(&mut self) {
        let _result = self.shutdown.send(true);
    }
}

async fn run_local_listener(
    listener: UnixListener,
    path: &Path,
    config: LocalSocketConfig,
    handler: Arc<LocalRequestHandler>,
    notifications: broadcast::Sender<(String, Map<String, Value>)>,
    host_shutdown: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), LocalSocketError> {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                match changed {
                    Ok(()) => break,
                    Err(_closed) => break,
                }
            }
            accepted = listener.accept() => {
                let accepted = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        return Err(LocalSocketError::new("accept", path, error.to_string()));
                    }
                };
                let (stream, _address) = accepted;
                let config = config.clone();
                let handler = Arc::clone(&handler);
                let notifications = notifications.subscribe();
                let host_shutdown = host_shutdown.clone();
                let shutdown = shutdown.clone();
                connections.spawn(async move {
                    let _result = serve_local_connection(
                        stream,
                        config,
                        handler,
                        notifications,
                        host_shutdown,
                        shutdown,
                    )
                    .await;
                });
            }
            joined = connections.join_next(), if !connections.is_empty() => {
                match joined {
                    Some(Ok(())) => {}
                    Some(Err(_join_error)) => {}
                    None => {}
                }
            }
        }
    }
    connections.abort_all();
    while let Some(joined) = connections.join_next().await {
        match joined {
            Ok(()) => {}
            Err(_join_error) => {}
        }
    }
    Ok(())
}

async fn serve_local_connection(
    stream: UnixStream,
    socket_config: LocalSocketConfig,
    handler: Arc<LocalRequestHandler>,
    mut notifications: broadcast::Receiver<(String, Map<String, Value>)>,
    host_shutdown: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let LocalSocketConfig {
        purpose,
        instance_id,
    } = socket_config;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let runtime = PeerIdentity::new("ansi", env!("CARGO_PKG_VERSION"));
    let mut config = RuntimeConfig::new(runtime);
    config
        .config
        .insert("instance_id".to_owned(), Value::String(instance_id));
    let shutdown_direction = match purpose {
        LocalSocketPurpose::Application => {
            config.supported_roles = vec![Role::Client, Role::Source];
            config.config.insert(
                "client_methods".to_owned(),
                serde_json::json!([
                    "ansi.runtime.serve",
                    "ansi.sessions",
                    "ansi.plugin.lease",
                    "ansi.plugin.release",
                    "ansi.journal.read",
                    "ansi.project.revision",
                    "ansi.project.record",
                    "ansi.events.subscribe"
                ]),
            );
            ShutdownDirection::Disabled
        }
        LocalSocketPurpose::Control => {
            config.supported_roles = vec![Role::Client];
            ShutdownDirection::RemoteSupervisesLocal
        }
    };
    let mut session = Session::runtime(config, shutdown_direction);
    let mut subscription = Subscription::default();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                match changed {
                    Ok(()) => return Ok(()),
                    Err(_closed) => return Ok(()),
                }
            }
            frame = read_local_frame(&mut reader) => {
                let frame = frame.map_err(|error| error.to_string())?;
                let Some(frame) = frame else {
                    return Ok(());
                };
                match frame {
                    Frame::Message(message) => {
                        let requests_host_shutdown = match &message {
                            Message::Request(request) => {
                                session.is_initialized() && request.method == "shutdown"
                            }
                            Message::Notification(_notification) => false,
                            Message::Success(_response) => false,
                            Message::Error(_response) => false,
                        };
                        let actions = session.receive(message);
                        if drive_local_actions(
                            &mut session,
                            &mut writer,
                            purpose,
                            &handler,
                            &mut subscription,
                            actions,
                        )
                        .await?
                        {
                            match purpose {
                                LocalSocketPurpose::Application => {}
                                LocalSocketPurpose::Control => {
                                    if requests_host_shutdown {
                                        writer
                                            .shutdown()
                                            .await
                                            .map_err(|error| error.to_string())?;
                                        drop(writer);
                                        drop(reader);
                                        host_shutdown.send_replace(true);
                                        return Ok(());
                                    }
                                }
                            }
                            return Ok(());
                        }
                    }
                    Frame::Violation(violation) => {
                        let error = ErrorObject::protocol(
                            violation.code,
                            violation.rule,
                            violation.detail,
                        );
                        let message = Message::Error(ErrorResponse::new(
                            violation.request_id,
                            error,
                        ));
                        write_local_message(&mut writer, &message).await?;
                    }
                }
            }
            notification = notifications.recv() => {
                match purpose {
                    LocalSocketPurpose::Application => {}
                    LocalSocketPurpose::Control => continue,
                }
                if !session.is_initialized() {
                    continue;
                }
                let (method, params) = match notification {
                    Ok((method, params)) => {
                        if !subscription.wants(&method, &params) {
                            continue;
                        }
                        subscription.delivered(&method, &params);
                        (method, params)
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        let Some(gap) = subscription.gap(dropped) else {
                            continue;
                        };
                        gap
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                };
                let actions = session.send_notification(&method, params);
                let Ok(actions) = actions else {
                    continue;
                };
                if drive_local_actions(
                    &mut session,
                    &mut writer,
                    purpose,
                    &handler,
                    &mut subscription,
                    actions,
                )
                .await?
                {
                    return Ok(());
                }
            }
        }
    }
}

async fn drive_local_actions(
    session: &mut Session,
    writer: &mut OwnedWriteHalf,
    purpose: LocalSocketPurpose,
    handler: &Arc<LocalRequestHandler>,
    subscription: &mut Subscription,
    actions: Vec<Action>,
) -> Result<bool, String> {
    let mut actions = std::collections::VecDeque::from(actions);
    while let Some(action) = actions.pop_front() {
        match action {
            Action::Send(message) => write_local_message(writer, &message).await?,
            Action::HandleRequest(request) => {
                let request_id = request.id.clone();
                let completed = match purpose {
                    LocalSocketPurpose::Application if request.method == SUBSCRIBE_METHOD => {
                        match subscription.subscribe(&request.params) {
                            Ok(result) => session.complete_request(&request_id, result),
                            Err(error) => session.fail_request(&request_id, error),
                        }
                    }
                    LocalSocketPurpose::Application => {
                        let handler = Arc::clone(handler);
                        let outcome = tokio::task::spawn_blocking(move || handler(request)).await;
                        let outcome = match outcome {
                            Ok(outcome) => outcome,
                            Err(error) => return Err(error.to_string()),
                        };
                        match outcome {
                            Ok(result) => session.complete_request(&request_id, result),
                            Err(error) => session.fail_request(&request_id, error),
                        }
                    }
                    LocalSocketPurpose::Control => session.fail_request(
                        &request_id,
                        ErrorObject::new(METHOD_NOT_FOUND, "Method not found", None),
                    ),
                };
                let completed = match completed {
                    Ok(completed) => completed,
                    Err(error) => session
                        .fail_request(&request_id, ErrorObject::from(error))
                        .map_err(|error| error.to_string())?,
                };
                for action in completed {
                    actions.push_back(action);
                }
            }
            Action::HandleNotification(notification) => {
                return Err(format!(
                    "the local runtime cannot handle notification {:?}",
                    notification.method
                ));
            }
            Action::RequestResolved(request) => {
                return Err(format!(
                    "the local runtime resolved unexpected request {:?}",
                    request.id
                ));
            }
            Action::Violation(error) => return Err(error.to_string()),
            Action::Close { reason: _reason } => return Ok(true),
        }
    }
    Ok(false)
}

async fn write_local_message(writer: &mut OwnedWriteHalf, message: &Message) -> Result<(), String> {
    let mut line = message.to_json().into_bytes();
    line.push(b'\n');
    writer
        .write_all(&line)
        .await
        .map_err(|error| error.to_string())?;
    writer.flush().await.map_err(|error| error.to_string())
}

async fn read_local_frame(reader: &mut BufReader<OwnedReadHalf>) -> io::Result<Option<Frame>> {
    let mut line = Vec::new();
    let mut overlong = false;
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            if line.is_empty() && !overlong {
                return Ok(None);
            }
            return decode_local_frame(line, false);
        }
        let mut newline = None;
        for (index, byte) in buffer.iter().enumerate() {
            if *byte == b'\n' {
                newline = Some(index);
                break;
            }
        }
        let (consumed, data_length, ended) = match newline {
            Some(index) => (index + 1, index, true),
            None => (buffer.len(), buffer.len(), false),
        };
        if !overlong {
            let maximum = MAX_FRAME_BYTES.saturating_add(1);
            let remaining = maximum.saturating_sub(line.len());
            let copy_length = data_length.min(remaining);
            line.extend_from_slice(&buffer[..copy_length]);
            if data_length > copy_length || line.len() > MAX_FRAME_BYTES {
                overlong = true;
            }
        }
        reader.consume(consumed);
        if ended {
            return decode_local_frame(line, true);
        }
    }
}

fn decode_local_frame(mut line: Vec<u8>, terminated: bool) -> io::Result<Option<Frame>> {
    if terminated {
        line.push(b'\n');
    }
    let mut reader = FrameReader::with_max_frame_bytes(line.as_slice(), MAX_FRAME_BYTES);
    reader.read_frame()
}

fn socket_identity(path: &Path) -> io::Result<SocketIdentity> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn remove_owned_socket(path: &Path, identity: SocketIdentity) -> Result<(), LocalSocketError> {
    let metadata = fs::symlink_metadata(path);
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(LocalSocketError::new("cleanup", path, error.to_string()));
        }
    };
    let current = SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    if !metadata.file_type().is_socket() || current != identity {
        return Ok(());
    }
    fs::remove_file(path).map_err(|error| LocalSocketError::new("cleanup", path, error.to_string()))
}

/// Classifies a failure while handing an agent result to Dispatch.
///
/// # Examples
///
/// ```
/// let kind = ansi::host::CompletionHandoffErrorKind::MalformedUsage;
/// assert_eq!(kind.reason(), "malformed_usage");
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompletionHandoffErrorKind {
    /// A platform-sized request position does not fit Dispatch's durable type.
    ControlPositionOverflow,
    /// Agent telemetry carries a non-object usage value.
    MalformedUsage,
}

impl CompletionHandoffErrorKind {
    /// Returns a stable machine-readable reason.
    pub fn reason(self) -> &'static str {
        match self {
            CompletionHandoffErrorKind::ControlPositionOverflow => "control_position_overflow",
            CompletionHandoffErrorKind::MalformedUsage => "malformed_usage",
        }
    }
}

/// Reports why an agent result cannot become a Dispatch completion.
///
/// # Examples
///
/// ```
/// # fn inspect(error: &ansi::host::CompletionHandoffError) {
/// assert!(!error.detail().is_empty());
/// let _kind = error.kind();
/// # }
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionHandoffError {
    kind: CompletionHandoffErrorKind,
    detail: String,
}

impl CompletionHandoffError {
    fn new(kind: CompletionHandoffErrorKind, detail: impl Into<String>) -> Self {
        CompletionHandoffError {
            kind,
            detail: detail.into(),
        }
    }

    /// Returns the stable failure class.
    pub fn kind(&self) -> CompletionHandoffErrorKind {
        self.kind
    }

    /// Returns the stable machine-readable reason.
    pub fn reason(&self) -> &'static str {
        self.kind.reason()
    }

    /// Returns the human-readable failure detail.
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for CompletionHandoffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.reason(), self.detail)
    }
}

impl std::error::Error for CompletionHandoffError {}

/// Converts one successful agent result into a typed Dispatch completion.
///
/// # Examples
///
/// ```
/// let result = ansi_agent::AgentRunResult {
///     final_answer: "done".to_owned(),
///     ..ansi_agent::AgentRunResult::default()
/// };
/// let completion = ansi::host::attempt_completion("2026-08-12T10:00:01Z", &result)?;
/// assert_eq!(completion.metadata()["final_answer"], "done");
/// # Ok::<(), ansi::host::CompletionHandoffError>(())
/// ```
///
/// # Errors
///
/// Returns [`CompletionHandoffError`] when usage telemetry is not an object, a
/// control position does not fit Dispatch's durable `u64`, or the result
/// contains a content-promotion proposal that Dispatch cannot commit atomically.
pub fn attempt_completion(
    finished_at: impl Into<String>,
    result: &AgentRunResult,
) -> Result<AttemptCompletion, CompletionHandoffError> {
    let mut metadata = Map::new();
    metadata.insert(
        "final_answer".to_owned(),
        Value::String(result.final_answer.clone()),
    );
    if let Some(final_object_id) = &result.final_object_id {
        metadata.insert(
            "final_object_id".to_owned(),
            Value::String(final_object_id.clone()),
        );
    }
    if let Some(stop_reason) = result.stop_reason {
        let stop_reason = match stop_reason {
            RunStopReason::Finished => "finished",
            RunStopReason::ToolStop => "tool_stop",
            RunStopReason::MaxModelCalls => "max_model_calls",
        };
        metadata.insert(
            "stop_reason".to_owned(),
            Value::String(stop_reason.to_owned()),
        );
    }
    if let Some(usage) = result.telemetry.get("usage") {
        let Value::Object(usage) = usage else {
            return Err(CompletionHandoffError::new(
                CompletionHandoffErrorKind::MalformedUsage,
                "telemetry.usage must be a JSON object",
            ));
        };
        metadata.insert("usage".to_owned(), Value::Object(usage.clone()));
    }

    let mut controls = Vec::new();
    for proposal in &result.proposals {
        match proposal {
            AgentProposal::Publish {
                handle,
                event_type,
                payload,
                at,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::publish(
                    handle,
                    event_type,
                    payload.clone(),
                    at.clone(),
                    position,
                ));
            }
            AgentProposal::Wait {
                handle,
                event_type,
                fields,
                deadline,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::wait(
                    handle,
                    event_type,
                    fields.clone(),
                    deadline.clone(),
                    position,
                ));
            }
            AgentProposal::Cancel {
                handle,
                reason,
                source_agent_id,
                source_session_id,
                position,
            } => {
                let position = completion_position(*position)?;
                controls.push(AttemptControl::cancel(
                    handle,
                    reason.clone(),
                    source_agent_id,
                    source_session_id,
                    position,
                ));
            }
        }
    }

    Ok(AttemptCompletion::new(
        finished_at,
        AttemptCompletionDisposition::Succeeded,
        metadata,
        controls,
    ))
}

fn completion_position(position: usize) -> Result<u64, CompletionHandoffError> {
    u64::try_from(position).map_err(|_error| {
        CompletionHandoffError::new(
            CompletionHandoffErrorKind::ControlPositionOverflow,
            format!("control position {position} does not fit u64"),
        )
    })
}

/// Converts a verified authored project into deterministic runtime routes.
///
/// Disabled agents are omitted. The manifest's slug order becomes the stable
/// route order, and authored accepted event types retain exact-match semantics.
///
/// # Examples
///
/// ```
/// # fn convert(
/// #     manifest: &ansi_manifest::ProjectManifest,
/// # ) -> Result<(), ansi_manifest::ManifestError> {
/// let routes = ansi::host::routes_from_project(manifest)?;
/// assert!(routes.iter().all(|route| !route.agent_id().is_empty()));
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns [`ansi_manifest::ManifestError`] when the manifest body does not
/// match its canonical project revision or violates its schema contract.
pub fn routes_from_project(
    manifest: &ansi_manifest::ProjectManifest,
) -> Result<Vec<ansi_dispatch::Route>, ansi_manifest::ManifestError> {
    ansi_manifest::verify_project_manifest(manifest)?;
    let mut routes = Vec::new();
    for spec in manifest.agents.values() {
        if !spec.enabled {
            continue;
        }
        let mut accepts = Vec::new();
        for event_type in &spec.accepts {
            accepts.push(ansi_dispatch::EventPattern::exact(event_type));
        }
        let session = if spec.session == "shared" {
            ansi_dispatch::SessionRule::Shared
        } else if spec.session == "per-event" {
            ansi_dispatch::SessionRule::PerEvent
        } else {
            ansi_dispatch::SessionRule::Template(spec.session.clone())
        };
        routes.push(ansi_dispatch::Route::new(
            &spec.slug,
            accepts,
            session,
            spec.locks.clone(),
            Some(manifest.id.to_string()),
        ));
    }
    Ok(routes)
}
