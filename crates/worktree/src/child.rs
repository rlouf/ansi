//! A delegated child's workspace: the snapshot of the parent's tree it starts
//! from (including dirty edits and non-ignored untracked files), and the
//! changes it made since, read through Git.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git;
use crate::{WorktreeError, WorktreeErrorKind};

/// Retains a delegated child's input baseline independently of the parent's index.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ChildWorkspace {
    /// Identifies the original repository for inspection and explicit merging.
    pub repository: PathBuf,
    /// Preserves the parent's committed baseline before snapshotting.
    pub original_head: String,
    /// Identifies the actual tracked and non-ignored input given to the child.
    pub input_snapshot: String,
    /// Keeps completed work addressable without automatically merging it.
    pub branch: String,
    /// Isolates the child's edits from the invoking tree.
    pub directory: PathBuf,
    /// Preserves the invoking subdirectory within the child's tree.
    pub cwd: PathBuf,
}

impl ChildWorkspace {
    /// Summarizes tracked diff stats and untracked files created by the child
    /// relative to `input_snapshot`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] when Git cannot inspect the worktree.
    pub fn changes(&self) -> Result<Value, WorktreeError> {
        let stat = git::run(
            &self.directory,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                &self.input_snapshot,
                "--",
            ],
            None,
        )?;
        let untracked = git::run(
            &self.directory,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
        )?;
        let files: Vec<&str> = untracked
            .split('\0')
            .filter(|path| !path.is_empty())
            .take(100)
            .collect();
        Ok(json!({
            "relative_to": self.input_snapshot,
            "tracked_stat": stat.chars().take(4_000).collect::<String>(),
            "untracked": files,
        }))
    }

    /// Snapshots the invoking repository (including dirty edits and non-ignored
    /// untracked files) into an isolated worktree without modifying the parent's
    /// index or working tree.
    ///
    /// The resulting worktree is retained; edits are measured against
    /// `input_snapshot`, not `original_head`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] for non-repositories, unborn or unfinished Git
    /// operations, sparse checkouts, submodules, existing destinations, invalid
    /// branch names, or Git failures.
    pub fn snapshot(cwd: &Path, directory: &Path, branch: &str) -> Result<Self, WorktreeError> {
        let cwd = fs::canonicalize(cwd)?;
        let repository =
            git::run(&cwd, &["rev-parse", "--show-toplevel"], None).map_err(|error| {
                WorktreeError::precondition(format!(
                    "delegation requires a Git repository: {error}"
                ))
            })?;
        let repository = fs::canonicalize(repository)?;
        let original_head = git::run(&repository, &["rev-parse", "--verify", "HEAD"], None)
            .map_err(|error| {
                WorktreeError::precondition(format!(
                    "delegation requires a committed HEAD: {error}"
                ))
            })?;
        git::ensure_clean_repository_state(&repository, "snapshot")?;
        if fs::symlink_metadata(directory).is_ok() {
            return Err(WorktreeError::precondition(
                "the delegated worktree destination already exists",
            ));
        }
        git::validate_branch_name(&repository, branch)?;
        let temporary = tempfile::tempdir()?;
        let index = temporary.path().join("index");
        git::run(&repository, &["read-tree", "HEAD"], Some(&index))?;
        git::run(&repository, &["add", "--all", "--", "."], Some(&index))?;
        let tree = git::run(&repository, &["write-tree"], Some(&index))?;
        let input_snapshot = git::run(
            &repository,
            &[
                "commit-tree",
                &tree,
                "-p",
                &original_head,
                "-m",
                "ansi job input snapshot",
            ],
            Some(&index),
        )?;
        let directory = std::path::absolute(directory)?;
        let destination = directory.to_str().ok_or_else(|| {
            WorktreeError::new(
                WorktreeErrorKind::Io,
                "the worktree path must be valid UTF-8",
            )
        })?;
        git::run(
            &repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                destination,
                &input_snapshot,
            ],
            None,
        )?;
        let relative = cwd.strip_prefix(&repository)?;
        let cwd = directory.join(relative);
        fs::create_dir_all(&cwd)?;
        Ok(Self {
            repository,
            original_head,
            input_snapshot,
            branch: branch.to_owned(),
            directory,
            cwd,
        })
    }
}
