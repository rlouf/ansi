//! CoW-cloned staged workspaces backed by vendored `stagefs`.
//!
//! Unlike `git worktree`, `StagedWorkspace` works on both Git and non-Git
//! directories, keeps `.git` isolated from the VM guest, computes BLAKE3
//! content-addressed changesets, supports `assert_read` premises and
//! `merge_preview` verification, and lands via WAL-backed three-way merge
//! (`Apply`) or optional Git commit/branch export.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
pub use stagefs::{Changeset, CommitReport, OnConflict, StageMeta};

use crate::delivery::{IsolatedWorktree, LandingOutcome, LandingPolicy};
use crate::scope::WriteScope;
use crate::{WorktreeError, WorktreeErrorKind};

/// Default paths ignored by `stagefs` capture so internal runtime state and
/// host `.git` metadata are never overwritten during staged applies.
const DEFAULT_IGNORES: &[&str] = &[".git", ".ansi-sessions", ".worktrees"];

/// Controls how a validated [`StagedWorkspace`] lands once an agent finishes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum StageLandingPolicy {
    /// Keep the `stagefs` stage alive (`orig/`, `work/`, `changeset`) for
    /// human review (`ansi attach`), `merge_preview`, or a downstream agent.
    Staged,
    /// Land directly onto the live workspace using `stagefs`'s WAL-backed
    /// three-way merge (`OnConflict::ThreeWay` by default). Works on both Git
    /// and non-Git workspaces.
    Apply {
        /// Conflict resolution strategy (`fail`, `three_way`, `ours`, `theirs`).
        #[serde(default = "default_apply_conflict")]
        on_conflict: ApplyConflictPolicy,
    },
    /// Export the validated changeset into an isolated Git checkout of
    /// `target_branch`, commit with an `Ansi-Delivery` trailer, and land onto
    /// `target_branch`.
    GitCommit {
        /// Target branch receiving the commit.
        target_branch: String,
        /// Commit message written to the squashed Git commit.
        commit_message: String,
        /// Optional `Ansi-Delivery` recovery trailer identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_id: Option<String>,
        /// Whether to push `target_branch` to `origin` when present.
        #[serde(default)]
        push: bool,
    },
    /// Export the validated changeset onto a named Git branch.
    GitBranch {
        /// Base branch from which the named branch starts.
        base_branch: String,
        /// Named branch to create or update.
        branch: String,
        /// Commit message written to the squashed Git commit.
        commit_message: String,
        /// Optional `Ansi-Delivery` recovery trailer identifier.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_id: Option<String>,
        /// Whether to push `branch` to `origin` when present.
        #[serde(default)]
        push: bool,
    },
}

/// Serializable conflict strategy for [`StageLandingPolicy::Apply`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyConflictPolicy {
    /// Abort before mutating the workspace if any touched path drifted.
    Fail,
    /// Perform a diff3 three-way merge against `orig/`, aborting on real conflicts.
    #[default]
    ThreeWay,
    /// Prefer staged edits over drifted base bytes (retaining displaced pre-images).
    Ours,
    /// Keep drifted base bytes and skip conflicting staged ops.
    Theirs,
}

fn default_apply_conflict() -> ApplyConflictPolicy {
    ApplyConflictPolicy::ThreeWay
}

impl From<ApplyConflictPolicy> for OnConflict {
    fn from(value: ApplyConflictPolicy) -> Self {
        match value {
            ApplyConflictPolicy::Fail => OnConflict::Fail,
            ApplyConflictPolicy::ThreeWay => OnConflict::ThreeWay,
            ApplyConflictPolicy::Ours => OnConflict::Ours,
            ApplyConflictPolicy::Theirs => OnConflict::Theirs,
        }
    }
}

/// Describes the durable outcome of landing a [`StagedWorkspace`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum StageLandingOutcome {
    /// No files were changed relative to `orig/`.
    NoChanges,
    /// The stage was intentionally kept for review or downstream verification.
    Staged {
        /// Persistent 12-hex `stagefs` stage id.
        stage_id: String,
        /// Path to the writable `work/` tree.
        work_path: PathBuf,
        /// Content-addressed changeset computed from `orig/` → `work/`.
        changeset: Changeset,
        /// Sorted repository-relative paths touched by `changeset`.
        files: Vec<String>,
    },
    /// The changeset landed directly onto the live workspace via `stagefs`.
    Applied {
        /// Stage id that produced this transaction.
        stage_id: String,
        /// `stagefs` commit report (applied/merged counts and displaced path).
        report: CommitReport,
        /// Content-addressed changeset that landed.
        changeset: Changeset,
        /// Sorted repository-relative paths touched by `changeset`.
        files: Vec<String>,
    },
    /// The changeset was exported and landed as a Git commit or branch.
    Git {
        /// Stage id that produced this transaction.
        stage_id: String,
        /// Content-addressed changeset that landed.
        changeset: Changeset,
        /// Resulting Git landing outcome (`Committed` or `Branched`).
        git: LandingOutcome,
    },
}

/// A CoW-cloned staged working tree backed by `stagefs`.
pub struct StagedWorkspace {
    stage: stagefs::Stage,
}

