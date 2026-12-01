//! Runs Git subprocesses with an isolated environment so host hooks, signing,
//! and inherited `GIT_*` variables cannot corrupt worktree operations.

use std::path::Path;
use std::process::{Command, Output};

use crate::{WorktreeError, WorktreeErrorKind};

pub(crate) fn run(
    directory: &Path,
    arguments: &[&str],
    index: Option<&Path>,
) -> Result<String, WorktreeError> {
    let output = run_raw(directory, arguments, index)?;
    if !output.status.success() {
        return Err(WorktreeError::new(
            WorktreeErrorKind::Git,
            format!(
                "git {} failed: {}",
                arguments.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.strip_suffix('\n').unwrap_or(&text).to_owned())
        .map_err(|error| WorktreeError::new(WorktreeErrorKind::Io, error.to_string()))
}

pub(crate) fn run_bytes(
    directory: &Path,
    arguments: &[&str],
    index: Option<&Path>,
) -> Result<Vec<u8>, WorktreeError> {
    let output = run_raw(directory, arguments, index)?;
    if !output.status.success() {
        return Err(WorktreeError::new(
            WorktreeErrorKind::Git,
            format!(
                "git {} failed: {}",
                arguments.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(output.stdout)
}

pub(crate) fn run_raw(
    directory: &Path,
    arguments: &[&str],
    index: Option<&Path>,
) -> Result<Output, WorktreeError> {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(arguments)
        .current_dir(directory)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "ansi")
        .env("GIT_AUTHOR_EMAIL", "ansi@localhost")
        .env("GIT_COMMITTER_NAME", "ansi")
        .env("GIT_COMMITTER_EMAIL", "ansi@localhost");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    command.output().map_err(WorktreeError::from)
}

/// Verifies that `repository` has no unfinished Git operation, unmerged index,
/// sparse checkout, or submodules.
pub(crate) fn ensure_clean_repository_state(
    repository: &Path,
    subject: &str,
) -> Result<(), WorktreeError> {
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "BISECT_LOG",
    ] {
        let path = run(repository, &["rev-parse", "--git-path", marker], None)?;
        if repository.join(path).exists() {
            return Err(WorktreeError::precondition(format!(
                "cannot {subject} with an unfinished Git operation: {marker}"
            )));
        }
    }
    if !run(repository, &["ls-files", "--unmerged"], None)?.is_empty() {
        return Err(WorktreeError::precondition(format!(
            "cannot {subject} with an unmerged index"
        )));
    }
    if run(
        repository,
        &["config", "--bool", "core.sparseCheckout"],
        None,
    )
    .ok()
    .as_deref()
        == Some("true")
    {
        return Err(WorktreeError::precondition(
            "isolated worktrees do not yet support sparse checkouts",
        ));
    }
    for entry in run(repository, &["ls-files", "--stage"], None)?.lines() {
        if entry.starts_with("160000 ") {
            return Err(WorktreeError::precondition(
                "isolated worktrees do not yet support submodules",
            ));
        }
    }
    Ok(())
}

pub(crate) fn validate_branch_name(repository: &Path, branch: &str) -> Result<(), WorktreeError> {
    if branch.is_empty() {
        return Err(WorktreeError::new(
            WorktreeErrorKind::InvalidBranch,
            "branch name must be non-empty",
        ));
    }
    let output = run_raw(repository, &["check-ref-format", "--branch", branch], None)?;
    if !output.status.success() {
        return Err(WorktreeError::new(
            WorktreeErrorKind::InvalidBranch,
            format!(
                "invalid Git branch name {branch:?}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(())
}

pub(crate) fn has_remote(repository: &Path, remote: &str) -> bool {
    run_raw(repository, &["remote", "get-url", remote], None)
        .is_ok_and(|output| output.status.success())
}
