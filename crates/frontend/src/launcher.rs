//! Daemon lifecycle management for a state directory's runtime: lease probing,
//! socket discovery, detached startup, health checks, graceful shutdown, and
//! stale artifact cleanup.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::{Deserialize, Serialize};

use crate::RuntimeHealth;
use crate::runtime_services::{
    FailedStart, GoBack, ReleaseList, ReleaseStore, RuntimeLease, RuntimeMetadata, RuntimePaths,
    RuntimePhase, kept_release, record_failed_start, release_digest_at, release_to_serve,
};
use crate::{ActiveProjectStatus, RootClient, RuntimeStatus};

/// How long a client waits for a runtime it just started to answer.
const RUNTIME_START_TIMEOUT: Duration = Duration::from_secs(15);
/// How often startup readiness is polled.
const RUNTIME_START_POLL: Duration = Duration::from_millis(25);
/// How long status probing waits for the runtime's `status` file to answer.
const HEALTH_TIMEOUT: Duration = Duration::from_secs(1);
/// How long project reload waits for the runtime's `ctl` file to answer.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(15);
/// How long graceful stop waits for the runtime to release its lease.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// How often lease release is checked during stop.
const STOP_POLL: Duration = Duration::from_millis(50);
const DRAIN_POLL: Duration = Duration::from_millis(100);
/// How long a drain outlasts the wait for it, so that no turn starts between
/// the last look at the runtime and its stop.
const DRAIN_MARGIN: Duration = Duration::from_secs(60);
/// What the runtime is doing according to its state directory.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonStatus {
    /// Lease is held and the control endpoint answered for the recorded instance.
    Running,
    /// Owner metadata marks the runtime as shutting down.
    Stopping,
    /// No lease is held and no stale runtime artifacts remain.
    Stopped,
    /// Lease, endpoint, or live runtime health indicates a failure.
    Degraded,
    /// No lease is held, but leftover metadata or socket artifacts exist.
    Stale,
}

impl DaemonStatus {
    /// Returns the human-readable status name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Degraded => "degraded",
            Self::Stale => "stale",
        }
    }
}

/// Structured status snapshot of one runtime state directory.
#[derive(Debug, Serialize)]
pub struct StatusReport {
    /// Coarse lifecycle state of the runtime.
    pub status: DaemonStatus,
    /// State directory inspected.
    pub state_dir: PathBuf,
    /// Owner process ID when recorded.
    pub pid: Option<u32>,
    /// Owner instance ID when recorded.
    pub instance_id: Option<String>,
    /// ansi version of the runtime that owns the state directory, when recorded.
    pub ansi_version: Option<String>,
    /// Served workspace root when recorded.
    pub project_root: Option<PathBuf>,
    /// Control socket path when recorded.
    pub socket: Option<PathBuf>,
    /// Startup timestamp in epoch milliseconds when recorded.
    pub started_at_ms: Option<i64>,
    /// Diagnostic detail when degraded or stale.
    pub detail: Option<String>,
    /// Active project revision status when live-queried.
    pub project: Option<ActiveProjectStatus>,
    /// Live actor queue and capacity status when live-queried.
    pub runtime: Option<RuntimeStatus>,
    /// Maintenance health remains available when durable counters cannot be read.
    pub health: Option<RuntimeHealth>,
    /// Preserves the counter-read failure without replacing maintenance diagnostics.
    pub runtime_error: Option<String>,
    /// The permanent release and the previous release of the store, when a
    /// durable runtime has served it.
    pub releases: Option<ReleaseList>,
    /// Why the permanent release cannot serve the store in the place of the
    /// release on trial. Looked at only when no runtime runs, and a release
    /// is on trial or failed its trial.
    pub go_back_refusal: Option<String>,
}

#[derive(Deserialize)]
struct RunningStatus {
    project: ActiveProjectStatus,
    runtime: Option<RuntimeStatus>,
    health: RuntimeHealth,
    runtime_error: Option<String>,
}

