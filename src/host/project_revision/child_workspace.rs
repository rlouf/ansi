//! A delegated child's workspace: the snapshot of the parent's tree it
//! starts from, and the changes it made since, read through git.

use super::*;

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
    pub(crate) fn changes(&self) -> Result<serde_json::Value, ProjectError> {
        let stat = snapshot_git(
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
        let untracked = snapshot_git(
            &self.directory,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
        )?;
        let files: Vec<&str> = untracked
            .split('\0')
            .filter(|path| !path.is_empty())
            .take(100)
            .collect();
        Ok(serde_json::json!({"relative_to": self.input_snapshot,
            "tracked_stat": stat.chars().take(4_000).collect::<String>(), "untracked": files}))
    }

    /// Includes dirty inputs without staging or checking out files in the parent.
    ///
    /// Ignored untracked files are excluded. The resulting worktree is retained;
    /// its edits are measured against `input_snapshot`, not the original HEAD.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError`] for non-repositories, unborn or unfinished Git
    /// operations, sparse checkouts, submodules, existing destinations, or Git failures.
    pub fn snapshot(cwd: &Path, directory: &Path, branch: &str) -> Result<Self, ProjectError> {
        let cwd = fs::canonicalize(cwd)?;
        let repository =
            snapshot_git(&cwd, &["rev-parse", "--show-toplevel"], None).map_err(|error| {
                ProjectError::new(format!("delegation requires a Git repository: {error}"))
            })?;
        let repository = fs::canonicalize(repository)?;
        let original_head = snapshot_git(&repository, &["rev-parse", "--verify", "HEAD"], None)?;
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "BISECT_LOG",
        ] {
            let path = snapshot_git(&repository, &["rev-parse", "--git-path", marker], None)?;
            if repository.join(path).exists() {
                return Err(ProjectError::new(format!(
                    "cannot snapshot an unfinished Git operation: {marker}"
                )));
            }
        }
        if !snapshot_git(&repository, &["ls-files", "--unmerged"], None)?.is_empty() {
            return Err(ProjectError::new("cannot snapshot an unmerged index"));
        }
        if snapshot_git(
            &repository,
            &["config", "--bool", "core.sparseCheckout"],
            None,
        )
        .ok()
        .as_deref()
            == Some("true")
        {
            return Err(ProjectError::new(
                "delegated worktrees do not yet support sparse checkouts",
            ));
        }
        for entry in snapshot_git(&repository, &["ls-files", "--stage"], None)?.lines() {
            if entry.starts_with("160000 ") {
                return Err(ProjectError::new(
                    "delegated worktrees do not yet support submodules",
                ));
            }
        }
        if fs::symlink_metadata(directory).is_ok() {
            return Err(ProjectError::new(
                "the delegated worktree destination already exists",
            ));
        }
        snapshot_git(&repository, &["check-ref-format", "--branch", branch], None)?;
        let temporary = tempfile::tempdir()?;
        let index = temporary.path().join("index");
        snapshot_git(&repository, &["read-tree", "HEAD"], Some(&index))?;
        snapshot_git(&repository, &["add", "--all", "--", "."], Some(&index))?;
        let tree = snapshot_git(&repository, &["write-tree"], Some(&index))?;
        let input_snapshot = snapshot_git(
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
        let destination = directory
            .to_str()
            .ok_or_else(|| ProjectError::new("the worktree path must be UTF-8"))?;
        snapshot_git(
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

fn snapshot_git(
    directory: &Path,
    arguments: &[&str],
    index: Option<&Path>,
) -> Result<String, ProjectError> {
    let mut command = std::process::Command::new("git");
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
    let output = command.output()?;
    if !output.status.success() {
        return Err(ProjectError::new(format!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.strip_suffix('\n').unwrap_or(&text).to_owned())
        .map_err(|error| ProjectError::new(error.to_string()))
}
