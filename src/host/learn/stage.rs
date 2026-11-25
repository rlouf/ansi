//! Copy-on-write staging and landing for `ansi learn`, powered directly by
//! [`ansi_worktree::StagedWorkspace`] and [`ansi_worktree::WriteScope`].

use std::fs;
use std::path::{Path, PathBuf};

use ansi_worktree::{
    ApplyConflictPolicy, StageLandingOutcome, StageLandingPolicy, StagedWorkspace, WriteScope,
};

use crate::host::project_revision::global_agents_root;

use super::LearnError;

/// Runtime directories/files under `~/.ansi` that must never be captured when
/// staging user-global agents (`~/.ansi/agents/default`).
const GLOBAL_STAGE_IGNORES: &[&str] = &[
    "ansi.sqlite",
    "ansi.sqlite-wal",
    "ansi.sqlite-shm",
    "ansi.learn-watermarks.json",
    "models.toml",
    "plugins",
    "revisions",
    "stages",
    "state",
    "vm",
    "cache",
    "runtime",
    "codex",
];

/// Identifies which agent directory `ansi learn` will evolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LearnTarget {
    /// Base root directory staged via `StagedWorkspace` (either workspace or `~/.ansi`).
    pub root: PathBuf,
    /// Agent slug being evolved (e.g. `coder` or `default`).
    pub slug: String,
    /// Whether `root` is `~/.ansi` (user-global) rather than a project workspace.
    pub is_global: bool,
}

/// Summary of staged edits computed from `orig/` -> `work/`.
#[derive(Clone, Debug)]
pub struct LearnDiff {
    /// Sorted relative paths touched within the allowed write scope.
    pub files: Vec<String>,
    /// Unified diff + mode/chmod patch rendering.
    pub unified_diff: String,
}

impl LearnDiff {
    /// Returns whether no files were modified in the stage.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Resolves which root (`workspace` or `~/.ansi`) and agent slug `ansi learn`
/// should target.
///
/// # Errors
///
/// Returns [`LearnError`] if the agent slug is invalid or `HOME` is unset when a
/// global target is needed.
pub fn resolve_learn_target(
    workspace: &Path,
    explicit_agent: Option<&str>,
    inferred_agent: Option<&str>,
) -> Result<LearnTarget, LearnError> {
    let workspace = fs::canonicalize(workspace).map_err(|error| {
        LearnError::io(
            format!("cannot resolve workspace '{}'", workspace.display()),
            error,
        )
    })?;
    let global_agents = global_agents_root();

    if let Some(slug) = explicit_agent {
        validate_slug(slug)?;
        return Ok(
            find_existing_target(&workspace, global_agents.as_deref(), slug).unwrap_or_else(|| {
                LearnTarget {
                    root: workspace,
                    slug: slug.to_owned(),
                    is_global: false,
                }
            }),
        );
    }

    if let Some(slug) = inferred_agent
        && let Some(target) = find_existing_target(&workspace, global_agents.as_deref(), slug)
    {
        return Ok(target);
    }

    let global_root = global_agents
        .and_then(|dir| dir.parent().map(Path::to_path_buf))
        .ok_or(LearnError::MissingHome)?;
    fs::create_dir_all(global_root.join("agents")).map_err(|error| {
        LearnError::io(format!("cannot prepare {}", global_root.display()), error)
    })?;
    let global_root = fs::canonicalize(&global_root).unwrap_or(global_root);
    Ok(LearnTarget {
        root: global_root,
        slug: "default".to_owned(),
        is_global: true,
    })
}

fn find_existing_target(
    workspace: &Path,
    global_agents: Option<&Path>,
    slug: &str,
) -> Option<LearnTarget> {
    if agent_exists_in(&workspace.join("agents"), slug) {
        return Some(LearnTarget {
            root: workspace.to_path_buf(),
            slug: slug.to_owned(),
            is_global: false,
        });
    }
    if let Some(global_dir) = global_agents
        && agent_exists_in(global_dir, slug)
        && let Some(root) = global_dir.parent()
    {
        return Some(LearnTarget {
            root: root.to_path_buf(),
            slug: slug.to_owned(),
            is_global: true,
        });
    }
    None
}

/// Active CoW stage bounded to `agents/<slug>/**`, `agents/<slug>.md`, and `skills/**`.
pub struct LearnStage {
    target: LearnTarget,
    stage: StagedWorkspace,
    scope: WriteScope,
}

impl LearnStage {
    /// Forks `target.root` into an isolated `stagefs` CoW workspace.
    ///
    /// # Errors
    ///
    /// Returns [`LearnError`] if the scope or CoW stage cannot be initialized.
    pub fn begin(target: LearnTarget) -> Result<Self, LearnError> {
        let patterns = vec![
            format!("agents/{}.md", target.slug),
            format!("agents/{}/**", target.slug),
            "skills/**".to_owned(),
        ];
        let scope = WriteScope::paths(&patterns)?;
        let extra_ignores = if target.is_global {
            GLOBAL_STAGE_IGNORES
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        } else {
            Vec::new()
        };
        let stage = StagedWorkspace::begin(&target.root, extra_ignores)?;
        Ok(Self {
            target,
            stage,
            scope,
        })
    }

