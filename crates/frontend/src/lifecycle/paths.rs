//! Where a runtime keeps its state and its socket.
//!
//! The state directory holds what outlives a process; the socket lives in a
//! short per-user directory keyed by that state directory, because a Unix
//! socket path is capped near a hundred bytes. Deriving every path in one
//! place is what lets a server and its clients agree on them.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use super::{RuntimeLifecycleError, RuntimeLifecycleErrorKind};

const RUNTIME_LOCK_NAME: &str = "runtime.lock";
const RUNTIME_METADATA_NAME: &str = "runtime.json";
const RUNTIME_SOCKET_NAME: &str = "runtime.sock";
const RUNTIME_LOG_NAME: &str = "runtime.log";
const ACTIVE_PROJECT_NAME: &str = "active-project.json";
const RELEASE_LIST_NAME: &str = "releases.json";
const DISPATCH_DATABASE_NAME: &str = "ansi.sqlite";

/// Contains every path owned by the runtime lifecycle.
///
/// Durable state lives in the state directory. The two sockets live in a
/// short per-user runtime directory keyed by the state directory, because a
/// Unix socket path is capped near a hundred bytes and a database under a
/// deep path could otherwise never be served. Clients learn the socket paths
/// from the owner metadata rather than deriving them.
///
/// # Examples
///
/// ```
/// let paths = ansi_frontend::runtime_services::RuntimePaths::new("/tmp/project/.ansi");
/// assert_eq!(paths.dispatch(), std::path::Path::new("/tmp/project/.ansi/ansi.sqlite"));
/// assert_eq!(paths.socket().parent(), Some(paths.socket_dir()));
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimePaths {
    state_dir: PathBuf,
    lock: PathBuf,
    metadata: PathBuf,
    socket_dir: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    active_project: PathBuf,
    releases: PathBuf,
    dispatch: PathBuf,
}

impl RuntimePaths {
    /// Gives independently selected databases distinct runtime owners and sockets.
    ///
    /// # Examples
    ///
    /// ```
    /// let paths = ansi_frontend::runtime_services::RuntimePaths::for_database("state.sqlite")?;
    /// assert!(paths.dispatch().is_absolute());
    /// assert!(paths.dispatch().ends_with("state.sqlite"));
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] when the database cannot be resolved to an absolute path.
    pub fn for_database(database: impl AsRef<Path>) -> io::Result<Self> {
        let database = resolved_state_dir(&std::path::absolute(database)?);
        let directory = database
            .parent()
            .ok_or_else(|| io::Error::other("the database has no parent directory"))?;
        let mut paths =
            if database.file_name() == Some(std::ffi::OsStr::new(DISPATCH_DATABASE_NAME)) {
                Self::new(directory)
            } else {
                let identity = blake3::hash(database.as_os_str().as_encoded_bytes()).to_hex();
                Self::new(directory.join(format!(".ansi-runtime-{}", &identity[..16])))
            };
        paths.dispatch = database;
        Ok(paths)
    }

    /// Derives lifecycle entries beneath one resolved state directory.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let state_dir = state_dir.as_ref().to_path_buf();
        let socket_dir = socket_dir(&state_dir);
        Self {
            lock: state_dir.join(RUNTIME_LOCK_NAME),
            metadata: state_dir.join(RUNTIME_METADATA_NAME),
            socket: socket_dir.join(RUNTIME_SOCKET_NAME),
            log: state_dir.join(RUNTIME_LOG_NAME),
            active_project: state_dir.join(ACTIVE_PROJECT_NAME),
            releases: state_dir.join(RELEASE_LIST_NAME),
            dispatch: state_dir.join(DISPATCH_DATABASE_NAME),
            state_dir,
            socket_dir,
        }
    }

    /// Returns the directory containing native runtime state.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Returns the owner-only directory holding both lifecycle sockets.
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// Returns the persistent advisory-lock path.
    pub fn lock(&self) -> &Path {
        &self.lock
    }

    /// Returns the atomically replaced owner-metadata path.
    pub fn metadata(&self) -> &Path {
        &self.metadata
    }

    /// Returns the runtime's socket: its namespace, served over 9P, where a
    /// client attaches by session id to read and steer a session through
    /// the same files the session's own shell sees, or by no name to reach
    /// the runtime's journal, project, and controls.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Returns the detached-runtime diagnostics path.
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// Returns the atomically replaced active project revision document.
    pub fn active_project(&self) -> &Path {
        &self.active_project
    }

    /// Returns the atomically replaced list of the releases that served the
    /// store.
    pub fn releases(&self) -> &Path {
        &self.releases
    }

    /// Returns the durable native Dispatch database path.
    pub fn dispatch(&self) -> &Path {
        &self.dispatch
    }
}

/// Keys the socket directory by the state directory it serves, so a
/// restarted server finds its own stale sockets and two databases never share
/// sockets. The directory sits under the per-user runtime directory, which is
/// short on every platform where the state directory might not be.
fn socket_dir(state_dir: &Path) -> PathBuf {
    let resolved = resolved_state_dir(state_dir);
    let key = blake3::hash(resolved.as_os_str().as_encoded_bytes()).to_hex();
    runtime_dir().join(format!("ansi-{}", &key[..16]))
}

/// Resolves the state directory the same way before and after it exists, so
/// the server that creates it and the clients that find it agree on the key.
fn resolved_state_dir(state_dir: &Path) -> PathBuf {
    let mut current = state_dir.to_path_buf();
    if current.is_relative()
        && let Ok(working_directory) = std::env::current_dir()
    {
        current = working_directory.join(current);
    }
    let mut missing = Vec::new();
    loop {
        if let Ok(mut resolved) = fs::canonicalize(&current) {
            for component in missing.iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        let (Some(name), Some(parent)) = (current.file_name(), current.parent()) else {
            return state_dir.to_path_buf();
        };
        missing.push(name.to_os_string());
        current = parent.to_path_buf();
    }
}

pub fn runtime_dir() -> PathBuf {
    for variable in ["XDG_RUNTIME_DIR", "TMPDIR"] {
        if let Some(directory) = std::env::var_os(variable)
            && !directory.is_empty()
        {
            return PathBuf::from(directory);
        }
    }
    PathBuf::from("/tmp")
}

/// Creates the socket directory and refuses one this user does not own or
/// that others can enter, since the runtime directory may be shared.
pub fn prepare_socket_dir(paths: &RuntimePaths) -> Result<(), RuntimeLifecycleError> {
    let directory = paths.socket_dir();
    let socket_error = |message: String| {
        RuntimeLifecycleError::new(
            RuntimeLifecycleErrorKind::SocketDirectory,
            directory,
            message,
        )
    };
    fs::create_dir_all(directory).map_err(|error| socket_error(error.to_string()))?;
    let metadata =
        fs::symlink_metadata(directory).map_err(|error| socket_error(error.to_string()))?;
    if !metadata.is_dir() {
        return Err(socket_error(
            "the socket path is not a directory".to_owned(),
        ));
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(socket_error(
            "the socket directory belongs to another user".to_owned(),
        ));
    }
    if metadata.permissions().mode() & 0o777 != 0o700 {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| socket_error(error.to_string()))?;
    }
    Ok(())
}