impl StatusReport {
    fn bare(status: DaemonStatus, paths: &RuntimePaths, detail: Option<String>) -> Self {
        Self {
            status,
            state_dir: paths.state_dir().to_path_buf(),
            pid: None,
            instance_id: None,
            ansi_version: None,
            project_root: None,
            socket: None,
            started_at_ms: None,
            detail,
            project: None,
            runtime: None,
            health: None,
            runtime_error: None,
            releases: ReleaseList::read(paths).ok().flatten(),
            go_back_refusal: None,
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
            ansi_version: Some(metadata.ansi_version),
            project_root: Some(metadata.project_root),
            socket: Some(metadata.socket),
            started_at_ms: Some(metadata.started_at_ms),
            detail,
            project: None,
            runtime: None,
            health: None,
            runtime_error: None,
            releases: ReleaseList::read(paths).ok().flatten(),
            go_back_refusal: None,
        }
    }

    fn set_runtime(&mut self, status: RunningStatus) {
        let RunningStatus {
            project,
            runtime,
            health,
            runtime_error,
        } = status;
        if let Some(error) = health.error.as_ref().or(runtime_error.as_ref()) {
            self.status = DaemonStatus::Degraded;
            self.detail = Some(error.clone());
        }
        self.project = Some(project);
        self.runtime = runtime;
        self.health = Some(health);
        self.runtime_error = runtime_error;
    }
}

/// Reports whether another process currently holds the exclusive runtime lease.
///
/// # Errors
///
/// Returns an error when the lease path is not a regular file or cannot be probed.
pub fn lease_is_held(paths: &RuntimePaths) -> Result<bool, String> {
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
    match flock(&file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => Ok(false),
        Err(rustix::io::Errno::WOULDBLOCK) => Ok(true),
        Err(error) => Err(format!(
            "cannot inspect '{}': {error}",
            paths.lock().display()
        )),
    }
}

/// Returns the control socket of an already-running runtime serving `database`, if any.
///
/// # Errors
///
/// Returns an error when runtime paths/metadata cannot be read or when the running
/// runtime predates VM-only execution.
pub fn served_socket(database: &Path) -> Result<Option<PathBuf>, String> {
    let paths = RuntimePaths::for_database(database).map_err(|error| error.to_string())?;
    let held = lease_is_held(&paths)?;
    if !held {
        return Ok(None);
    }
    let metadata = RuntimeMetadata::read(&paths).map_err(|error| error.to_string())?;
    if metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.vm_execution)
    {
        return Err(
            "the running runtime predates VM-only execution; run ansi runtime restart".to_owned(),
        );
    }
    Ok(metadata
        .map(|metadata| metadata.socket)
        .filter(|socket| socket.exists()))
}

/// Ensures a durable detached runtime is serving `workspace` and `database`,
/// spawning one via the sibling `ansi-runtime` executable when none holds the lease,
/// and returns its control socket path.
///
/// # Errors
///
/// Returns an error when spawning fails, the child exits unsuccessfully, or
/// the runtime does not become healthy before timeout.
pub fn ensure_runtime(workspace: &Path, database: &Path) -> Result<PathBuf, String> {
    let exe = runtime_executable().map_err(|error| error.to_string())?;
    ensure_runtime_with_exe(workspace, database, &exe)
}

