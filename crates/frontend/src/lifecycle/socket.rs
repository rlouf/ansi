//! Deciding whether a socket left at the runtime's path is stale.
//!
//! A socket that refuses connections belonged to a runtime that is gone and
//! may be removed; anything else, a live socket, a regular file, or an
//! ambiguous error, is left alone, so a new owner never unlinks a live
//! runtime's endpoint.

use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;

use super::{RuntimeLifecycleError, RuntimeLifecycleErrorKind};

///
/// # Examples
///
/// ```
/// let disposition = ansi_frontend::runtime_services::RuntimeSocketDisposition::Missing;
/// assert_eq!(disposition, ansi_frontend::runtime_services::RuntimeSocketDisposition::Missing);
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeSocketDisposition {
    /// No filesystem entry existed.
    Missing,
    /// A Unix socket that refused connections was removed.
    RemovedStale,
}

/// Reports stale reconciliation for both lifecycle endpoints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeSocketReconciliation {
    /// Reports the runtime socket's disposition.
    pub runtime: RuntimeSocketDisposition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RuntimeSocketInspection {
    Missing,
    Stale,
}

pub(super) fn inspect_runtime_socket(
    path: &Path,
) -> Result<RuntimeSocketInspection, RuntimeLifecycleError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(RuntimeSocketInspection::Missing);
            }
            return Err(RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::SocketInspect,
                path,
                error.to_string(),
            ));
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(RuntimeLifecycleError::new(
            RuntimeLifecycleErrorKind::SocketOccupied,
            path,
            "the lifecycle socket path contains a non-socket entry",
        ));
    }
    match UnixStream::connect(path) {
        Ok(stream) => {
            drop(stream);
            Err(RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::SocketLive,
                path,
                "the lifecycle socket accepts connections",
            ))
        }
        Err(error) => {
            let kind = error.kind();
            if kind == io::ErrorKind::ConnectionRefused {
                return Ok(RuntimeSocketInspection::Stale);
            }
            if kind == io::ErrorKind::NotFound {
                return Ok(RuntimeSocketInspection::Missing);
            }
            Err(RuntimeLifecycleError::new(
                RuntimeLifecycleErrorKind::SocketInspect,
                path,
                error.to_string(),
            ))
        }
    }
}

pub(super) fn reconcile_runtime_socket(
    path: &Path,
    inspection: RuntimeSocketInspection,
) -> Result<RuntimeSocketDisposition, RuntimeLifecycleError> {
    match inspection {
        RuntimeSocketInspection::Missing => Ok(RuntimeSocketDisposition::Missing),
        RuntimeSocketInspection::Stale => {
            fs::remove_file(path).map_err(|error| {
                RuntimeLifecycleError::new(
                    RuntimeLifecycleErrorKind::SocketCleanup,
                    path,
                    error.to_string(),
                )
            })?;
            Ok(RuntimeSocketDisposition::RemovedStale)
        }
    }
}
