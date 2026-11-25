//! Isolated worktree lifecycle for autonomous runs: prepare from a target
//! branch, enforce [`WriteScope`], squash into one commit with a recovery
//! trailer, land under a [`LandingPolicy`], preserve conflicts, and detect
//! already-landed commits after a crash.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::git;
use crate::scope::WriteScope;
use crate::{WorktreeError, WorktreeErrorKind};

/// Trailer key embedded in squashed delivery commits so crash recovery can
/// recognize a cherry-picked commit on the target branch even when its commit
/// hash changed during cherry-pick.
pub const DELIVERY_TRAILER_KEY: &str = "Ansi-Delivery";

/// Controls how a verified isolated worktree lands once an agent turn finishes.
///
/// This is intentionally separate from [`WriteScope`]: scope constrains *what*
/// an agent may touch; landing policy decides *how* accepted changes integrate
/// into the repository.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum LandingPolicy {
    /// Retain the worktree and branch for human review or a downstream agent.
    KeepWorktree,
    /// Squash and cherry-pick onto `target_branch` (optionally pushing).
    Commit {
        /// Target branch receiving the cherry-picked commit.
        target_branch: String,
        /// Optional commit message override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_message: Option<String>,
        /// Whether to push `target_branch` to `origin` when that remote exists.
        #[serde(default)]
        push: bool,
    },
    /// Squash and update (and optionally push) a named branch.
    Branch {
        /// Named branch to create or update with the squashed commit.
        branch: String,
        /// Optional commit message override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_message: Option<String>,
        /// Whether to push `branch` to `origin` when that remote exists.
        #[serde(default)]
        push: bool,
    },
}

/// Identifies one isolated worktree prepared for an autonomous run.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IsolatedWorktree {
    /// Canonical repository root that owns this worktree.
    pub repository: PathBuf,
    /// Base branch name from which the worktree started.
    pub base_branch: String,
    /// Commit SHA at `base_branch` when the worktree was prepared.
    pub base_commit_hash: String,
    /// Scratch branch checked out inside `directory`.
    pub branch: String,
    /// Isolated worktree directory on disk.
    pub directory: PathBuf,
}

/// Records the validated, squashed commit ready to land (or that nothing changed).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PreparedDelivery {
    /// The agent left the tree unchanged relative to `base_commit_hash`.
    NoChanges {
        /// Base commit SHA when the worktree was created.
        base_commit_hash: String,
    },
    /// All changed paths passed [`WriteScope`] and were squashed into one commit.
    Ready {
        /// Base commit SHA when the worktree was created.
        base_commit_hash: String,
        /// Squashed commit SHA on the worktree branch.
        commit_hash: String,
        /// Optional delivery identifier written to the `Ansi-Delivery` trailer.
        delivery_id: Option<String>,
        /// Sorted repository-relative paths changed by the commit.
        files: Vec<String>,
    },
}

/// Describes the durable result of landing a [`PreparedDelivery`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum LandingOutcome {
    /// No files were changed; no commit was landed.
    NoChanges,
    /// The worktree and branch were intentionally preserved under `KeepWorktree`.
    KeptWorktree {
        /// Squashed commit SHA on `branch`.
        commit_hash: String,
        /// Branch retained for review or downstream processing.
        branch: String,
        /// Preserved worktree directory on disk.
        worktree_path: PathBuf,
        /// Sorted repository-relative paths changed.
        files: Vec<String>,
    },
    /// Changes were cherry-picked onto `target_branch` and the temporary
    /// worktree was cleaned up.
    Committed {
        /// Base commit SHA when the worktree was created.
        base_commit_hash: String,
        /// Squashed commit SHA before cherry-pick.
        source_commit_hash: String,
        /// Resulting commit SHA on `target_branch`.
        landed_commit_hash: String,
        /// Target branch updated by the cherry-pick.
        target_branch: String,
        /// Whether `target_branch` was pushed to `origin`.
        pushed: bool,
        /// Sorted repository-relative paths changed.
        files: Vec<String>,
    },
    /// Changes were written to a named branch and the temporary worktree was
    /// cleaned up.
    Branched {
        /// Base commit SHA when the worktree was created.
        base_commit_hash: String,
        /// Squashed commit SHA on `branch`.
        commit_hash: String,
        /// Named branch updated with the squashed commit.
        branch: String,
        /// Whether `branch` was pushed to `origin`.
        pushed: bool,
        /// Sorted repository-relative paths changed.
        files: Vec<String>,
    },
}

