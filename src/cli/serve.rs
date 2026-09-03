//! Runs the runtime as a foreground server and reports on or stops one.
//!
//! `ansi serve` owns the runtime lease for one state directory, starts the
//! runtime actor with the workspace's declared agents, and answers ipc-v0
//! clients on two Unix sockets: the application socket for events and
//! status, and the control socket for health and shutdown. `ansi status` and
//! `ansi stop` are clients of the control socket.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi_ipc::{
    Action, ErrorObject, INVALID_PARAMS, InitializeParams, MAX_FRAME_BYTES, METHOD_NOT_FOUND,
    Message, PROTOCOL_VERSION, PeerIdentity, Request, RequestId, Retryability, Role, SERVER_ERROR,
    Session, ShutdownDirection,
};
use ansi_journal::DraftEvent;
use clap::Args;
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use crate::host::runtime_services::{
    RuntimeLease, RuntimeLifecycleErrorKind, RuntimeMetadata, RuntimeOwnerMode, RuntimePaths,
    RuntimePhase,
};
use crate::host::{
    ActiveProjectStatus, LocalSocketConfig, LocalSocketServer, Project, ProjectRevision, Runtime,
    RuntimeStatus, check_project_models,
};

use super::args::SharedArgs;
use super::inspect::{canonical_workspace, database_path};
use super::{CliError, session_backend_error, usage_error};

/// `ansi serve` takes no options of its own yet.
#[derive(Debug, Args)]
pub(super) struct ServeArgs {}

/// What the runtime is doing according to its state directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum DaemonStatus {
    Running,
    Stopping,
    Stopped,
    Degraded,
    Stale,
}

impl DaemonStatus {
    const fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Degraded => "degraded",
            Self::Stale => "stale",
        }
    }
}

#[derive(Debug, Serialize)]
struct StatusReport {
    status: DaemonStatus,
    state_dir: PathBuf,
    pid: Option<u32>,
    instance_id: Option<String>,
    project_root: Option<PathBuf>,
    started_at_ms: Option<i64>,
    detail: Option<String>,
    project: Option<ActiveProjectStatus>,
    runtime: Option<RuntimeStatus>,
}

impl StatusReport {
    fn bare(status: DaemonStatus, paths: &RuntimePaths, detail: Option<String>) -> Self {
        Self {
            status,
            state_dir: paths.state_dir().to_path_buf(),
            pid: None,
            instance_id: None,
            project_root: None,
            started_at_ms: None,
            detail,
            project: None,
            runtime: None,
        }
    }

    fn from_metadata(
        status: DaemonStatus,
        paths: &RuntimePaths,
        metadata: RuntimeMetadata,
        detail: Option<String>,
    ) -> Self {
        Self {
            status,
            state_dir: paths.state_dir().to_path_buf(),
            pid: Some(metadata.pid),
            instance_id: Some(metadata.instance_id),
            project_root: Some(metadata.project_root),
            started_at_ms: Some(metadata.started_at_ms),
            detail,
            project: None,
            runtime: None,
        }
    }
}

pub(super) fn run_serve(_args: ServeArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = canonical_workspace(shared.workspace.as_deref())?;
    let paths = runtime_paths(shared.session_store)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Io {
            message: format!("cannot start the server runtime: {error}"),
        })?;
    runtime.block_on(serve(workspace, paths))
}

pub(super) fn run_status(shared: SharedArgs, json: bool) -> Result<u8, CliError> {
    let paths = runtime_paths(shared.session_store)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Io {
            message: format!("cannot start the status runtime: {error}"),
        })?;
    let mut report = runtime.block_on(probe_runtime(&paths));
    if report.status == DaemonStatus::Running {
        let query = runtime.block_on(async {
            let instance_id = report
                .instance_id
                .as_deref()
                .ok_or_else(|| "running metadata has no instance id".to_owned())?;
            let mut client = ControlClient::connect(paths.socket()).await?;
            client.verify_instance(instance_id)?;
            let project = client.active_project().await?;
            let status = client.runtime_status().await?;
            Ok::<_, String>((project, status))
        });
        match query {
            Ok((project, status)) => {
                report.project = Some(project);
                report.runtime = Some(status);
            }
            Err(error) => {
                report.status = DaemonStatus::Degraded;
                report.detail = Some(error);
            }
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string(&report).map_err(|error| CliError::Io {
                message: error.to_string(),
            })?
        );
    } else {
        print_status(&report)?;
    }
    Ok(if report.status == DaemonStatus::Running {
        0
    } else {
        1
    })
}

