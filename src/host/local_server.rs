//! A runtime served from inside the client process.
//!
//! A local or ephemeral run owns its runtime, but the frontend still talks
//! to it the way every other frontend does: over the ipc-v0 socket. This
//! keeps one rule true everywhere, that only the runtime process opens the
//! store, and leaves the interactive host with a single backend.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::runtime_services::{
    RuntimeLease, RuntimeLifecycleErrorKind, RuntimeMetadata, RuntimeOwnerMode, RuntimePaths,
    RuntimePhase,
};
use super::{ApplicationState, RuntimeError, Server};

/// How long the client waits for its own server to bind.
const BIND_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the serving thread looks for a stop request.
const STOP_POLL: Duration = Duration::from_millis(20);

/// A server bound inside this process, stopped when the host shuts down.
pub struct LocalServer {
    socket: PathBuf,
    instance_id: String,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl LocalServer {
    /// Takes the runtime lease for `database`, starts a session-only runtime
    /// serving `revision` for `workspace`, and binds the database's socket.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when another runtime already serves the
    /// database, the workspace cannot be loaded, or the sockets cannot bind.
    pub fn start(
        workspace: &Path,
        database: &Path,
        revision: super::ProjectRevision,
    ) -> Result<Self, RuntimeError> {
        let paths = RuntimePaths::for_database(database)
            .map_err(|error| RuntimeError::new(format!("cannot resolve runtime paths: {error}")))?;
        std::fs::create_dir_all(paths.state_dir()).map_err(|error| {
            RuntimeError::new(format!(
                "cannot create runtime directory {}: {error}",
                paths.state_dir().display()
            ))
        })?;
        let lease = match RuntimeLease::acquire(paths.clone()) {
            Ok(lease) => lease,
            Err(error) if error.kind() == RuntimeLifecycleErrorKind::LeaseHeld => {
                return Err(RuntimeError::new(format!(
                    "a runtime is serving {}; attach to it instead of starting another",
                    database.display()
                )));
            }
            Err(error) => return Err(RuntimeError::new(error.to_string())),
        };
        lease
            .reconcile_stale_sockets()
            .map_err(|error| RuntimeError::new(error.to_string()))?;
        let state = Arc::new(ApplicationState::start_sessions_for(
            workspace, &paths, revision,
        )?);
        let instance_id = format!("local-{}", uuid::Uuid::new_v4());
        let socket = paths.socket().to_path_buf();
        let workspace = workspace.to_path_buf();
        let (ready, bound) = mpsc::channel::<Result<(), String>>();
        let (stop, stop_requested) = mpsc::channel::<()>();
        let served_id = instance_id.clone();
        let thread = std::thread::Builder::new()
            .name("ansi-local-server".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(async {
                    let server = match Server::bind(Arc::clone(&state), &paths, &served_id).await {
                        Ok(server) => server,
                        Err(error) => {
                            let _sent = ready.send(Err(error.to_string()));
                            return Err(error.to_string());
                        }
                    };
                    let mut metadata = RuntimeMetadata::new(
                        &served_id,
                        std::process::id(),
                        RuntimeOwnerMode::Detached,
                        RuntimePhase::Running,
                        &workspace,
                        &paths,
                        now_ms(),
                    );
                    if let Err(error) = lease.write_metadata(&metadata) {
                        let _sent = ready.send(Err(error.to_string()));
                        return Err(error.to_string());
                    }
                    let _sent = ready.send(Ok(()));
                    let mut host_shutdown = server.host_shutdown();
                    loop {
                        tokio::select! {
                            changed = host_shutdown.changed() => {
                                if changed.is_err() || *host_shutdown.borrow() {
                                    break;
                                }
                            }
                            () = tokio::time::sleep(STOP_POLL) => {
                                match stop_requested.try_recv() {
                                    Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                                    Err(mpsc::TryRecvError::Empty) => {}
                                }
                                if server.is_finished() {
                                    break;
                                }
                            }
                        }
                    }
                    metadata.phase = RuntimePhase::Stopping;
                    let metadata_result = lease.write_metadata(&metadata);
                    let sockets_result = server.shutdown().await;
                    let runtime_result = state.shutdown();
                    let remove_result = lease.remove_metadata(&served_id);
                    drop(lease);
                    metadata_result.map_err(|error| error.to_string())?;
                    sockets_result.map_err(|error| error.to_string())?;
                    runtime_result.map_err(|error| error.to_string())?;
                    remove_result.map_err(|error| error.to_string())?;
                    Ok(())
                })
            })
            .map_err(|error| {
                RuntimeError::new(format!("cannot start the server thread: {error}"))
            })?;
        match bound.recv_timeout(BIND_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                socket,
                instance_id,
                stop: Some(stop),
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _joined = thread.join();
                Err(RuntimeError::new(format!(
                    "cannot serve the runtime: {error}"
                )))
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                drop(stop);
                let _joined = thread.join();
                Err(RuntimeError::new(
                    "the runtime did not bind its socket in time",
                ))
            }
        }
    }

    /// The application socket the runtime listens on.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The instance id the server announces.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Stops serving, stops the runtime, and releases the lease.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when the server or runtime did not stop cleanly.
    pub fn shutdown(mut self) -> Result<(), RuntimeError> {
        self.stop_thread()
    }

    fn stop_thread(&mut self) -> Result<(), RuntimeError> {
        drop(self.stop.take());
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        match thread.join() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(RuntimeError::new(error)),
            Err(_panic) => Err(RuntimeError::new("the server thread panicked")),
        }
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        let _stopped = self.stop_thread();
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}