impl IsolatedWorktree {
    /// Prepares a clean worktree branched from `base_branch` at `directory`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] when `repository` is not a clean Git
    /// repository, `base_branch` does not resolve, `branch` is invalid, or
    /// `directory` already exists.
    pub fn prepare(
        repository: &Path,
        base_branch: &str,
        directory: &Path,
        branch: &str,
    ) -> Result<Self, WorktreeError> {
        let repository = fs::canonicalize(repository)?;
        let repository =
            git::run(&repository, &["rev-parse", "--show-toplevel"], None).map_err(|error| {
                WorktreeError::precondition(format!("worktree requires a Git repository: {error}"))
            })?;
        let repository = fs::canonicalize(repository)?;
        git::ensure_clean_repository_state(&repository, "prepare worktree")?;
        git::validate_branch_name(&repository, branch)?;
        if fs::symlink_metadata(directory).is_ok() {
            return Err(WorktreeError::precondition(
                "the worktree destination already exists",
            ));
        }
        let base_ref = format!("refs/heads/{base_branch}");
        let base_commit_hash = git::run(&repository, &["rev-parse", "--verify", &base_ref], None)
            .or_else(|_| git::run(&repository, &["rev-parse", "--verify", base_branch], None))
            .map_err(|error| {
                WorktreeError::precondition(format!(
                    "cannot resolve base branch {base_branch:?}: {error}"
                ))
            })?;
        let directory = std::path::absolute(directory)?;
        let destination = path_utf8(&directory)?;
        git::run(
            &repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                destination,
                &base_commit_hash,
            ],
            None,
        )?;
        Ok(Self {
            repository,
            base_branch: base_branch.to_owned(),
            base_commit_hash,
            branch: branch.to_owned(),
            directory,
        })
    }

    /// Returns every repository-relative path modified, added, deleted, or left
    /// untracked (non-ignored) relative to `base_commit_hash`.
    ///
    /// This detects both uncommitted edits and commits made directly inside the
    /// worktree during execution.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if Git cannot inspect the worktree.
    pub fn changed_paths(&self) -> Result<Vec<String>, WorktreeError> {
        let mut paths = BTreeSet::new();
        let tracked = git::run_bytes(
            &self.directory,
            &[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                &self.base_commit_hash,
                "--",
            ],
            None,
        )?;
        collect_nul_paths(&tracked, &mut paths)?;
        let untracked = git::run_bytes(
            &self.directory,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
        )?;
        collect_nul_paths(&untracked, &mut paths)?;
        Ok(paths.into_iter().collect())
    }

    /// Validates all changed paths against `scope` and squashes them onto
    /// `base_commit_hash` as one commit.
    ///
    /// When `delivery_id` is supplied, an `Ansi-Delivery: <delivery_id>`
    /// trailer is appended to the commit message for crash-recovery detection.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] with [`WorktreeErrorKind::OutOfScope`] if any
    /// modified or untracked path violates `scope`.
    pub fn prepare_delivery(
        &self,
        scope: &WriteScope,
        commit_message: &str,
        delivery_id: Option<&str>,
    ) -> Result<PreparedDelivery, WorktreeError> {
        let files = self.changed_paths()?;
        scope.validate_paths(&files)?;
        if files.is_empty() {
            return Ok(PreparedDelivery::NoChanges {
                base_commit_hash: self.base_commit_hash.clone(),
            });
        }
        // Reset branch pointer to base while keeping working tree intact, then
        // stage and commit everything as a single clean squash commit.
        git::run(
            &self.directory,
            &["reset", "--soft", &self.base_commit_hash],
            None,
        )?;
        git::run(&self.directory, &["add", "--all", "--", "."], None)?;
        let message = format_commit_message(commit_message, delivery_id);
        git::run(
            &self.directory,
            &["commit", "--quiet", "-m", &message],
            None,
        )?;
        let commit_hash = git::run(&self.directory, &["rev-parse", "HEAD"], None)?;
        Ok(PreparedDelivery::Ready {
            base_commit_hash: self.base_commit_hash.clone(),
            commit_hash,
            delivery_id: delivery_id.map(str::to_owned),
            files,
        })
    }

    /// Lands a [`PreparedDelivery`] according to `policy`.
    ///
    /// Callers running concurrent deliveries onto the same target branch should
    /// hold a runtime lock (such as `branch:<target>`) around `land`.
    ///
    /// On a merge conflict in `LandingPolicy::Commit`, the cherry-pick is
    /// aborted cleanly on the target branch while this worktree and branch are
    /// **preserved** on disk for inspection or `ansi attach`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] with [`WorktreeErrorKind::Conflict`] on a
    /// merge conflict, or another [`WorktreeError`] on Git/branch errors.
    pub fn land(
        &self,
        prepared: &PreparedDelivery,
        policy: &LandingPolicy,
    ) -> Result<LandingOutcome, WorktreeError> {
        let PreparedDelivery::Ready {
            base_commit_hash,
            commit_hash,
            files,
            ..
        } = prepared
        else {
            if !matches!(policy, LandingPolicy::KeepWorktree) {
                self.cleanup()?;
            }
            return Ok(LandingOutcome::NoChanges);
        };

        match policy {
            LandingPolicy::KeepWorktree => Ok(LandingOutcome::KeptWorktree {
                commit_hash: commit_hash.clone(),
                branch: self.branch.clone(),
                worktree_path: self.directory.clone(),
                files: files.clone(),
            }),
            LandingPolicy::Commit {
                target_branch,
                push,
                ..
            } => {
                git::validate_branch_name(&self.repository, target_branch)?;
                let landed_commit_hash = self.cherry_pick_onto(target_branch, commit_hash)?;
                let pushed = if *push && git::has_remote(&self.repository, "origin") {
                    git::run(&self.repository, &["push", "origin", target_branch], None)?;
                    true
                } else {
                    false
                };
                self.cleanup()?;
                Ok(LandingOutcome::Committed {
                    base_commit_hash: base_commit_hash.clone(),
                    source_commit_hash: commit_hash.clone(),
                    landed_commit_hash,
                    target_branch: target_branch.clone(),
                    pushed,
                    files: files.clone(),
                })
            }
            LandingPolicy::Branch { branch, push, .. } => {
                git::validate_branch_name(&self.repository, branch)?;
                if branch != &self.branch {
                    git::run(
                        &self.repository,
                        &["branch", "-f", branch, commit_hash],
                        None,
                    )?;
                }
                let pushed = if *push && git::has_remote(&self.repository, "origin") {
                    let refspec = format!("{commit_hash}:refs/heads/{branch}");
                    git::run(&self.repository, &["push", "origin", &refspec], None)?;
                    true
                } else {
                    false
                };
                if branch != &self.branch {
                    self.cleanup()?;
                } else {
                    self.remove_worktree_only()?;
                }
                Ok(LandingOutcome::Branched {
                    base_commit_hash: base_commit_hash.clone(),
                    commit_hash: commit_hash.clone(),
                    branch: branch.clone(),
                    pushed,
                    files: files.clone(),
                })
            }
        }
    }

    /// Removes the worktree directory and deletes its scratch branch.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if Git cannot remove the worktree or branch.
    pub fn cleanup(&self) -> Result<(), WorktreeError> {
        self.remove_worktree_only()?;
        let _ = git::run_raw(&self.repository, &["branch", "-D", &self.branch], None)?;
        Ok(())
    }

    fn remove_worktree_only(&self) -> Result<(), WorktreeError> {
        if self.directory.exists() {
            let destination = path_utf8(&self.directory)?;
            git::run(
                &self.repository,
                &["worktree", "remove", "--force", destination],
                None,
            )?;
        }
        Ok(())
    }

    fn cherry_pick_onto(
        &self,
        target_branch: &str,
        commit_hash: &str,
    ) -> Result<String, WorktreeError> {
        let target_ref = format!("refs/heads/{target_branch}");
        let checked_out_ref =
            git::run(&self.repository, &["symbolic-ref", "-q", "HEAD"], None).ok();
        if checked_out_ref.as_deref() == Some(target_ref.as_str()) {
            let output = git::run_raw(&self.repository, &["cherry-pick", commit_hash], None)?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let _ = git::run_raw(&self.repository, &["cherry-pick", "--abort"], None);
                return Err(WorktreeError::conflict(
                    self.branch.clone(),
                    self.directory.clone(),
                    format!("cherry-pick onto {target_branch:?} conflicted: {stderr}"),
                ));
            }
            return git::run(&self.repository, &["rev-parse", "HEAD"], None);
        }

        // Target branch is not checked out in the main repository: perform the
        // cherry-pick inside a short-lived detached worktree and atomically
        // advance `refs/heads/<target_branch>` with compare-and-swap.
        let target_head = git::run(
            &self.repository,
            &["rev-parse", "--verify", &target_ref],
            None,
        )?;
        let staging = tempfile::tempdir()?;
        let staging_dir = staging.path().join("land");
        let staging_str = path_utf8(&staging_dir)?;
        git::run(
            &self.repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                staging_str,
                &target_head,
            ],
            None,
        )?;
        let pick_result = git::run_raw(&staging_dir, &["cherry-pick", commit_hash], None);
        let result = match pick_result {
            Ok(output) if output.status.success() => {
                let landed = git::run(&staging_dir, &["rev-parse", "HEAD"], None);
                match landed {
                    Ok(landed) => git::run(
                        &self.repository,
                        &["update-ref", &target_ref, &landed, &target_head],
                        None,
                    )
                    .map(|_| landed),
                    Err(error) => Err(error),
                }
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let _ = git::run_raw(&staging_dir, &["cherry-pick", "--abort"], None);
                Err(WorktreeError::conflict(
                    self.branch.clone(),
                    self.directory.clone(),
                    format!("cherry-pick onto {target_branch:?} conflicted: {stderr}"),
                ))
            }
            Err(error) => Err(error),
        };
        let _ = git::run_raw(
            &self.repository,
            &["worktree", "remove", "--force", staging_str],
            None,
        );
        result
    }
}