pub(super) fn run_stop(shared: SharedArgs) -> Result<u8, CliError> {
    let paths = runtime_paths(shared.session_store)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| CliError::Io {
            message: format!("cannot start the stop runtime: {error}"),
        })?;
    runtime.block_on(stop(&paths))
}

fn runtime_paths(explicit: Option<PathBuf>) -> Result<RuntimePaths, CliError> {
    let database = database_path(explicit)?;
    let state_dir = database.parent().unwrap_or_else(|| Path::new("."));
    Ok(RuntimePaths::new(state_dir))
}

fn print_status(report: &StatusReport) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Runtime: {}", report.status.name())?;
    if let Some(pid) = report.pid {
        writeln!(stdout, "PID: {pid}")?;
    }
    if let Some(project_root) = &report.project_root {
        writeln!(stdout, "Workspace: {}", project_root.display())?;
    }
    if let Some(project) = &report.project {
        writeln!(stdout, "Revision: {}", project.revision_id)?;
        for agent in &project.agents {
            writeln!(stdout, "  {}  {}", agent.slug, agent.description)?;
        }
    }
    if let Some(runtime) = &report.runtime {
        writeln!(
            stdout,
            "Agents running: {} of {}",
            runtime.active_agents, runtime.agent_capacity
        )?;
        for (status, count) in &runtime.queue {
            writeln!(stdout, "  queue {status}: {count}")?;
        }
    }
    if let Some(detail) = &report.detail {
        writeln!(stdout, "Detail: {detail}")?;
    }
    if report.status == DaemonStatus::Stopped {
        writeln!(stdout, "Next: ansi serve")?;
    }
    Ok(())
}

