//! Opaque references and revisions used by the semantic action machine.

use std::error::Error;
use std::fmt;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

/// Stable identity of one file known to the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileId(u64);

impl FileId {
    /// Creates a file identity assigned by a world implementation.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the opaque numeric identity.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for FileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Model-selectable reference to a file known by the runtime.
///
/// Serializes as the bare identity so it can key JSON maps such as the
/// action domain; the struct exists only to keep the type distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FileRef {
    id: FileId,
}

impl FileRef {
    /// Creates a reference from a world-assigned identity.
    #[must_use]
    pub const fn new(id: FileId) -> Self {
        Self { id }
    }

    /// Returns the referenced file identity.
    #[must_use]
    pub const fn id(self) -> FileId {
        self.id
    }
}

impl fmt::Display for FileRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "file:{}", self.id)
    }
}

/// Immutable revision of one file's contents.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Revision(String);

impl Revision {
    /// Creates an opaque file revision, commonly from a content hash.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the opaque revision value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Revision of the complete workspace state used to scope evidence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceRevision(String);

impl WorkspaceRevision {
    /// Creates an opaque workspace revision.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the opaque revision value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkspaceRevision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Normalized workspace-relative path accepted from a model-visible surface.
///
/// The surface lowers whatever the model wrote into this form exactly once;
/// afterwards every consumer can rely on the invariants without re-checking:
/// nonempty, relative, no root or Windows prefix, no `.` or `..` components,
/// no NUL bytes, and no redundant separators. The invariants are enforced on
/// construction and again on deserialization so a persisted or replayed
/// action cannot smuggle a traversal past the sandbox.
///
/// # Examples
///
/// ```
/// use ansi::semantic::refs::{WorkspacePath, WorkspacePathError};
///
/// let path = WorkspacePath::new("src/main.rs").unwrap();
/// assert_eq!(path.as_path().to_str(), Some("src/main.rs"));
/// assert_eq!(
///     WorkspacePath::new("../secret").unwrap_err(),
///     WorkspacePathError::ParentDirectory
/// );
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct WorkspacePath(PathBuf);

impl WorkspacePath {
    /// Validates a path that must already be in normalized relative form.
    ///
    /// # Errors
    ///
    /// Returns [`WorkspacePathError`] describing the first violated invariant.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, WorkspacePathError> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(WorkspacePathError::Empty);
        }
        if path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(WorkspacePathError::ContainsNul);
        }
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => normalized.push(part),
                Component::RootDir | Component::Prefix(_) => {
                    return Err(WorkspacePathError::Absolute);
                }
                Component::ParentDir => return Err(WorkspacePathError::ParentDirectory),
                Component::CurDir => return Err(WorkspacePathError::CurrentDirectory),
            }
        }
        if normalized.as_os_str() != path.as_os_str() {
            return Err(WorkspacePathError::NotNormalized);
        }
        Ok(Self(normalized))
    }

    /// Returns the validated relative path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Consumes the wrapper and returns the validated relative path.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl Deref for WorkspacePath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for WorkspacePath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for WorkspacePath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(formatter)
    }
}

impl<'de> Deserialize<'de> for WorkspacePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let path = PathBuf::deserialize(deserializer)?;
        Self::new(path).map_err(serde::de::Error::custom)
    }
}

/// Reports which [`WorkspacePath`] invariant a candidate path violates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspacePathError {
    /// The path has no components.
    Empty,
    /// The path contains a NUL byte and can never name a file.
    ContainsNul,
    /// The path starts at a filesystem root or a Windows prefix.
    Absolute,
    /// The path contains a `..` component.
    ParentDirectory,
    /// The path contains a `.` component.
    CurrentDirectory,
    /// The path contains redundant separators or a trailing separator.
    NotNormalized,
}

impl fmt::Display for WorkspacePathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("workspace path cannot be empty"),
            Self::ContainsNul => formatter.write_str("workspace path cannot contain NUL"),
            Self::Absolute => formatter.write_str("workspace path must be relative"),
            Self::ParentDirectory => {
                formatter.write_str("workspace path cannot contain a `..` component")
            }
            Self::CurrentDirectory => {
                formatter.write_str("workspace path cannot contain a `.` component")
            }
            Self::NotNormalized => formatter.write_str("workspace path must be normalized"),
        }
    }
}

impl Error for WorkspacePathError {}

#[cfg(test)]
mod tests {
    use super::{WorkspacePath, WorkspacePathError};

    #[test]
    fn workspace_path_accepts_normalized_relative_paths() {
        for accepted in ["file.txt", "src/main.rs", "a/b/c", ".hidden", "..dots/x"] {
            let path = WorkspacePath::new(accepted).unwrap();
            assert_eq!(path.as_path().to_str(), Some(accepted));
        }
    }

    #[test]
    fn workspace_path_rejects_every_escape_and_unnormalized_form() {
        let cases = [
            ("", WorkspacePathError::Empty),
            ("/etc/passwd", WorkspacePathError::Absolute),
            ("../secret", WorkspacePathError::ParentDirectory),
            ("src/../secret", WorkspacePathError::ParentDirectory),
            ("./src/main.rs", WorkspacePathError::CurrentDirectory),
            ("src/./main.rs", WorkspacePathError::NotNormalized),
            ("src//main.rs", WorkspacePathError::NotNormalized),
            ("src/", WorkspacePathError::NotNormalized),
            ("a\0b", WorkspacePathError::ContainsNul),
        ];
        for (candidate, expected) in cases {
            assert_eq!(
                WorkspacePath::new(candidate).unwrap_err(),
                expected,
                "{candidate:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn workspace_path_rejects_windows_prefixes() {
        assert_eq!(
            WorkspacePath::new("C:\\workspace\\file.txt").unwrap_err(),
            WorkspacePathError::Absolute
        );
        assert_eq!(
            WorkspacePath::new("C:file.txt").unwrap_err(),
            WorkspacePathError::Absolute
        );
    }

    #[test]
    fn workspace_path_deserialization_enforces_the_same_invariants() {
        let accepted: WorkspacePath = serde_json::from_str("\"src/main.rs\"").unwrap();
        assert_eq!(accepted, WorkspacePath::new("src/main.rs").unwrap());
        for rejected in ["\"../secret\"", "\"/etc/passwd\"", "\"\"", "\"src//x\""] {
            assert!(
                serde_json::from_str::<WorkspacePath>(rejected).is_err(),
                "{rejected}"
            );
        }
        assert_eq!(serde_json::to_string(&accepted).unwrap(), "\"src/main.rs\"");
    }
}