impl StagedWorkspace {
    /// Forks `base` into an isolated CoW stage (`orig/` + `work/`).
    ///
    /// `.git`, `.ansi-sessions`, and `.worktrees` are automatically excluded
    /// from capture so host repository metadata stays isolated from the stage.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] when `base` cannot be canonicalized or cloned.
    pub fn begin(base: &Path, extra_ignore: Vec<String>) -> Result<Self, WorktreeError> {
        let mut ignore: Vec<String> = DEFAULT_IGNORES.iter().map(|s| (*s).to_owned()).collect();
        for pattern in extra_ignore {
            if !ignore.contains(&pattern) {
                ignore.push(pattern);
            }
        }
        let stage = stagefs::Stage::begin(base, stagefs::BeginOptions { ignore })
            .map_err(|error| map_stagefs_error(error, None, None))?;
        Ok(Self { stage })
    }

    /// Reopens an existing stage on `base` by its 12-hex `stage_id`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if the stage does not exist or cannot recover.
    pub fn open(base: &Path, stage_id: &str) -> Result<Self, WorktreeError> {
        let stage = stagefs::Stage::open(base, stage_id)
            .map_err(|error| map_stagefs_error(error, Some(stage_id), None))?;
        Ok(Self { stage })
    }

    /// Returns the persistent 12-hex `stagefs` identifier.
    pub fn id(&self) -> &str {
        self.stage.id()
    }

    /// Returns the canonicalized base directory this stage forks from.
    pub fn base(&self) -> &Path {
        self.stage.base()
    }

    /// Returns the writable `work/` directory handed to an agent or VM mount.
    pub fn path(&self) -> PathBuf {
        self.stage.path()
    }

    /// Returns the stage metadata (including CoW fallback counters).
    pub fn meta(&self) -> &StageMeta {
        self.stage.meta()
    }

    /// Pins a read premise on `rel`: landing fails if `rel` changed on `base`
    /// since `begin`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if `rel` is invalid or cannot be recorded.
    pub fn assert_read(&self, rel: &str) -> Result<(), WorktreeError> {
        self.stage
            .assert_read(rel)
            .map_err(|error| map_stagefs_error(error, Some(self.id()), Some(self.path())))
    }

    /// Computes the BLAKE3 content-addressed changeset from `orig/` → `work/`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if the work tree cannot be hashed.
    pub fn changeset(&self) -> Result<Changeset, WorktreeError> {
        self.stage
            .changeset()
            .map_err(|error| map_stagefs_error(error, Some(self.id()), Some(self.path())))
    }

    /// Renders unified text patches and mode/symlink changes for `changeset`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if referenced staged content cannot be read.
    pub fn render_patches(&self, changeset: &Changeset) -> Result<String, WorktreeError> {
        self.stage
            .render_patches(changeset)
            .map_err(|error| map_stagefs_error(error, Some(self.id()), Some(self.path())))
    }

