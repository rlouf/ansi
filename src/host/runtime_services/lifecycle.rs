//! Who owns a runtime: the exclusive lease one process holds on a state
//! directory, and the metadata document that tells clients which process
//! that is and where its socket lives.
//!
//! Without the lease two servers could open one database; without the
//! metadata a client could not find the socket. The paths both use are in
//! `paths`, the failures they report in `error`, and the proof that a
//! leftover socket is stale before it is removed in `socket`.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::{Deserialize, Serialize};

const RUNTIME_METADATA_SCHEMA_VERSION: u64 = 1;
const RUNTIME_METADATA_TEMP_NAME: &str = "runtime.json.tmp";

mod error;
mod paths;
mod socket;
pub use error::{RuntimeLifecycleError, RuntimeLifecycleErrorKind};
pub use paths::RuntimePaths;
pub(crate) use paths::{prepare_socket_dir, runtime_dir};
pub use socket::{RuntimeSocketDisposition, RuntimeSocketReconciliation};
use socket::{inspect_runtime_socket, reconcile_runtime_socket};

/// Names the process mode recorded by one runtime owner.
///
/// # Examples
///
/// ```
/// let mode = ansi::host::runtime_services::RuntimeOwnerMode::Detached;
/// assert_eq!(serde_json::to_value(mode)?, "detached");
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeOwnerMode {
    /// Keeps the runtime attached to the invoking terminal.
    Foreground,
    /// Runs the runtime independently after a readiness handshake.
    Detached,
}

/// Names the lifecycle phase recorded by one runtime owner.
///
/// # Examples
///
/// ```
/// let phase = ansi::host::runtime_services::RuntimePhase::Running;
/// assert_eq!(serde_json::to_value(phase)?, "running");
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimePhase {
    /// Accepts lifecycle and application traffic.
    Running,
    /// Rejects new ownership while resources shut down.
    Stopping,
}

///
/// # Examples
///
/// ```
/// let paths = ansi::host::runtime_services::RuntimePaths::new("/tmp/project/.ansi");
/// let metadata = ansi::host::runtime_services::RuntimeMetadata::new(
///     "instance-1",
///     42,
///     ansi::host::runtime_services::RuntimeOwnerMode::Foreground,
///     ansi::host::runtime_services::RuntimePhase::Running,
///     "/tmp/project",
///     &paths,
///     1,
/// );
/// assert_eq!(metadata.instance_id, "instance-1");
/// ```
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeMetadata {
    /// Identifies the metadata document schema.
    pub schema_version: u64,
    /// Identifies the native ansi build.
    pub ansi_version: String,
    /// Confirms that agent commands execute exclusively in the VM.
    #[serde(default)]
    pub vm_execution: bool,
    /// Distinguishes this ownership lifetime from every prior process.
    pub instance_id: String,
    /// Records the owner process for inspection only.
    pub pid: u32,
    /// Records whether the owner is attached or detached.
    pub mode: RuntimeOwnerMode,
    /// Records whether the owner is running or stopping.
    pub phase: RuntimePhase,
    /// Contains the resolved authored project root.
    pub project_root: PathBuf,
    /// Contains the resolved project state directory.
    pub state_dir: PathBuf,
    /// Contains the runtime's socket path.
    pub socket: PathBuf,
    /// Records runtime creation in Unix milliseconds.
    pub started_at_ms: i64,
}

impl RuntimeMetadata {
    /// Creates one versioned owner document from resolved lifecycle paths.
    pub fn new(
        instance_id: impl Into<String>,
        pid: u32,
        mode: RuntimeOwnerMode,
        phase: RuntimePhase,
        project_root: impl AsRef<Path>,
        paths: &RuntimePaths,
        started_at_ms: i64,
    ) -> Self {
        Self {
            schema_version: RUNTIME_METADATA_SCHEMA_VERSION,
            ansi_version: env!("CARGO_PKG_VERSION").to_owned(),
            vm_execution: true,
            instance_id: instance_id.into(),
            pid,
            mode,
            phase,
            project_root: project_root.as_ref().to_path_buf(),
            state_dir: paths.state_dir().to_path_buf(),
            socket: paths.socket().to_path_buf(),
            started_at_ms,
        }
    }

    /// Reads the current owner metadata without creating lifecycle state.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLifecycleError`] when metadata cannot be read or does
    /// not contain one complete owner document.
    pub fn read(paths: &RuntimePaths) -> Result<Option<Self>, RuntimeLifecycleError> {
        let file = match open(
            paths.metadata(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(file) => file,
            Err(error) => {
                if error == rustix::io::Errno::NOENT {
                    return Ok(None);
                }
                return Err(RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::Metadata,
                    paths.metadata(),
                    error.to_string(),
                ));
            }
        };
        let mut bytes = Vec::new();
        File::from(file).read_to_end(&mut bytes).map_err(|error| {
            RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Metadata,
                paths.metadata(),
                error.to_string(),
            )
        })?;
        serde_json::from_slice(&bytes).map(Some).map_err(|error| {
            RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Metadata,
                paths.metadata(),
                error.to_string(),
            )
        })
    }
}

