//! Why durable session state could not be used, classified so a user
//! interface can react to the kind rather than read the message.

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
    /// A delegated turn asked a question this process cannot answer; a
    /// person must attach to the session to respond.
    NeedsInput,
}

/// Reports invalid, unavailable, or unreadable durable session state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionError {
    kind: SessionErrorKind,
    message: String,
}

impl SessionError {
    /// A failure of `kind`, described by `message`.
    pub fn new(kind: SessionErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The selected session, turn, or object does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::NotFound, message)
    }

    /// Storage or the runtime failed to read or write.
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Io, message)
    }

    /// The operation is invalid for the session's state.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::Invalid, message)
    }

    /// A delegated turn needs a person's answer.
    pub fn needs_input(message: impl Into<String>) -> Self {
        Self::new(SessionErrorKind::NeedsInput, message)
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