    /// Validates every path touched by this stage against `scope` and returns
    /// the verified [`Changeset`].
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] with [`WorktreeErrorKind::OutOfScope`] if any
    /// added, modified, removed, renamed, or chmodded path violates `scope`.
    pub fn validate_scope(
        &self,
        scope: &WriteScope,
    ) -> Result<(Changeset, Vec<String>), WorktreeError> {
        let changeset = self.changeset()?;
        let files = touched_paths(&changeset);
        scope.validate_paths(&files)?;
        Ok((changeset, files))
    }

    /// Materializes the conditional future tree (`merged/`) under `on_conflict`
    /// without mutating `base`, so verifiers or reviewers can inspect the exact
    /// post-commit state.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] with [`WorktreeErrorKind::Conflict`] on
    /// unresolved drift, or another [`WorktreeError`] on I/O failure.
    pub fn merge_preview(
        &self,
        on_conflict: ApplyConflictPolicy,
    ) -> Result<(CommitReport, PathBuf), WorktreeError> {
        self.stage
            .merge_preview(on_conflict.into())
            .map_err(|error| map_stagefs_error(error, Some(self.id()), Some(self.path())))
    }

    /// Lands the exact tree materialized by [`Self::merge_preview`], refusing
    /// if the base or changeset moved since the preview. Cleans up the stage on
    /// success.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] on stale preview, missing preview, or conflict.
    pub fn commit_previewed(self) -> Result<CommitReport, WorktreeError> {
        let stage_id = self.id().to_owned();
        let work_path = self.path();
        let report = self
            .stage
            .commit_previewed()
            .map_err(|error| map_stagefs_error(error, Some(&stage_id), Some(work_path.clone())))?;
        let _ = self.stage.abort();
        Ok(report)
    }

    /// Validates all staged edits against `scope` and lands them under `policy`.
    ///
    /// On an out-of-scope violation or merge conflict, the stage is preserved
    /// on disk for inspection or `ansi attach`.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] on scope violations, conflicts, or Git/I/O
    /// errors.
    pub fn land(
        self,
        scope: &WriteScope,
        policy: &StageLandingPolicy,
    ) -> Result<StageLandingOutcome, WorktreeError> {
        let (changeset, files) = self.validate_scope(scope)?;
        let stage_id = self.id().to_owned();
        let work_path = self.path();
        if changeset.is_empty() {
            if !matches!(policy, StageLandingPolicy::Staged) {
                let _ = self.stage.abort();
            }
            return Ok(StageLandingOutcome::NoChanges);
        }

        match policy {
            StageLandingPolicy::Staged => Ok(StageLandingOutcome::Staged {
                stage_id,
                work_path,
                changeset,
                files,
            }),
            StageLandingPolicy::Apply { on_conflict } => {
                let report = self.stage.commit((*on_conflict).into()).map_err(|error| {
                    map_stagefs_error(error, Some(&stage_id), Some(work_path.clone()))
                })?;
                let _ = self.stage.abort();
                Ok(StageLandingOutcome::Applied {
                    stage_id,
                    report,
                    changeset,
                    files,
                })
            }
            StageLandingPolicy::GitCommit {
                target_branch,
                commit_message,
                delivery_id,
                push,
            } => {
                let git = self.land_via_git(
                    scope,
                    target_branch,
                    commit_message,
                    delivery_id.as_deref(),
                    &LandingPolicy::Commit {
                        target_branch: target_branch.clone(),
                        commit_message: Some(commit_message.clone()),
                        push: *push,
                    },
                )?;
                let _ = self.stage.abort();
                Ok(StageLandingOutcome::Git {
                    stage_id,
                    changeset,
                    git,
                })
            }
            StageLandingPolicy::GitBranch {
                base_branch,
                branch,
                commit_message,
                delivery_id,
                push,
            } => {
                let git = self.land_via_git(
                    scope,
                    base_branch,
                    commit_message,
                    delivery_id.as_deref(),
                    &LandingPolicy::Branch {
                        branch: branch.clone(),
                        commit_message: Some(commit_message.clone()),
                        push: *push,
                    },
                )?;
                let _ = self.stage.abort();
                Ok(StageLandingOutcome::Git {
                    stage_id,
                    changeset,
                    git,
                })
            }
        }
    }

    /// Discards the stage and its `orig/` + `work/` trees with zero residue.
    ///
    /// # Errors
    ///
    /// Returns [`WorktreeError`] if the stage directory cannot be removed.
    pub fn abort(self) -> Result<(), WorktreeError> {
        let stage_id = self.id().to_owned();
        let work_path = self.path();
        self.stage
            .abort()
            .map_err(|error| map_stagefs_error(error, Some(&stage_id), Some(work_path)))
    }

    fn land_via_git(
        &self,
        scope: &WriteScope,
        base_branch: &str,
        commit_message: &str,
        delivery_id: Option<&str>,
        git_policy: &LandingPolicy,
    ) -> Result<LandingOutcome, WorktreeError> {
        let pack_dir = tempfile::tempdir()?;
        let pack_out = pack_dir.path().join("pack");
        self.stage
            .export_pack(&pack_out)
            .map_err(|error| map_stagefs_error(error, Some(self.id()), Some(self.path())))?;

        let staging_dir = tempfile::tempdir()?;
        let wt_dir = staging_dir.path().join("git-land");
        let scratch_branch = format!("ansi/stage-{}", self.id());
        let wt = IsolatedWorktree::prepare(self.base(), base_branch, &wt_dir, &scratch_branch)?;
        let apply_result = stagefs::apply_pack(&wt.directory, &pack_out, OnConflict::ThreeWay);
        if let Err(error) = apply_result {
            let _ = wt.cleanup();
            return Err(map_stagefs_error(error, Some(self.id()), Some(self.path())));
        }
        // Remove the transient `.stagefs` dir created inside the temporary git
        // checkout before committing so it is never staged into Git.
        let _ = std::fs::remove_dir_all(wt.directory.join(stagefs::STATE_DIR));

        let prepared = wt.prepare_delivery(scope, commit_message, delivery_id)?;
        let outcome = wt.land(&prepared, git_policy);
        if outcome.is_err() {
            // Leave the stagefs stage intact on conflict; remove temporary git dir
            // when not already cleaned up.
            let _ = wt.cleanup();
        }
        outcome
    }
}

/// Returns sorted, deduplicated repository-relative paths touched by `changeset`.
pub fn touched_paths(changeset: &Changeset) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for op in &changeset.ops {
        for path in op.touched() {
            paths.insert(path.to_owned());
        }
    }
    paths.into_iter().collect()
}

fn map_stagefs_error(
    error: stagefs::Error,
    stage_id: Option<&str>,
    work_path: Option<PathBuf>,
) -> WorktreeError {
    match error {
        stagefs::Error::Conflicts(paths) => WorktreeError::conflict(
            stage_id.unwrap_or("stage").to_owned(),
            work_path.unwrap_or_default(),
            format!(
                "staged changes conflicted with drifted base: {}",
                paths.join(", ")
            ),
        ),
        stagefs::Error::PreviewStale => WorktreeError::new(
            WorktreeErrorKind::Precondition,
            "merge preview is stale: base or staged changeset moved since preview",
        ),
        other => WorktreeError::new(WorktreeErrorKind::Io, other.to_string()),
    }
}
