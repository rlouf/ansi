use std::error::Error;
use std::fmt;

/// Classifies why durable session state could not be used.
///
/// The kind is what callers react to: a missing session can be offered to
/// the user, an invalid request can be corrected, and a storage failure must
/// stop the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionErrorKind {
    /// The selected session, turn, or object does not exist.
    NotFound,
    /// The underlying storage or runtime failed to read or write.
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

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::NotFound, message)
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