/// Owns the runtime for one state directory until a signal or `ansi stop`.
async fn serve(workspace: PathBuf, paths: RuntimePaths) -> Result<u8, CliError> {
    fs::create_dir_all(paths.state_dir())?;
    let lease = match RuntimeLease::acquire(paths.clone()) {
        Ok(lease) => lease,
        Err(error) if error.kind() == RuntimeLifecycleErrorKind::LeaseHeld => {
            let report = probe_runtime(&paths).await;
            return match report.pid {
                Some(pid) if report.status == DaemonStatus::Running => {
                    println!("Runtime is already running.\nPID: {pid}");
                    Ok(0)
                }
                _other => Err(session_backend_error(report.detail.unwrap_or_else(|| {
                    format!("the runtime is {}", report.status.name())
                }))),
            };
        }
        Err(error) => return Err(session_backend_error(error)),
    };
    lease
        .reconcile_stale_sockets()
        .map_err(session_backend_error)?;
    let project = Project::open(&workspace).map_err(session_backend_error)?;
    let revision = project.revision().map_err(session_backend_error)?;
    revision
        .write(paths.active_project())
        .map_err(session_backend_error)?;
    match check_project_models(&revision).await {
        Ok(warnings) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
        }
        Err(error) => eprintln!("warning: {error}"),
    }
    let runtime =
        Runtime::start(paths.dispatch(), revision.clone()).map_err(session_backend_error)?;
    let state = Arc::new(ApplicationState {
        workspace: workspace.clone(),
        active_project: paths.active_project().to_path_buf(),
        revision: Mutex::new(revision),
        runtime,
    });
    let instance_id = uuid::Uuid::new_v4().to_string();
    let handler_state = Arc::clone(&state);
    let application = LocalSocketServer::bind(
        paths.socket(),
        LocalSocketConfig::application(&instance_id),
        move |request| handler_state.handle(request),
    )
    .await
    .map_err(session_backend_error)?;
    let control = match LocalSocketServer::bind(
        paths.control_socket(),
        LocalSocketConfig::control(&instance_id),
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
            return Err(session_backend_error(error));
        }
    };
    let started_at_ms = now_ms()?;
    let mut metadata = RuntimeMetadata::new(
        &instance_id,
        std::process::id(),
        RuntimeOwnerMode::Foreground,
        RuntimePhase::Running,
        &workspace,
        &paths,
        started_at_ms,
    );
    lease
        .write_metadata(&metadata)
        .map_err(session_backend_error)?;
    println!(
        "Runtime is running.\nPID: {}\nPress Ctrl-C to stop.",
        metadata.pid
    );
    io::stdout().flush()?;
    let mut host_shutdown = control.host_shutdown();
    let wait = wait_for_shutdown(&application, &control, &mut host_shutdown).await;
    metadata.phase = RuntimePhase::Stopping;
    let metadata_result = lease.write_metadata(&metadata);
    let control_result = control.shutdown().await;
    let application_result = application.shutdown().await;
    let runtime_result = state.runtime.shutdown();
    let remove_result = lease.remove_metadata(&instance_id);
    drop(lease);
    wait.map_err(session_backend_error)?;
    metadata_result.map_err(session_backend_error)?;
    control_result.map_err(session_backend_error)?;
    application_result.map_err(session_backend_error)?;
    runtime_result.map_err(session_backend_error)?;
    remove_result.map_err(session_backend_error)?;
    println!("Runtime stopped.");
    Ok(0)
}

async fn wait_for_shutdown(
    application: &LocalSocketServer,
    control: &LocalSocketServer,
    host_shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|error| error.to_string())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|error| error.to_string())?;
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(|error| error.to_string())?;
    let mut listener_check = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            changed = host_shutdown.changed() => {
                changed.map_err(|error| error.to_string())?;
                if *host_shutdown.borrow() {
                    return Ok(());
                }
            }
            _signal = terminate.recv() => return Ok(()),
            _signal = interrupt.recv() => return Ok(()),
            _signal = hangup.recv() => return Ok(()),
            _instant = listener_check.tick() => {
                if application.is_finished() || control.is_finished() {
                    return Err("a lifecycle socket listener stopped unexpectedly".to_owned());
                }
            }
        }
    }
}

/// What the application socket serves: the agents, a reload, ingress, and status.
struct ApplicationState {
    workspace: PathBuf,
    active_project: PathBuf,
    revision: Mutex<ProjectRevision>,
    runtime: Runtime,
}

impl ApplicationState {
    fn handle(&self, request: Request) -> Result<Value, ErrorObject> {
        match request.method.as_str() {
            "agents.list" => self.without_parameters(&request, Self::active_project),
            "project.reload" => self.without_parameters(&request, Self::reload),
            "events.publish" => self.publish(request.params),
            "runtime.status" => self.runtime_status(),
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

    fn active_project(&self) -> Result<Value, ErrorObject> {
        let revision = self.revision.lock().map_err(|_poisoned| {
            application_error(
                "project_state_poisoned",
                "the active project state is unavailable",
            )
        })?;
        serde_json::to_value(revision.status())
            .map_err(|error| application_error("project_status_encoding_failed", error))
    }

    fn reload(&self) -> Result<Value, ErrorObject> {
        let project = Project::open(&self.workspace)
            .map_err(|error| application_error("project_reload_rejected", error))?;
        let replacement = project
            .revision()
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

    fn publish(&self, params: Map<String, Value>) -> Result<Value, ErrorObject> {
        let _revision = self.revision.lock().map_err(|_poisoned| {
            application_error(
                "project_runtime_unavailable",
                "the active project revision is unavailable",
            )
        })?;
        let event_type = params
            .get("type")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| invalid_parameter("type"))?;
        let payload = params
            .get("payload")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_parameter("payload"))?
            .clone();
        let optional = |field: &str| -> Result<Option<String>, ErrorObject> {
            match params.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
                Some(_other) => Err(invalid_parameter(field)),
            }
        };
        let result = self
            .runtime
            .ingest(DraftEvent {
                event_type: event_type.to_owned(),
                source: "ansi:ipc".to_owned(),
                payload,
                idempotency_key: optional("idempotency_key")?,
                caused_by: optional("caused_by")?,
                session_id: optional("session_id")?,
                run_id: optional("run_id")?,
                turn_id: optional("turn_id")?,
            })
            .map_err(|error| application_error("ingress_rejected", error))?;
        serde_json::to_value(result)
            .map_err(|error| application_error("ingress_encoding_failed", error))
    }

