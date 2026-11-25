//! Typed error boundary for `ansi learn` friction extraction, watermarks,
//! and copy-on-write staging.

use std::fmt;

/// Failures produced while reading friction traces, persisting watermarks,
/// or staging/landing learned agent changes.
#[derive(Debug)]
pub enum LearnError {
    /// Filesystem I/O failed.
    Io {
        /// Operation description.
        context: String,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// JSON encoding or decoding failed.
    Json {
        /// Operation description.
        context: String,
        /// Underlying JSON error.
        source: serde_json::Error,
    },
    /// Journal query failed.
    Dispatch(ansi_dispatch::DispatchError),
    /// Copy-on-write staging or landing failed.
    Worktree(ansi_worktree::WorktreeError),
    /// Caller-supplied selector, slug, or duration is invalid.
    InvalidInput(String),
    /// User-global target requires `HOME`, which is unset.
    MissingHome,
}

impl LearnError {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for LearnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Json { context, source } => write!(f, "{context}: {source}"),
            Self::Dispatch(error) => write!(f, "{error}"),
            Self::Worktree(error) => write!(f, "{error}"),
            Self::InvalidInput(message) => f.write_str(message),
            Self::MissingHome => {
                f.write_str("HOME is not set; specify --agent to evolve a workspace agent")
            }
        }
    }
}

impl std::error::Error for LearnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::Dispatch(error) => Some(error),
            Self::Worktree(error) => Some(error),
            Self::InvalidInput(_) | Self::MissingHome => None,
        }
    }
}

impl From<ansi_dispatch::DispatchError> for LearnError {
    fn from(error: ansi_dispatch::DispatchError) -> Self {
        Self::Dispatch(error)
    }
}

impl From<ansi_worktree::WorktreeError> for LearnError {
    fn from(error: ansi_worktree::WorktreeError) -> Self {
        Self::Worktree(error)
    }
}