/// Checks whether a previously prepared delivery has already landed on
/// `target_branch`—used after a crash between Git landing and database commit.
///
/// Checks both commit ancestry (fast-forward / direct merge) and the
/// `Ansi-Delivery: <delivery_id>` trailer across `base_commit_hash..target_branch`
/// (cherry-pick onto a moved branch).
///
/// # Errors
///
/// Returns [`WorktreeError`] when Git cannot inspect `repository` or
/// `target_branch`.
pub fn recover_landing(
    repository: &Path,
    target_branch: &str,
    base_commit_hash: &str,
    commit_hash: &str,
    delivery_id: Option<&str>,
) -> Result<Option<String>, WorktreeError> {
    let target_ref = format!("refs/heads/{target_branch}");
    let target = if git::run_raw(repository, &["rev-parse", "--verify", &target_ref], None)?
        .status
        .success()
    {
        target_ref
    } else {
        target_branch.to_owned()
    };

    let ancestor = git::run_raw(
        repository,
        &["merge-base", "--is-ancestor", commit_hash, &target],
        None,
    )?;
    if ancestor.status.success() {
        return Ok(Some(commit_hash.to_owned()));
    }

    if let Some(delivery_id) = delivery_id.filter(|id| !id.is_empty()) {
        let range = format!("{base_commit_hash}..{target}");
        let needle = format!("{DELIVERY_TRAILER_KEY}: {delivery_id}");
        let found = git::run(
            repository,
            &[
                "log",
                &range,
                "--fixed-strings",
                "--grep",
                &needle,
                "--format=%H",
                "-n",
                "1",
            ],
            None,
        )?;
        if !found.is_empty() {
            return Ok(Some(found));
        }
    }

    Ok(None)
}

