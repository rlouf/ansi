//! How a lifecycle operation fails: a stable reason a client can match on,
//! the path it concerns, and what the operating system said.

use std::fmt;
use std::path::{Path, PathBuf};

/// Classifies one native runtime lifecycle failure.
///
/// # Examples
///
/// ```
/// let kind = ansi_frontend::runtime_services::RuntimeLifecycleErrorKind::LeaseHeld;
/// assert_eq!(kind.reason(), "lease_held");
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeLifecycleErrorKind {
    /// The state directory cannot be created or inspected safely.
    StateDirectory,
    /// The socket directory cannot be created or is not owner-only.
    SocketDirectory,
    /// The persistent lease file cannot be opened or locked.
    Lease,
    /// Another process currently owns the lifecycle lease.
    LeaseHeld,
    /// Owner metadata cannot be encoded, committed, or read.
    Metadata,
    /// A lifecycle socket path contains a non-socket entry.
    SocketOccupied,
    /// A lifecycle socket accepts connections without this lease owner.
    SocketLive,
    /// A lifecycle socket cannot be inspected safely.
    SocketInspect,
    /// A proven stale lifecycle socket cannot be removed.
    SocketCleanup,
}

impl RuntimeLifecycleErrorKind {
    /// Returns the stable machine-readable failure reason.
    pub fn reason(self) -> &'static str {
        match self {
            RuntimeLifecycleErrorKind::StateDirectory => "state_directory",
            RuntimeLifecycleErrorKind::SocketDirectory => "socket_directory",
            RuntimeLifecycleErrorKind::Lease => "lease",
            RuntimeLifecycleErrorKind::LeaseHeld => "lease_held",
            RuntimeLifecycleErrorKind::Metadata => "metadata",
            RuntimeLifecycleErrorKind::SocketOccupied => "socket_occupied",
            RuntimeLifecycleErrorKind::SocketLive => "socket_live",
            RuntimeLifecycleErrorKind::SocketInspect => "socket_inspect",
            RuntimeLifecycleErrorKind::SocketCleanup => "socket_cleanup",
        }
    }
}

/// Reports why a runtime lease, metadata, or stale socket operation failed.
#[derive(Debug)]
pub struct RuntimeLifecycleError {
    kind: RuntimeLifecycleErrorKind,
    path: PathBuf,
    detail: String,
}

impl RuntimeLifecycleError {
    pub(super) fn new(
        kind: RuntimeLifecycleErrorKind,
        path: &Path,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            path: path.to_path_buf(),
            detail: detail.into(),
        }
    }

    /// Returns the structured lifecycle failure class.
    pub fn kind(&self) -> RuntimeLifecycleErrorKind {
        self.kind
    }

    /// Returns the stable machine-readable failure reason.
    pub fn reason(&self) -> &'static str {
        self.kind.reason()
    }
}

impl fmt::Display for RuntimeLifecycleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} at '{}': {}",
            self.reason(),
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for RuntimeLifecycleError {}