/// Owns the exclusive advisory lease for one project runtime.
///
/// Dropping the value releases the advisory lock but preserves its inode for
/// the next owner.
#[derive(Debug)]
pub struct RuntimeLease {
    paths: RuntimePaths,
    _lock: File,
}

/// Removes the socket directory once nothing is bound in it, so a stopped
/// server leaves nothing behind in the runtime directory.
impl Drop for RuntimeLease {
    fn drop(&mut self) {
        let _removed = fs::remove_dir(self.paths.socket_dir());
        let _unlocked = flock(&self._lock, FlockOperation::Unlock);
    }
}

impl RuntimeLease {
    /// Creates owner-only state and acquires its nonblocking exclusive lease.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLifecycleError`] when state cannot be prepared, the
    /// lease entry is unsafe, or another owner holds its advisory lock.
    pub fn acquire(paths: RuntimePaths) -> Result<Self, RuntimeLifecycleError> {
        prepare_runtime_state(paths.state_dir())?;
        sweep_shell_locks(paths.state_dir());
        prepare_socket_dir(&paths)?;
        let flags = OFlags::RDWR | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOFOLLOW;
        let mode = Mode::RUSR | Mode::WUSR;
        let lock = open(paths.lock(), flags, mode).map_err(|error| {
            RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Lease,
                paths.lock(),
                error.to_string(),
            )
        })?;
        let lock = File::from(lock);
        let result = flock(&lock, FlockOperation::NonBlockingLockExclusive);
        let Ok(()) = result else {
            let error = result.expect_err("the let-else observed a lease error");
            let kind = if error == rustix::io::Errno::WOULDBLOCK {
                RuntimeLifecycleErrorKind::LeaseHeld
            } else {
                RuntimeLifecycleErrorKind::Lease
            };
            return Err(RuntimeLifecycleError::new(
                kind,
                paths.lock(),
                error.to_string(),
            ));
        };
        lock.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| {
                RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::Lease,
                    paths.lock(),
                    error.to_string(),
                )
            })?;
        Ok(Self { paths, _lock: lock })
    }

    /// Atomically replaces owner metadata through an owner-only sibling file.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLifecycleError`] when the document does not describe
    /// these lifecycle paths or cannot be durably replaced.
    pub fn write_metadata(&self, metadata: &RuntimeMetadata) -> Result<(), RuntimeLifecycleError> {
        if metadata.state_dir != self.paths.state_dir() || metadata.socket != self.paths.socket() {
            return Err(RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Metadata,
                self.paths.metadata(),
                "owner metadata does not match the held lifecycle paths",
            ));
        }
        write_runtime_metadata(&self.paths, metadata)
    }

    /// Removes the lifecycle socket only when proven stale while this lease
    /// is held. A live socket, regular file, symlink, or ambiguous
    /// connection error preserves the entry.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLifecycleError`] when the entry is occupied, live,
    /// cannot be inspected, or cannot be removed.
    pub fn reconcile_stale_sockets(
        &self,
    ) -> Result<RuntimeSocketReconciliation, RuntimeLifecycleError> {
        let runtime = inspect_runtime_socket(self.paths.socket())?;
        let runtime = reconcile_runtime_socket(self.paths.socket(), runtime)?;
        Ok(RuntimeSocketReconciliation { runtime })
    }

    /// Removes metadata only when it still names this ownership lifetime.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLifecycleError`] when metadata is unsafe, unreadable,
    /// or cannot be removed. A missing or replaced document is preserved.
    pub fn remove_metadata(&self, instance_id: &str) -> Result<bool, RuntimeLifecycleError> {
        let Some(metadata) = RuntimeMetadata::read(&self.paths)? else {
            return Ok(false);
        };
        if metadata.instance_id != instance_id {
            return Ok(false);
        }
        fs::remove_file(self.paths.metadata()).map_err(|error| {
            RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Metadata,
                self.paths.metadata(),
                error.to_string(),
            )
        })?;
        Ok(true)
    }

    /// Removes an ownerless regular metadata entry while this lease is held.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeLifecycleError`] when the entry is not a regular file,
    /// cannot be inspected, or cannot be removed.
    pub fn remove_stale_metadata(&self) -> Result<bool, RuntimeLifecycleError> {
        let metadata = match fs::symlink_metadata(self.paths.metadata()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::Metadata,
                    self.paths.metadata(),
                    error.to_string(),
                ));
            }
        };
        if !metadata.file_type().is_file() {
            return Err(RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Metadata,
                self.paths.metadata(),
                "stale metadata is not a regular file",
            ));
        }
        fs::remove_file(self.paths.metadata()).map_err(|error| {
            RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::Metadata,
                self.paths.metadata(),
                error.to_string(),
            )
        })?;
        Ok(true)
    }
}