/// Ensures a durable detached runtime is serving `workspace` and `database`,
/// spawning one via `executable` (an `ansi` binary supporting `__shell-host`)
/// when none holds the lease, and returns its control socket path.
///
/// Library embedders linking `ansi-host` or `ansi-acp` into a non-`ansi` binary
/// should use this entry point so detached runtime startup invokes the `ansi`
/// executable rather than the embedding binary.
///
/// # Errors
///
/// Returns an error when spawning fails, the child exits unsuccessfully, or
/// the runtime does not become healthy before timeout.
pub fn ensure_runtime_with_exe(
    workspace: &Path,
    database: &Path,
    executable: &Path,
) -> Result<PathBuf, String> {
    let paths = RuntimePaths::for_database(database).map_err(|error| error.to_string())?;
    fs::create_dir_all(paths.state_dir()).map_err(|error| error.to_string())?;
    let mut executable = executable.to_path_buf();
    // Set when another release starts in the place of `executable`: the
    // release that the store asks for, or the permanent release after a
    // failed start.
    let mut in_place: Option<GoBack> = None;
    // Set when the permanent release starts after a failed start. There is
    // no release to go back to after that one.
    let mut after_failed_start = false;
    let mut child = None;
    let mut deadline = std::time::Instant::now() + RUNTIME_START_TIMEOUT;
    loop {
        if child.is_none() && !lease_is_held(&paths)? {
            if in_place.is_none()
                && let Some(other) = release_in_place_of(&paths, &executable)?
            {
                executable.clone_from(&other.runtime);
                in_place = Some(other);
            }
            let log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(paths.log())
                .map_err(|error| error.to_string())?;
            let mut command = std::process::Command::new(&executable);
            command
                .arg("__shell-host")
                .arg(workspace)
                .arg(paths.dispatch())
                .stdin(std::process::Stdio::null())
                .stdout(log.try_clone().map_err(|error| error.to_string())?)
                .stderr(log);
            configure_child(&mut command);
            if let Some(other) = &in_place {
                for (variable, path) in other.vm_environment() {
                    command.env(variable, path);
                }
            }
            child = Some(command.spawn().map_err(|error| error.to_string())?);
        }
        if lease_is_held(&paths)?
            && let Some(metadata) =
                RuntimeMetadata::read(&paths).map_err(|error| error.to_string())?
            && metadata.phase == RuntimePhase::Running
            && metadata.socket.exists()
            && runtime_status(&metadata.socket, &metadata.instance_id).is_ok()
        {
            if !metadata.vm_execution {
                return Err(
                    "the running runtime predates VM-only execution; run ansi runtime restart"
                        .to_owned(),
                );
            }
            return Ok(metadata.socket);
        }
        if let Some(spawned) = &mut child
            && let Some(status) = spawned.try_wait().map_err(|error| error.to_string())?
        {
            if !status.success() {
                let failure = format!(
                    "job runtime startup failed ({status}); see {}",
                    paths.log().display()
                );
                // The serving release, while it is not permanent, has the
                // permanent release to go back to. The permanent release
                // has none.
                let permanent = if after_failed_start {
                    None
                } else {
                    permanent_after_failed_start(&paths, &executable, &failure)?
                };
                let Some(permanent) = permanent else {
                    // Say which release it was, when it is not the release
                    // of the client, and how a person selects another one.
                    return Err(match &in_place {
                        Some(other) => format!(
                            "{failure}\nRelease {} ({}) serves the store, not this executable. `ansi runtime restart` serves the store with this executable.",
                            other.record.ansi_version,
                            other.record.short_digest()
                        ),
                        None => failure,
                    });
                };
                executable.clone_from(&permanent.runtime);
                in_place = Some(permanent);
                after_failed_start = true;
                deadline = std::time::Instant::now() + RUNTIME_START_TIMEOUT;
            }
            // The child exited cleanly (e.g., it yielded to a concurrent starter
            // or a transient lease probe); clear the handle so the loop can
            // respawn immediately if no other daemon ended up holding the lease.
            child = None;
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "job runtime did not become ready; see {}",
                paths.log().display()
            ));
        }
        std::thread::sleep(RUNTIME_START_POLL);
    }
}

/// Returns the release to start in the place of the release at
/// `executable`, when that is not the release that the store asks for. The
/// store decides which release serves it: the release of the client that
/// starts the runtime has no effect.
fn release_in_place_of(paths: &RuntimePaths, executable: &Path) -> Result<Option<GoBack>, String> {
    let Ok(Some(list)) = ReleaseList::read(paths) else {
        return Ok(None);
    };
    let Some(wanted) = list.serving_digest() else {
        return Ok(None);
    };
    let own = release_digest_at(executable).ok();
    if own.as_deref() == Some(wanted) {
        return Ok(None);
    }
    let failed = list
        .failed
        .as_ref()
        .filter(|failed| own.as_ref() == Some(&failed.digest));
    if let Some(failed) = failed {
        let cause = format!("it failed its trial: {}", failed.cause);
        return go_back(paths, &failed.digest, &cause).map(Some);
    }
    // A serving release that never started here has no kept executables,
    // and the permanent release takes its place.
    let target = list
        .record(wanted)
        .or(list.permanent())
        .map_or(wanted, |record| record.digest.as_str());
    // A release that cannot start is an error: only a person selects
    // another one.
    let other = ReleaseStore::for_user()
        .map_err(|error| error.to_string())
        .and_then(|store| release_to_serve(paths, &store).map_err(|error| error.to_string()))
        .map_err(|refusal| {
            format!(
                "release {} serves the store, and it cannot start: {refusal}\n`ansi runtime restart` serves the store with this executable.",
                target.get(..12).unwrap_or(target)
            )
        })?;
    if own.as_ref() == Some(&other.record.digest) {
        return Ok(None);
    }
    // The store asked for this release, so a person gets no message. The
    // log says which release started.
    log_line(
        paths,
        &format!(
            "The {} release {} ({}) serves the store. Starting it from {}.",
            other.role,
            other.record.ansi_version,
            other.record.short_digest(),
            other.runtime.display()
        ),
    );
    Ok(Some(other))
}