    fn runtime_status(&self) -> Result<Value, ErrorObject> {
        let status = self
            .runtime
            .status()
            .map_err(|error| application_error("dispatch_status_unavailable", error))?;
        serde_json::to_value(status)
            .map_err(|error| application_error("dispatch_status_encoding_failed", error))
    }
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

async fn probe_runtime(paths: &RuntimePaths) -> StatusReport {
    match fs::symlink_metadata(paths.state_dir()) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_other) => {
            return StatusReport::bare(
                DaemonStatus::Stale,
                paths,
                Some("the runtime state path is not a directory".to_owned()),
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return StatusReport::bare(DaemonStatus::Stopped, paths, None);
        }
        Err(error) => {
            return StatusReport::bare(DaemonStatus::Degraded, paths, Some(error.to_string()));
        }
    }
    let held = match lease_is_held(paths) {
        Ok(held) => held,
        Err(error) => return StatusReport::bare(DaemonStatus::Degraded, paths, Some(error)),
    };
    if !held {
        let has_artifacts = [paths.metadata(), paths.socket(), paths.control_socket()]
            .into_iter()
            .any(|path| fs::symlink_metadata(path).is_ok());
        let status = if has_artifacts {
            DaemonStatus::Stale
        } else {
            DaemonStatus::Stopped
        };
        return StatusReport::bare(status, paths, None);
    }
    let metadata = match RuntimeMetadata::read(paths) {
        Ok(Some(metadata)) => metadata,
        Ok(None) => {
            return StatusReport::bare(
                DaemonStatus::Degraded,
                paths,
                Some("the runtime lease is held without owner metadata".to_owned()),
            );
        }
        Err(error) => {
            return StatusReport::bare(DaemonStatus::Degraded, paths, Some(error.to_string()));
        }
    };
    if metadata.phase == RuntimePhase::Stopping {
        return StatusReport::from_metadata(DaemonStatus::Stopping, paths, metadata, None);
    }
    let health = tokio::time::timeout(
        Duration::from_secs(1),
        control_health(paths.control_socket(), &metadata.instance_id),
    )
    .await;
    match health {
        Ok(Ok(())) => StatusReport::from_metadata(DaemonStatus::Running, paths, metadata, None),
        Ok(Err(error)) => {
            StatusReport::from_metadata(DaemonStatus::Degraded, paths, metadata, Some(error))
        }
        Err(_elapsed) => StatusReport::from_metadata(
            DaemonStatus::Degraded,
            paths,
            metadata,
            Some("the control endpoint did not answer in time".to_owned()),
        ),
    }
}

pub(super) fn lease_is_held(paths: &RuntimePaths) -> Result<bool, String> {
    match fs::symlink_metadata(paths.lock()) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_other) => {
            return Err(format!(
                "the runtime lease path is not a regular file: {}",
                paths.lock().display()
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "cannot inspect '{}': {error}",
                paths.lock().display()
            ));
        }
    }
    let descriptor = open(
        paths.lock(),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|error| format!("cannot open '{}': {error}", paths.lock().display()))?;
    let file = File::from(descriptor);
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(false),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(true),
        Err(error) => Err(format!(
            "cannot inspect '{}': {error}",
            paths.lock().display()
        )),
    }
}