    /// Returns the resolved target agent metadata.
    #[must_use]
    pub fn target(&self) -> &LearnTarget {
        &self.target
    }

    /// Returns the writable CoW `work/` path handed to the learning session.
    #[must_use]
    pub fn work_path(&self) -> PathBuf {
        self.stage.path()
    }

    /// Validates staged edits against the learn write scope and renders unified diffs.
    ///
    /// # Errors
    ///
    /// Returns [`LearnError`] if any staged edit falls outside `agents/<slug>/**` or `skills/**`.
    pub fn diff(&self) -> Result<LearnDiff, LearnError> {
        let (changeset, files) = self.stage.validate_scope(&self.scope)?;
        let unified_diff = if changeset.is_empty() {
            String::new()
        } else {
            self.stage.render_patches(&changeset)?
        };
        Ok(LearnDiff {
            files,
            unified_diff,
        })
    }

    /// Lands validated changes directly onto `target.root` via 3-way merge.
    ///
    /// # Errors
    ///
    /// Returns [`LearnError`] on out-of-scope edits or merge conflicts.
    pub fn land_apply(self) -> Result<StageLandingOutcome, LearnError> {
        let policy = StageLandingPolicy::Apply {
            on_conflict: ApplyConflictPolicy::ThreeWay,
        };
        Ok(self.stage.land(&self.scope, &policy)?)
    }

    /// Lands validated changes onto a named Git branch.
    ///
    /// # Errors
    ///
    /// Returns [`LearnError`] if `target.root` is not a Git repo, edits are out of
    /// scope, or the branch cannot be exported.
    pub fn land_branch(
        self,
        base_branch: &str,
        branch: &str,
        commit_message: &str,
    ) -> Result<StageLandingOutcome, LearnError> {
        let policy = StageLandingPolicy::GitBranch {
            base_branch: base_branch.to_owned(),
            branch: branch.to_owned(),
            commit_message: commit_message.to_owned(),
            delivery_id: None,
            push: false,
        };
        Ok(self.stage.land(&self.scope, &policy)?)
    }

    /// Discards the CoW stage cleanly without mutating `target.root`.
    pub fn abort(self) {
        let _ = self.stage.abort();
    }
}

fn agent_exists_in(agents_dir: &Path, slug: &str) -> bool {
    agents_dir.join(format!("{slug}.md")).is_file()
        || agents_dir.join(slug).join("AGENT.md").is_file()
}

fn validate_slug(slug: &str) -> Result<(), LearnError> {
    if slug.is_empty()
        || slug.len() > 64
        || !slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(LearnError::InvalidInput(format!(
            "invalid agent slug {slug:?}"
        )));
    }
    Ok(())
}