/// Adds one line to the runtime log. A log that cannot be written loses the
/// line and nothing more.
fn log_line(paths: &RuntimePaths, line: &str) {
    if let Ok(mut log) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())
    {
        use std::io::Write as _;
        let _written = writeln!(log, "{line}");
    }
}

/// Records that the runtime at `executable` exited before it was ready.
/// For the release on trial that ends the trial, and the permanent release
/// starts in its place. Any other release has no release to go back to.
fn permanent_after_failed_start(
    paths: &RuntimePaths,
    executable: &Path,
    failure: &str,
) -> Result<Option<GoBack>, String> {
    let (Ok(store), Ok(digest)) = (ReleaseStore::for_user(), release_digest_at(executable)) else {
        return Ok(None);
    };
    let recorded = record_failed_start(
        paths,
        &store,
        &digest,
        env!("CARGO_PKG_VERSION"),
        failure,
        now_ms(),
    );
    match recorded {
        Ok(FailedStart::GoBack) => go_back(paths, &digest, failure).map(Some),
        // The trial stays: the release has its next attempt at the next
        // start. The person is told why nothing else started.
        Ok(FailedStart::NoGoBack(refusal)) => Err(format!(
            "{failure}\nNo other release can serve the store: {refusal}"
        )),
        Ok(FailedStart::NotOnTrial) | Err(_) => Ok(None),
    }
}

/// Checks the permanent release and says, on standard error and in the
/// runtime log, that it serves the store in the place of another release.
fn go_back(paths: &RuntimePaths, digest: &str, cause: &str) -> Result<GoBack, String> {
    let short = digest.get(..12).unwrap_or(digest);
    // The trial of the release ended, so the permanent release is the
    // serving release.
    let permanent = ReleaseStore::for_user()
        .map_err(|error| error.to_string())
        .and_then(|store| release_to_serve(paths, &store).map_err(|error| error.to_string()))
        .map_err(|refusal| {
            format!(
                "release {short} does not serve the store: {cause}\nNo other release can serve it: {refusal}"
            )
        })?;
    let message = format!(
        "release {short} does not serve the store: {cause}\nThe {} release {} ({}) serves it.",
        permanent.role,
        permanent.record.ansi_version,
        permanent.record.short_digest()
    );
    eprintln!("ansi: {message}");
    log_line(paths, &message);
    Ok(permanent)
}

/// Returns the time now, in Unix milliseconds.
#[must_use]
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Reads the `status` file of the runtime serving `socket` and verifies it
/// matches `instance_id`, bounding socket I/O by the health probe timeout.
///
/// # Errors
///
/// Returns an error when the socket cannot be attached, read, times out, or
/// answers with a different instance ID.
pub fn runtime_status(socket: &Path, instance_id: &str) -> Result<serde_json::Value, String> {
    let client = RootClient::attach_with_timeout(socket, HEALTH_TIMEOUT)
        .map_err(|error| error.to_string())?;
    let status = client.read("status").map_err(|error| error.to_string())?;
    let found = status["instance_id"].as_str().unwrap_or_default();
    if found != instance_id {
        return Err(format!(
            "the runtime answering is instance {found:?}, not {instance_id:?}"
        ));
    }
    Ok(status)
}

