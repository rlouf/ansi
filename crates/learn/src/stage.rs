//! Target resolution for `ansi learn`.

use std::fs;
use std::path::{Path, PathBuf};

use ansi_host::project_revision::global_agents_root;

use super::LearnError;

/// Identifies which agent directory `ansi learn` will evolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LearnTarget {
    /// Root directory containing `agents/` and `skills/` (either workspace or `~/.ansi`).
    pub root: PathBuf,
    /// Agent slug being evolved (e.g. `coder` or `default`).
    pub slug: String,
    /// Whether `root` is `~/.ansi` (user-global) rather than a project workspace.
    pub is_global: bool,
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
