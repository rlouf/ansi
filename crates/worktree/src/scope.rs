//! Validates changed workspace paths against an agent's declared write scope.
//!
//! Keeping scope checking separate from Git delivery guarantees an agent's
//! path constraints are enforced identically whether its changes are kept in a
//! worktree, cherry-picked onto a target branch, or pushed to a branch.

use crate::WorktreeError;
use crate::glob::GlobPattern;

/// Restricts which repository-relative paths an isolated run may modify.
///
/// # Examples
///
/// ```
/// use ansi_worktree::WriteScope;
///
/// let scope = WriteScope::paths(["docs/**/*.md", "README.md"])?;
/// scope.validate_paths(&["docs/guide/intro.md", "README.md"])?;
/// assert!(scope.validate_paths(&["src/main.rs"]).is_err());
/// # Ok::<(), ansi_worktree::WorktreeError>(())
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WriteScope {
    /// Rejects every modified, added, deleted, or untracked path.
    ReadOnly,
    /// Allows changes only to paths matching at least one compiled glob pattern.
    Paths(Vec<CompiledPattern>),
}

/// Holds one validated glob pattern inside [`WriteScope`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompiledPattern(GlobPattern);

impl CompiledPattern {
    /// Returns the normalized repository-relative glob string.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl WriteScope {
    /// Constructs a read-only scope that forbids all workspace edits.
    pub fn read_only() -> Self {
        Self::ReadOnly
    }

    /// Constructs a scope allowing edits only to paths matching `patterns`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] when `patterns` is empty or any pattern is
    /// malformed, absolute, or traverses above the repository root.
    pub fn paths<I, S>(patterns: I) -> Result<Self, WorktreeError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut compiled = Vec::new();
        for pattern in patterns {
            compiled.push(CompiledPattern(GlobPattern::parse(pattern.as_ref())?));
        }
        if compiled.is_empty() {
            return Err(WorktreeError::invalid_scope(
                "write scope requires at least one path pattern or ReadOnly",
            ));
        }
        Ok(Self::Paths(compiled))
    }

    /// Returns whether `path` is permitted by this scope.
    pub fn allows(&self, path: &str) -> bool {
        match self {
            Self::ReadOnly => false,
            Self::Paths(patterns) => patterns.iter().any(|pattern| pattern.0.matches(path)),
        }
    }

    /// Validates every changed repository-relative path against this scope.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] with [`WorktreeErrorKind::OutOfScope`] naming
    /// every violating path in sorted order.
    ///
    /// [`WorktreeErrorKind::OutOfScope`]: crate::WorktreeErrorKind::OutOfScope
    pub fn validate_paths<I, S>(&self, paths: I) -> Result<(), WorktreeError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut violations = Vec::new();
        for path in paths {
            let path = path.as_ref();
            if !self.allows(path) {
                violations.push(path.to_owned());
            }
        }
        if violations.is_empty() {
            return Ok(());
        }
        violations.sort();
        violations.dedup();
        Err(WorktreeError::out_of_scope(violations))
    }
}
