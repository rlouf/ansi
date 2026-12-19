//! One owner for a served runtime: the lease, the application state, both
//! sockets, and the lifecycle metadata, taken together and released together.
//!
//! `ansi runtime serve` owns a runtime for a terminal session or a detached host;
//! a local or ephemeral run owns one inside its own process. They differ in
//! what they serve and how they wait, not in how the runtime is held.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{ApplicationState, Server};
use crate::ProjectRevision;
use crate::runtime_services::{
    RuntimeLease, RuntimeLifecycleErrorKind, RuntimeMetadata, RuntimeOwnerMode, RuntimePaths,
    RuntimePhase,
};

/// What an owned runtime serves.
pub enum OwnedRuntimeStart {
    /// The workspace's agents with their schedules active.
    Foreground,
    /// The workspace's agents for explicit sessions only.
    Detached,
    /// A revision the client compiled, for explicit sessions only.
    Sessions(ProjectRevision),
}

/// Why a runtime could not be owned or released.
#[derive(Debug)]
pub enum OwnershipError {
    /// Another process holds the runtime lease for this database.
    LeaseHeld,
    /// The caller refused the start before the store was opened, with its
    /// cause. The lease is released.
    Refused(String),
    /// Anything else, with its detail.
    Failed(String),
}

impl std::fmt::Display for OwnershipError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeaseHeld => formatter.write_str("another runtime holds the lease"),
            Self::Refused(detail) | Self::Failed(detail) => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for OwnershipError {}

fn failed(error: impl std::fmt::Display) -> OwnershipError {
    OwnershipError::Failed(error.to_string())
}

/// A runtime this process serves until [`OwnedRuntime::stop`].
pub struct OwnedRuntime {
    lease: RuntimeLease,
    state: Arc<ApplicationState>,
    server: Server,
    metadata: RuntimeMetadata,
    socket: PathBuf,
}

impl OwnedRuntime {
    /// Takes the lease for `paths`, starts the runtime `start` describes,
    /// binds the sockets, and records the lifecycle metadata.
    ///
    /// # Errors
    ///
    /// Returns [`OwnershipError::LeaseHeld`] when another process serves the
    /// database, and [`OwnershipError::Failed`] for any other failure.
    pub async fn bind(
        workspace: &Path,
        paths: RuntimePaths,
        start: OwnedRuntimeStart,
        instance_id: &str,
    ) -> Result<Self, OwnershipError> {
        Self::bind_with(workspace, paths, start, instance_id, |_paths| Ok(())).await
    }

    /// Does what [`OwnedRuntime::bind`] does, and calls `before_open` when
    /// the lease is held, before the store is opened. A durable runtime
    /// records its release there, and a release that must not serve the
    /// store refuses the start there.
    ///
    /// # Errors
    ///
    /// Returns [`OwnershipError::LeaseHeld`] when another process serves the
    /// database, [`OwnershipError::Refused`] with the cause `before_open`
    /// gave, and [`OwnershipError::Failed`] for any other failure.
    pub async fn bind_with(
        workspace: &Path,
        paths: RuntimePaths,
        start: OwnedRuntimeStart,
        instance_id: &str,
        before_open: impl FnOnce(&RuntimePaths) -> Result<(), String>,
    ) -> Result<Self, OwnershipError> {
        std::fs::create_dir_all(paths.state_dir()).map_err(|error| {
            failed(format!(
                "cannot create runtime directory {}: {error}",
                paths.state_dir().display()
            ))
        })?;
        let lease = match RuntimeLease::acquire(paths.clone()) {
            Ok(lease) => lease,
            Err(error) if error.kind() == RuntimeLifecycleErrorKind::LeaseHeld => {
                return Err(OwnershipError::LeaseHeld);
            }
            Err(error) => return Err(failed(error)),
        };
        lease.reconcile_stale_sockets().map_err(failed)?;
        before_open(&paths).map_err(OwnershipError::Refused)?;
        let mode = match &start {
            OwnedRuntimeStart::Foreground => RuntimeOwnerMode::Foreground,
            OwnedRuntimeStart::Detached | OwnedRuntimeStart::Sessions(_) => {
                RuntimeOwnerMode::Detached
            }
        };
        let state = match start {
            OwnedRuntimeStart::Foreground => ApplicationState::start(workspace, &paths),
            OwnedRuntimeStart::Detached => ApplicationState::start_sessions(workspace, &paths),
            OwnedRuntimeStart::Sessions(revision) => {
                ApplicationState::start_sessions_for(workspace, &paths, revision)
            }
        }
        .map_err(failed)?;
        let state = Arc::new(state);
        let start_http = matches!(mode, RuntimeOwnerMode::Foreground);
        let server = Server::bind_with_options(Arc::clone(&state), &paths, instance_id, start_http)
            .await
            .map_err(failed)?;
        let metadata = RuntimeMetadata::new(
            instance_id,
            std::process::id(),
            mode,
            RuntimePhase::Running,
            workspace,
            &paths,
            crate::runtime::current_time_ms().unwrap_or(0),
        );
        if let Err(error) = lease.write_metadata(&metadata) {
            let _sockets = server.shutdown().await;
            let _runtime = state.shutdown();
            return Err(failed(error));
        }
        Ok(Self {
            lease,
            state,
            server,
            metadata,
            socket: paths.socket().to_path_buf(),
        })
    }

    /// The served state.
    #[must_use]
    pub fn state(&self) -> &Arc<ApplicationState> {
        &self.state
    }

    /// The bound server.
    #[must_use]
    pub fn server(&self) -> &Server {
        &self.server
    }

    /// The socket clients attach to.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Marks the runtime as stopping, closes the sockets, stops the runtime,
    /// and releases the metadata and lease. Every step runs; the first
    /// failure is reported.
    ///
    /// # Errors
    ///
    /// Returns [`OwnershipError::Failed`] when any step did not complete cleanly.
    pub async fn stop(mut self) -> Result<(), OwnershipError> {
        self.metadata.phase = RuntimePhase::Stopping;
        let stopping = self.lease.write_metadata(&self.metadata);
        let sockets = self.server.shutdown().await;
        let runtime = self.state.shutdown();
        let removed = self.lease.remove_metadata(&self.metadata.instance_id);
        drop(self.lease);
        stopping.map_err(failed)?;
        sockets.map_err(failed)?;
        runtime.map_err(failed)?;
        removed.map_err(failed)?;
        Ok(())
    }
}