fn prepare_runtime_state(state_dir: &Path) -> Result<(), RuntimeLifecycleError> {
    match fs::symlink_metadata(state_dir) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Ok(());
            }
            if metadata.file_type().is_symlink() {
                let target = fs::metadata(state_dir).map_err(|error| {
                    RuntimeLifecycleError::new(
                        RuntimeLifecycleErrorKind::StateDirectory,
                        state_dir,
                        error.to_string(),
                    )
                })?;
                if target.is_dir() {
                    return Ok(());
                }
            }
            Err(RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::StateDirectory,
                state_dir,
                "the runtime state path is not a directory",
            ))
        }
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::StateDirectory,
                    state_dir,
                    error.to_string(),
                ));
            }
            fs::create_dir_all(state_dir).map_err(|error| {
                RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::StateDirectory,
                    state_dir,
                    error.to_string(),
                )
            })?;
            fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700)).map_err(|error| {
                RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::StateDirectory,
                    state_dir,
                    error.to_string(),
                )
            })
        }
    }
}

/// Removes the per-shell turn locks whose owning shell is gone.
///
/// A bound shell holds an advisory lock on `shell-<key>.lock` while it runs
/// a turn and leaves the file behind when it exits, so the state directory
/// collects one file per shell that ever ran a turn. A lock nobody holds is
/// taken and removed here; one still held is left alone. A shell opening
/// the same path in that brief window has its turn refused once, exactly as
/// it would while another turn runs.
fn sweep_shell_locks(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with("shell-") && name.ends_with(".lock")) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(file) = fs::OpenOptions::new().write(true).open(entry.path()) else {
            continue;
        };
        if flock(&file, FlockOperation::NonBlockingLockExclusive).is_err() {
            continue;
        }
        let _removed = fs::remove_file(entry.path());
    }
}

fn write_runtime_metadata(
    paths: &RuntimePaths,
    metadata: &RuntimeMetadata,
) -> Result<(), RuntimeLifecycleError> {
    let temporary = paths.state_dir().join(RUNTIME_METADATA_TEMP_NAME);
    let flags =
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mode = Mode::RUSR | Mode::WUSR;
    let file = open(&temporary, flags, mode).map_err(|error| {
        RuntimeLifecycleError::new(
            RuntimeLifecycleErrorKind::Metadata,
            &temporary,
            error.to_string(),
        )
    })?;
    let mut file = File::from(file);
    let result = write_runtime_metadata_file(&temporary, &mut file, metadata);
    if let Err(error) = result {
        let _cleanup = fs::remove_file(&temporary);
        return Err(error);
    }
    drop(file);
    let result = fs::rename(&temporary, paths.metadata());
    let Ok(()) = result else {
        let error = result.expect_err("the let-else observed a metadata rename error");
        let _cleanup = fs::remove_file(&temporary);
        return Err(RuntimeLifecycleError::new(
            RuntimeLifecycleErrorKind::Metadata,
            paths.metadata(),
            error.to_string(),
        ));
    };
    let directory = File::open(paths.state_dir()).map_err(|error| {
        RuntimeLifecycleError::new(
            RuntimeLifecycleErrorKind::Metadata,
            paths.state_dir(),
            error.to_string(),
        )
    })?;
    directory.sync_all().map_err(|error| {
        RuntimeLifecycleError::new(
            RuntimeLifecycleErrorKind::Metadata,
            paths.state_dir(),
            error.to_string(),
        )
    })
}

fn write_runtime_metadata_file(
    path: &Path,
    file: &mut File,
    metadata: &RuntimeMetadata,
) -> Result<(), RuntimeLifecycleError> {
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| {
            RuntimeLifecycleError::new(RuntimeLifecycleErrorKind::Metadata, path, error.to_string())
        })?;
    file.seek(SeekFrom::Start(0)).map_err(|error| {
        RuntimeLifecycleError::new(RuntimeLifecycleErrorKind::Metadata, path, error.to_string())
    })?;
    serde_json::to_writer(&mut *file, metadata).map_err(|error| {
        RuntimeLifecycleError::new(RuntimeLifecycleErrorKind::Metadata, path, error.to_string())
    })?;
    file.write_all(b"\n").map_err(|error| {
        RuntimeLifecycleError::new(RuntimeLifecycleErrorKind::Metadata, path, error.to_string())
    })?;
    file.sync_all().map_err(|error| {
        RuntimeLifecycleError::new(RuntimeLifecycleErrorKind::Metadata, path, error.to_string())
    })
}

#[cfg(test)]
mod lease_tests {
    use super::{RuntimeLease, RuntimePaths};

    #[test]
    fn release_does_not_wait_for_an_inherited_descriptor_to_close() {
        let temporary = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(temporary.path());
        let lease = RuntimeLease::acquire(paths.clone()).unwrap();
        let inherited = lease._lock.try_clone().unwrap();
        drop(lease);
        let replacement = RuntimeLease::acquire(paths).unwrap();
        drop(inherited);
        drop(replacement);
    }
}