async fn stop(paths: &RuntimePaths) -> Result<u8, CliError> {
    let report = probe_runtime(paths).await;
    match report.status {
        DaemonStatus::Stopped => {
            println!("Runtime is stopped.");
            Ok(0)
        }
        DaemonStatus::Stale => {
            clean_stale_runtime(paths.clone()).map_err(session_backend_error)?;
            println!("Runtime is stopped.");
            Ok(0)
        }
        DaemonStatus::Running => {
            let instance_id = report
                .instance_id
                .as_deref()
                .ok_or_else(|| usage_error("running metadata has no instance id"))?;
            let mut client = ControlClient::connect(paths.control_socket())
                .await
                .map_err(session_backend_error)?;
            client
                .verify_instance(instance_id)
                .map_err(session_backend_error)?;
            client.shutdown().await.map_err(session_backend_error)?;
            wait_until_stopped(paths)
                .await
                .map_err(session_backend_error)?;
            println!("Runtime is stopped.");
            Ok(0)
        }
        DaemonStatus::Stopping => {
            wait_until_stopped(paths)
                .await
                .map_err(session_backend_error)?;
            println!("Runtime is stopped.");
            Ok(0)
        }
        DaemonStatus::Degraded => Err(session_backend_error(
            report
                .detail
                .unwrap_or_else(|| "the runtime is degraded".to_owned()),
        )),
    }
}

fn clean_stale_runtime(paths: RuntimePaths) -> Result<(), String> {
    if !paths.state_dir().exists() {
        return Ok(());
    }
    let lease = RuntimeLease::acquire(paths.clone()).map_err(|error| error.to_string())?;
    lease
        .reconcile_stale_sockets()
        .map_err(|error| error.to_string())?;
    match RuntimeMetadata::read(&paths) {
        Ok(Some(metadata)) => {
            lease
                .remove_metadata(&metadata.instance_id)
                .map_err(|error| error.to_string())?;
        }
        Ok(None) => {}
        Err(_error) => {
            lease
                .remove_stale_metadata()
                .map_err(|cleanup| cleanup.to_string())?;
        }
    }
    Ok(())
}

async fn wait_until_stopped(paths: &RuntimePaths) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if !lease_is_held(paths)? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the runtime did not release its lease in time".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn control_health(path: &Path, instance_id: &str) -> Result<(), String> {
    let mut client = ControlClient::connect(path).await?;
    client.verify_instance(instance_id)?;
    client.ping().await
}

/// An ipc-v0 client for the server's sockets.
struct ControlClient {
    session: Session,
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl ControlClient {
    async fn connect(path: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|error| format!("cannot connect to '{}': {error}", path.display()))?;
        let (reader, writer) = stream.into_split();
        let parameters = InitializeParams {
            protocol_versions: vec![PROTOCOL_VERSION],
            peer: PeerIdentity::new("ansi", env!("CARGO_PKG_VERSION")),
            roles: vec![Role::Client],
            event_types: None,
            methods: None,
            heartbeat_seconds: Some(10.0),
            max_in_flight: Some(8),
        };
        let mut client = Self {
            session: Session::peer(parameters, ShutdownDirection::LocalSupervisesRemote),
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
        };
        let actions = client
            .session
            .initialize(RequestId::from("initialize"))
            .map_err(|error| error.to_string())?;
        client.resolve(actions).await?;
        Ok(client)
    }

    fn verify_instance(&self, expected: &str) -> Result<(), String> {
        let result = self
            .session
            .initialization_result()
            .ok_or_else(|| "the endpoint did not initialize".to_owned())?;
        let actual = result.config.get("instance_id").and_then(Value::as_str);
        if actual != Some(expected) {
            return Err("the endpoint belongs to a different runtime instance".to_owned());
        }
        Ok(())
    }

