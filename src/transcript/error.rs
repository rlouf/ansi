use std::error::Error;
use std::fmt;

/// Classifies why durable session state could not be used.
///
/// The kind is what callers react to: a conflict can be retried, a held lease
/// can be waited on, a missing session can be offered to the user, and a
/// corrupt or unsupported store must stop the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionErrorKind {
    /// Another writer changed the same durable state concurrently.
    Conflict,
    /// Durable state is present but inconsistent with its own invariants.
    Corrupt,
    /// The selected session, branch, or object does not exist.
    NotFound,
    /// Another writer holds the session lease, or this writer lost it.
    LeaseHeld,
    /// The store was written by an unsupported ansi format.
    Version,
    /// The underlying storage failed to read or write.
    Io,
    /// The requested operation is invalid for the current session state.
    Invalid,
}

/// Reports invalid, unavailable, or unreadable durable session state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionError {
    kind: SessionErrorKind,
    message: String,
}

impl SessionError {
    pub(crate) fn new(kind: SessionErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Conflict, message)
    }

    pub(crate) fn corrupt(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Corrupt, message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::NotFound, message)
    }

    pub(crate) fn lease_held(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::LeaseHeld, message)
    }

    pub(crate) fn version(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Version, message)
    }

    pub(crate) fn io(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Io, message)
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Invalid, message)
    }

    /// Returns the classification callers react to.
    #[must_use]
    pub const fn kind(&self) -> SessionErrorKind {
        self.kind
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for SessionError {}