/// Probes the state directory and checks liveness of any lease-holding runtime.
pub async fn probe_runtime(paths: &RuntimePaths) -> StatusReport {
    probe_runtime_with_status(paths).await.0
}

async fn probe_runtime_with_status(
    paths: &RuntimePaths,
) -> (StatusReport, Option<serde_json::Value>) {
    match fs::metadata(paths.state_dir()) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_other) => {
            return (
                StatusReport::bare(
                    DaemonStatus::Stale,
                    paths,
                    Some("the runtime state path is not a directory".to_owned()),
                ),
                None,
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (StatusReport::bare(DaemonStatus::Stopped, paths, None), None);
        }
        Err(error) => {
            return (
                StatusReport::bare(DaemonStatus::Degraded, paths, Some(error.to_string())),
                None,
            );
        }
    }
    let held = match lease_is_held(paths) {
        Ok(held) => held,
        Err(error) => {
            return (
                StatusReport::bare(DaemonStatus::Degraded, paths, Some(error)),
                None,
            );
        }
    };
    if !held {
        let has_artifacts = [paths.metadata(), paths.socket()]
            .into_iter()
            .any(|path| fs::symlink_metadata(path).is_ok());
        let status = if has_artifacts {
            DaemonStatus::Stale
        } else {
            DaemonStatus::Stopped
        };
        return (StatusReport::bare(status, paths, None), None);
    }
    let metadata = match RuntimeMetadata::read(paths) {
        Ok(Some(metadata)) => metadata,
        Ok(None) => {
            return (
                StatusReport::bare(
                    DaemonStatus::Degraded,
                    paths,
                    Some("the runtime lease is held without owner metadata".to_owned()),
                ),
                None,
            );
        }
        Err(error) => {
            return (
                StatusReport::bare(DaemonStatus::Degraded, paths, Some(error.to_string())),
                None,
            );
        }
    };
    if metadata.phase == RuntimePhase::Stopping {
        return (
            StatusReport::from_metadata(DaemonStatus::Stopping, paths, metadata, None),
            None,
        );
    }
    let (socket, instance_id) = (metadata.socket.clone(), metadata.instance_id.clone());
    // `runtime_status` sets kernel read/write timeouts (`HEALTH_TIMEOUT`) on the
    // socket before `TVersion`, so this blocking task always terminates promptly
    // even if a degraded daemon stops answering.
    let health = tokio::task::spawn_blocking(move || runtime_status(&socket, &instance_id)).await;
    match health {
        Ok(Ok(status)) => (
            StatusReport::from_metadata(DaemonStatus::Running, paths, metadata, None),
            Some(status),
        ),
        Ok(Err(error)) => (
            StatusReport::from_metadata(DaemonStatus::Degraded, paths, metadata, Some(error)),
            None,
        ),
        Err(join) => (
            StatusReport::from_metadata(
                DaemonStatus::Degraded,
                paths,
                metadata,
                Some(join.to_string()),
            ),
            None,
        ),
    }
}

/// Probes the state directory and, when running, queries live project and runtime status.
pub async fn status_report(paths: &RuntimePaths) -> StatusReport {
    let (mut report, status) = probe_runtime_with_status(paths).await;
    if report.status != DaemonStatus::Running {
        // During a trial, and after a failed one, say when the permanent
        // release cannot serve the store: there is then no way back.
        let on_trial_or_failed = report
            .releases
            .as_ref()
            .is_some_and(|list| list.failed.is_some() || list.trial.is_some());
        if on_trial_or_failed
            && let Ok(store) = ReleaseStore::for_user()
            && let Some(list) = report.releases.as_ref()
            && let Some(permanent) = list.permanent.as_deref()
        {
            report.go_back_refusal = kept_release(paths, &store, list, permanent)
                .err()
                .map(|refusal| refusal.to_string());
        }
        return report;
    }
    let Some(status) = status else {
        report.status = DaemonStatus::Degraded;
        report.detail = Some("running runtime returned no status document".to_owned());
        return report;
    };
    match parse_running_runtime(status) {
        Ok(status) => report.set_runtime(status),
        Err(error) => {
            report.status = DaemonStatus::Degraded;
            report.detail = Some(error);
        }
    }
    report
}