    async fn ping(&mut self) -> Result<(), String> {
        let actions = self.request("ping", Map::new())?;
        self.resolve(actions).await.map(|_result| ())
    }

    async fn active_project(&mut self) -> Result<ActiveProjectStatus, String> {
        let actions = self.request("agents.list", Map::new())?;
        let response = self.resolve(actions).await?;
        serde_json::from_value(response)
            .map_err(|error| format!("the runtime returned an invalid agent list: {error}"))
    }

    async fn runtime_status(&mut self) -> Result<RuntimeStatus, String> {
        let actions = self.request("runtime.status", Map::new())?;
        let response = self.resolve(actions).await?;
        serde_json::from_value(response)
            .map_err(|error| format!("the runtime returned an invalid status: {error}"))
    }

    async fn shutdown(&mut self) -> Result<(), String> {
        let mut parameters = Map::new();
        parameters.insert("reason".to_owned(), Value::String("ansi stop".to_owned()));
        let actions = self.request("shutdown", parameters)?;
        match self.resolve(actions).await {
            Ok(_result) => Ok(()),
            Err(error) if error == "the endpoint closed before answering" => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn request(
        &mut self,
        method: &str,
        parameters: Map<String, Value>,
    ) -> Result<Vec<Action>, String> {
        let id = RequestId::from(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.session
            .send_request(id, method, parameters)
            .map_err(|error| error.to_string())
    }

    async fn resolve(&mut self, actions: Vec<Action>) -> Result<Value, String> {
        let mut actions = std::collections::VecDeque::from(actions);
        loop {
            while let Some(action) = actions.pop_front() {
                match action {
                    Action::Send(message) => self.write_message(&message).await?,
                    Action::RequestResolved(resolved) => {
                        return resolved.outcome.map_err(|error| {
                            format!("request failed ({}): {}", error.code, error.message)
                        });
                    }
                    Action::Violation(error) => return Err(error.to_string()),
                    Action::Close { reason } => {
                        return Err(reason.unwrap_or_else(|| "the endpoint closed".to_owned()));
                    }
                    Action::HandleRequest(request) => {
                        return Err(format!("unexpected request {:?}", request.method));
                    }
                    Action::HandleNotification(notification) => {
                        return Err(format!("unexpected notification {:?}", notification.method));
                    }
                }
            }
            let message = self.read_message().await?;
            for action in self.session.receive(message) {
                actions.push_back(action);
            }
        }
    }

    async fn write_message(&mut self, message: &Message) -> Result<(), String> {
        self.writer
            .write_all(message.to_json().as_bytes())
            .await
            .map_err(|error| error.to_string())?;
        self.writer
            .write_all(b"\n")
            .await
            .map_err(|error| error.to_string())?;
        self.writer.flush().await.map_err(|error| error.to_string())
    }

    async fn read_message(&mut self) -> Result<Message, String> {
        let mut line = Vec::new();
        loop {
            let buffer = self
                .reader
                .fill_buf()
                .await
                .map_err(|error| error.to_string())?;
            if buffer.is_empty() {
                return Err("the endpoint closed before answering".to_owned());
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let data_length = newline.unwrap_or(buffer.len());
            let remaining = MAX_FRAME_BYTES.saturating_sub(line.len());
            if data_length > remaining {
                return Err("the endpoint sent an oversized frame".to_owned());
            }
            line.extend_from_slice(&buffer[..data_length]);
            let consumed = newline.map_or(buffer.len(), |index| index + 1);
            self.reader.consume(consumed);
            if newline.is_some() {
                break;
            }
        }
        let line = std::str::from_utf8(&line).map_err(|error| error.to_string())?;
        Message::parse_str(line).map_err(|error| error.to_string())
    }
}

fn now_ms() -> Result<i64, CliError> {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    i64::try_from(duration.as_millis()).map_err(|error| CliError::Io {
        message: error.to_string(),
    })
}
