//! A runtime served from inside the client process.
//!
//! A local or ephemeral run owns its runtime, but the frontend still talks
//! to it the way every other frontend does: through the namespace on its
//! socket. This keeps one rule true everywhere, that only the runtime
//! process opens the store, and leaves the interactive host with a single
//! backend.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};

use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::oneshot;

use super::owned::{OwnedRuntime, OwnedRuntimeStart, OwnershipError};
use crate::runtime_services::RuntimePaths;
use crate::{ProjectRevision, RuntimeError};

/// How long the client waits for its own server to bind.
const BIND_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the serving thread checks whether the server ended on its own;
/// a stop request and a host shutdown wake it at once.
const FINISHED_POLL: Duration = Duration::from_millis(250);

/// A server bound inside this process, stopped when the host shuts down.
pub struct LocalServer {
    socket: PathBuf,
    namespace: Arc<crate::services::namespace::Namespace>,
    instance_id: String,
    /// Dropping it asks the serving thread to stop.
    stop: Option<oneshot::Sender<()>>,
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
        revision: ProjectRevision,
    ) -> Result<Self, RuntimeError> {
        let paths = RuntimePaths::for_database(database)
            .map_err(|error| RuntimeError::new(format!("cannot resolve runtime paths: {error}")))?;
        let instance_id = format!("local-{}", uuid::Uuid::new_v4());
        let socket = paths.socket().to_path_buf();
        let workspace = workspace.to_path_buf();
        let (ready, bound) =
            mpsc::channel::<Result<Arc<crate::services::namespace::Namespace>, OwnershipError>>();
        let (stop, mut stop_requested) = oneshot::channel::<()>();
        let served_id = instance_id.clone();
        let thread = std::thread::Builder::new()
            .name("ansi-local-server".to_owned())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(async {
                    let owned = match OwnedRuntime::bind(
                        &workspace,
                        paths,
                        OwnedRuntimeStart::Sessions(revision),
                        &served_id,
                    )
                    .await
                    {
                        Ok(owned) => owned,
                        Err(error) => {
                            let detail = error.to_string();
                            let _sent = ready.send(Err(error));
                            return Err(detail);
                        }
                    };
                    let _sent = ready.send(Ok(owned.state().runtime().namespace()));
                    let mut host_shutdown = owned.server().host_shutdown();
                    loop {
                        tokio::select! {
                            changed = host_shutdown.changed() => {
                                if changed.is_err() || *host_shutdown.borrow() {
                                    break;
                                }
                            }
                            _stopped = &mut stop_requested => break,
                            () = tokio::time::sleep(FINISHED_POLL) => {
                                if owned.server().is_finished() {
                                    break;
                                }
                            }
                        }
                    }
                    owned.stop().await.map_err(|error| error.to_string())
                })
            })
            .map_err(|error| {
                RuntimeError::new(format!("cannot start the server thread: {error}"))
            })?;
        match bound.recv_timeout(BIND_TIMEOUT) {
            Ok(Ok(namespace)) => Ok(Self {
                socket,
                namespace,
                instance_id,
                stop: Some(stop),
                thread: Some(thread),
            }),
            Ok(Err(OwnershipError::LeaseHeld)) => {
                let _joined = thread.join();
                Err(RuntimeError::new(format!(
                    "a runtime is serving {}; attach to it instead of starting another",
                    database.display()
                )))
            }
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

    /// The socket the runtime serves its namespace on.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Returns the private guest 9P socket and actor binding for `session`.
    pub(crate) fn private_namespace_binding(&self, session: &str) -> io::Result<(PathBuf, String)> {
        Ok((
            self.namespace.socket().to_path_buf(),
            self.namespace.binding(session)?,
        ))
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

impl ansi_frontend::interactive::LocalRuntime for LocalServer {
    fn start(workspace: &Path, database: &Path, revision: ProjectRevision) -> Result<Self, String> {
        Self::start(workspace, database, revision).map_err(|error| error.to_string())
    }
    fn socket(&self) -> &Path {
        self.socket()
    }
    fn shutdown(self) -> Result<(), String> {
        self.shutdown().map_err(|error| error.to_string())
    }
}

impl ansi_frontend::interactive::EmbeddedRuntime for LocalServer {
    fn private_namespace_binding(&self, session: &str) -> io::Result<(PathBuf, String)> {
        self.private_namespace_binding(session)
    }
}