fn parse_running_runtime(status: serde_json::Value) -> Result<RunningStatus, String> {
    serde_json::from_value(status)
        .map_err(|error| format!("the runtime's status is invalid: {error}"))
}

/// Stops a running runtime (or cleans up stale artifacts) and waits for lease release.
///
/// # Errors
///
/// Returns an error when the runtime is degraded, refuses shutdown, or does not
/// release its lease within the stop timeout.
pub async fn stop_runtime(paths: &RuntimePaths) -> Result<(), String> {
    let (report, _status) = probe_runtime_with_status(paths).await;
    match report.status {
        DaemonStatus::Stopped => Ok(()),
        DaemonStatus::Stale => clean_stale_runtime(paths.clone()),
        DaemonStatus::Running => {
            let socket = report
                .socket
                .ok_or_else(|| "running metadata has no socket".to_owned())?;
            // `probe_runtime_with_status` already verified the instance ID over
            // `socket`. Send shutdown with a bounded timeout so a stalled daemon
            // cannot hang the caller indefinitely.
            tokio::task::spawn_blocking(move || {
                let client = RootClient::attach_with_timeout(&socket, HEALTH_TIMEOUT)
                    .map_err(|error| error.to_string())?;
                // The host stops once the reply is out; a reply lost to the stop
                // itself is not a failure.
                let _stopping = client.call("ctl", &serde_json::json!({"op": "shutdown"}));
                Ok::<(), String>(())
            })
            .await
            .map_err(|error| error.to_string())??;
            wait_until_stopped(paths).await
        }
        DaemonStatus::Stopping => wait_until_stopped(paths).await,
        DaemonStatus::Degraded => Err(report
            .detail
            .unwrap_or_else(|| "the runtime is degraded".to_owned())),
    }
}

/// How a drain before a restart ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrainOutcome {
    /// No turn runs. The runtime can stop at a turn boundary.
    Drained,
    /// The limit passed while turns still ran.
    TimedOut {
        /// Counts the turns that a stop now interrupts.
        turns_running: usize,
    },
    /// The runtime that runs predates the drain control.
    Unsupported,
}

/// Asks the running runtime to hold new turns back, then waits until no turn
/// runs or `within` has passed.
///
/// The drain outlasts the wait by a margin, so the runtime starts no turn
/// between the last look and the stop. If the caller never stops the
/// runtime, the drain ends by itself. A runtime that is not running has
/// nothing to drain.
///
/// # Errors
///
/// Returns an error when the runtime refuses the drain for another reason
/// than not knowing it, or stops answering.
pub async fn drain_runtime(paths: &RuntimePaths, within: Duration) -> Result<DrainOutcome, String> {
    let (report, _status) = probe_runtime_with_status(paths).await;
    if report.status != DaemonStatus::Running {
        return Ok(DrainOutcome::Drained);
    }
    let socket = report
        .socket
        .ok_or_else(|| "running metadata has no socket".to_owned())?;
    let instance_id = report
        .instance_id
        .ok_or_else(|| "running metadata has no instance".to_owned())?;
    let for_ms = i64::try_from((within + DRAIN_MARGIN).as_millis()).unwrap_or(i64::MAX);
    let drain_socket = socket.clone();
    let asked = tokio::task::spawn_blocking(move || {
        let client = RootClient::attach_with_timeout(&drain_socket, HEALTH_TIMEOUT)
            .map_err(|error| error.to_string())?;
        client
            .call("ctl", &serde_json::json!({"op": "drain", "for_ms": for_ms}))
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?;
    if let Err(error) = asked {
        // A runtime from before the drain control names the ops it knows.
        if error.contains("op must be") {
            return Ok(DrainOutcome::Unsupported);
        }
        return Err(error);
    }
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let (socket, instance_id) = (socket.clone(), instance_id.clone());
        let status = tokio::task::spawn_blocking(move || runtime_status(&socket, &instance_id))
            .await
            .map_err(|error| error.to_string())??;
        // Unreadable counters are not a count of zero. Keep waiting.
        let turns_running = parse_running_runtime(status)?
            .runtime
            .map(|runtime| runtime.active_agents);
        if turns_running == Some(0) {
            return Ok(DrainOutcome::Drained);
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(DrainOutcome::TimedOut {
                turns_running: turns_running.unwrap_or(0),
            });
        }
        tokio::time::sleep(DRAIN_POLL).await;
    }
}

/// Structured result returned by [`reload_runtime`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReloadReport {
    /// Workspace served by the reloaded runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<PathBuf>,
    /// Whether background schedules and event routing are active (`ansi runtime serve`).
    pub serving_background: bool,
    /// Active project status after reloading.
    #[serde(flatten)]
    pub project: ActiveProjectStatus,
}