/// Searches `target_branch` for a commit carrying the `Ansi-Delivery: <delivery_id>`
/// trailer, returning its commit hash if a prior landing already succeeded
/// before a crash.
///
/// # Errors
///
/// Returns [`WorktreeError`] when Git cannot inspect `repository` or
/// `target_branch`.
pub fn find_delivery_commit(
    repository: &Path,
    target_branch: &str,
    delivery_id: &str,
) -> Result<Option<String>, WorktreeError> {
    if delivery_id.is_empty() {
        return Ok(None);
    }
    let target_ref = format!("refs/heads/{target_branch}");
    let target = if git::run_raw(repository, &["rev-parse", "--verify", &target_ref], None)?
        .status
        .success()
    {
        target_ref
    } else if git::run_raw(repository, &["rev-parse", "--verify", target_branch], None)?
        .status
        .success()
    {
        target_branch.to_owned()
    } else {
        return Ok(None);
    };
    let needle = format!("{DELIVERY_TRAILER_KEY}: {delivery_id}");
    let found = git::run(
        repository,
        &[
            "log",
            &target,
            "--fixed-strings",
            "--grep",
            &needle,
            "--format=%H",
            "-n",
            "1",
        ],
        None,
    )?;
    if !found.is_empty() {
        return Ok(Some(found));
    }
    Ok(None)
}

fn format_commit_message(message: &str, delivery_id: Option<&str>) -> String {
    let trimmed = message.trim_end();
    match delivery_id.filter(|id| !id.is_empty()) {
        Some(delivery_id) => format!("{trimmed}\n\n{DELIVERY_TRAILER_KEY}: {delivery_id}\n"),
        None => format!("{trimmed}\n"),
    }
}

fn collect_nul_paths(bytes: &[u8], out: &mut BTreeSet<String>) -> Result<(), WorktreeError> {
    for raw in bytes.split(|byte| *byte == 0) {
        if raw.is_empty() {
            continue;
        }
        let path = std::str::from_utf8(raw)
            .map_err(|error| WorktreeError::new(WorktreeErrorKind::Io, error.to_string()))?;
        out.insert(path.to_owned());
    }
    Ok(())
}

fn path_utf8(path: &Path) -> Result<&str, WorktreeError> {
    path.to_str().ok_or_else(|| {
        WorktreeError::new(
            WorktreeErrorKind::Io,
            "the worktree path must be valid UTF-8",
        )
    })
}