/// Hot-reloads the running runtime's project revision without restarting it.
///
/// When `expected_workspace` is provided, verifies that the running daemon
/// serves that workspace before sending the reload request.
///
/// # Errors
///
/// Returns an error when no runtime is running, the runtime is stopping or
/// degraded, `expected_workspace` does not match the running runtime's
/// workspace, or reloading the workspace fails validation.
pub async fn reload_runtime(
    paths: &RuntimePaths,
    expected_workspace: Option<&Path>,
) -> Result<ReloadReport, String> {
    let (report, status) = probe_runtime_with_status(paths).await;
    match report.status {
        DaemonStatus::Running => {
            if let (Some(expected), Some(actual)) =
                (expected_workspace, report.project_root.as_deref())
            {
                let expected_canon =
                    fs::canonicalize(expected).unwrap_or_else(|_| expected.to_path_buf());
                let actual_canon =
                    fs::canonicalize(actual).unwrap_or_else(|_| actual.to_path_buf());
                if expected_canon != actual_canon {
                    return Err(format!(
                        "the running runtime serves '{}', not '{}'; omit --workspace to reload it or select another --session-store",
                        actual.display(),
                        expected.display()
                    ));
                }
            }
            let serving_background = status
                .and_then(|value| parse_running_runtime(value).ok())
                .and_then(|running| running.runtime)
                .is_some_and(|runtime| runtime.serving_background);
            let socket = report
                .socket
                .ok_or_else(|| "running metadata has no socket".to_owned())?;
            let reply = tokio::task::spawn_blocking(move || {
                let client = RootClient::attach_with_timeout(&socket, RELOAD_TIMEOUT)
                    .map_err(|error| error.to_string())?;
                client
                    .call("ctl", &serde_json::json!({"op": "reload"}))
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())??;
            let project: ActiveProjectStatus = serde_json::from_value(reply)
                .map_err(|error| format!("the runtime's reload status is invalid: {error}"))?;
            Ok(ReloadReport {
                project_root: report.project_root,
                serving_background,
                project,
            })
        }
        DaemonStatus::Stopped | DaemonStatus::Stale => {
            Err("no runtime is running; start one with `ansi runtime serve`".to_owned())
        }
        DaemonStatus::Stopping => Err("the runtime is stopping".to_owned()),
        DaemonStatus::Degraded => Err(report
            .detail
            .unwrap_or_else(|| "the runtime is degraded".to_owned())),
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
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    loop {
        if !lease_is_held(paths)? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the runtime did not release its lease in time".to_owned());
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}

/// Resolves the installed runtime without consulting PATH or the workspace.
pub fn runtime_executable() -> io::Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("ansi-runtime"))
}

/// Creates a runtime command with the selected VM artifacts.
pub fn runtime_command() -> io::Result<std::process::Command> {
    let mut command = std::process::Command::new(runtime_executable()?);
    configure_child(&mut command);
    Ok(command)
}

fn configure_child(command: &mut std::process::Command) {
    command
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .env_remove("ANSI_PLUGIN_SOCKET")
        .env_remove("ANSI_PLUGIN_TOKEN");
    if let Some(vm) = crate::vm_launch_config() {
        command
            .env("MINIMAL_VM_EXECUTOR", &vm.executor)
            .env("MINIMAL_VM_KERNEL", &vm.kernel)
            .env("MINIMAL_VM_INITRD", &vm.initrd)
            .env("MINIMAL_VM_OCI_ROOTFS", &vm.oci_rootfs);
        if let Some(cpus) = vm.cpus {
            command.env("ANSI_VM_CPUS", cpus.to_string());
        }
        if let Some(memory_mib) = vm.memory_mib {
            command.env("ANSI_VM_MEMORY_MIB", memory_mib.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::time::Instant;

    #[test]
    fn probe_runtime_returns_degraded_promptly_on_unresponsive_socket() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ansi.sqlite");
        let paths = RuntimePaths::for_database(&db).unwrap();
        let lease = RuntimeLease::acquire(paths.clone()).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let _stalled = std::thread::spawn(move || {
            let _accepted = listener.accept();
            std::thread::sleep(Duration::from_secs(5));
        });
        let metadata = RuntimeMetadata::new(
            "inst-stalled",
            std::process::id(),
            crate::runtime_services::RuntimeOwnerMode::Detached,
            RuntimePhase::Running,
            dir.path(),
            &paths,
            0,
        );
        lease.write_metadata(&metadata).unwrap();

        let started = Instant::now();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let report = runtime.block_on(probe_runtime(&paths));
        // Dropping the Tokio runtime must NOT hang waiting on a leaked blocking
        // thread stuck in an unbounded UnixStream::read.
        drop(runtime);
        let elapsed = started.elapsed();

        assert_eq!(report.status, DaemonStatus::Degraded);
        assert!(
            elapsed < Duration::from_secs(3),
            "probe_runtime + runtime drop took too long: {elapsed:?}"
        );
        drop(lease);
    }

    #[test]
    fn runtime_status_preserves_health_when_counters_are_unavailable() {
        let temporary = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::for_database(temporary.path().join("ansi.sqlite")).unwrap();
        let mut report = StatusReport::bare(DaemonStatus::Running, &paths, None);
        let project = ActiveProjectStatus {
            revision_id: "revision".to_owned(),
            agents: Vec::new(),
        };
        report.set_runtime(RunningStatus {
            project,
            runtime: None,
            health: RuntimeHealth {
                error: Some("refresh failed: database is locked".to_owned()),
                retry_delay_ms: Some(200),
            },
            runtime_error: Some("no such table: queue_items".to_owned()),
        });

        assert_eq!(report.status, DaemonStatus::Degraded);
        assert!(report.runtime.is_none());
        assert!(report.project.is_some());
        assert_eq!(report.health.as_ref().unwrap().retry_delay_ms, Some(200));
        assert!(report.detail.as_ref().unwrap().contains("refresh failed"));
        let document = serde_json::to_value(report).unwrap();
        assert_eq!(document["status"], "degraded");
        assert_eq!(document["runtime_error"], "no such table: queue_items");
    }

    #[test]
    fn runtime_status_reports_counter_failure_without_an_actor_failure() {
        let temporary = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::for_database(temporary.path().join("ansi.sqlite")).unwrap();
        let mut report = StatusReport::bare(DaemonStatus::Running, &paths, None);
        let project = ActiveProjectStatus {
            revision_id: "revision".to_owned(),
            agents: Vec::new(),
        };
        report.set_runtime(RunningStatus {
            project,
            runtime: None,
            health: RuntimeHealth::default(),
            runtime_error: Some("no such table: queue_items".to_owned()),
        });

        assert_eq!(report.status, DaemonStatus::Degraded);
        assert_eq!(report.detail.as_deref(), Some("no such table: queue_items"));
    }

    #[test]
    fn runtime_status_reports_maintenance_failure_with_readable_counters() {
        let temporary = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::for_database(temporary.path().join("ansi.sqlite")).unwrap();
        let mut report = StatusReport::bare(DaemonStatus::Running, &paths, None);
        report.set_runtime(RunningStatus {
            project: ActiveProjectStatus {
                revision_id: "revision".to_owned(),
                agents: Vec::new(),
            },
            runtime: Some(RuntimeStatus::default()),
            health: RuntimeHealth {
                error: Some("schedule refresh failed".to_owned()),
                retry_delay_ms: Some(200),
            },
            runtime_error: None,
        });

        assert_eq!(report.status, DaemonStatus::Degraded);
        assert!(report.runtime.is_some());
        assert_eq!(report.detail.as_deref(), Some("schedule refresh failed"));
    }
}
