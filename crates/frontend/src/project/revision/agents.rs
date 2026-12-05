//! Discovers authored agents from files (`agents/<slug>.md`) and directories
//! (`agents/<slug>/AGENT.md`), merges optional global fallbacks under
//! `~/.ansi/agents/`, and resolves `extends:` inheritance chains.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ansi_manifest::{AgentSpec, load_agent, merge_agent_specs};

use super::ProjectError;
use super::assets::{AgentAssets, load_directory_assets, merge_agent_assets};

const DEFAULT_AGENT_SLUG: &str = "default";

/// One loaded agent declaration alongside its directory assets (if any).
#[derive(Clone, Debug)]
pub struct LoadedAgent {
    /// Parsed agent manifest specification.
    pub spec: AgentSpec,
    /// Content-addressed directory assets (`bin/`, `hooks/`, private `skills/`).
    pub assets: AgentAssets,
}

/// Resolved agent declarations and their non-empty directory assets.
#[derive(Clone, Debug, Default)]
pub struct LoadedAgentBundle {
    /// Resolved agent specifications keyed by slug.
    pub agents: BTreeMap<String, AgentSpec>,
    /// Non-empty directory assets keyed by agent slug.
    pub assets: BTreeMap<String, AgentAssets>,
}

/// Returns the user-global agents directory (`~/.ansi/agents`) when `HOME` is set.
pub fn global_agents_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ansi").join("agents"))
}

/// Loads all raw (unresolved) agent declarations and directory assets from one
/// `agents/` directory, accepting both `<slug>.md` files and `<slug>/AGENT.md`
/// directories.
pub(super) fn read_agents_dir(
    agents_directory: &Path,
) -> Result<BTreeMap<String, LoadedAgent>, ProjectError> {
    let directory_metadata = fs::symlink_metadata(agents_directory).map_err(|error| {
        ProjectError::new(format!(
            "cannot inspect agents directory '{}': {error}",
            agents_directory.display()
        ))
    })?;
    if directory_metadata.file_type().is_symlink() || !directory_metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "agents path is not a directory: {}",
            agents_directory.display()
        )));
    }

    let mut paths = Vec::new();
    let entries = fs::read_dir(agents_directory).map_err(|error| {
        ProjectError::new(format!(
            "cannot read agents directory '{}': {error}",
            agents_directory.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            ProjectError::new(format!(
                "cannot read an entry in '{}': {error}",
                agents_directory.display()
            ))
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| {
            ProjectError::new(format!(
                "cannot inspect agent entry '{}': {error}",
                path.display()
            ))
        })?;
        if file_type.is_symlink() {
            return Err(ProjectError::new(format!(
                "agent entry is a symbolic link: {}",
                path.display()
            )));
        }
        if file_type.is_file() && path.extension().is_some_and(|extension| extension == "md") {
            paths.push((path, false));
        } else if file_type.is_dir() {
            let manifest = path.join("AGENT.md");
            match fs::symlink_metadata(&manifest) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(ProjectError::new(format!(
                        "agent entry is a symbolic link: {}",
                        manifest.display()
                    )));
                }
                Ok(meta) if meta.file_type().is_file() => {
                    paths.push((path, true));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ProjectError::new(format!(
                        "cannot inspect agent entry '{}': {error}",
                        manifest.display()
                    )));
                }
            }
        }
    }
    paths.sort_by(|left, right| left.0.cmp(&right.0));

    let mut agents = BTreeMap::new();
    for (path, is_dir) in paths {
        let agent = load_agent(&path).map_err(|error| {
            ProjectError::new(format!("cannot load agent '{}': {error}", path.display()))
        })?;
        if let Some((key, _value)) = agent.extensions.iter().next() {
            return Err(ProjectError::new(format!(
                "cannot load agent '{}': unknown frontmatter key {key:?}",
                path.display()
            )));
        }
        let assets = if is_dir {
            load_directory_assets(&path)?
        } else {
            AgentAssets::default()
        };
        let slug = agent.slug.clone();
        if agents
            .insert(
                slug.clone(),
                LoadedAgent {
                    spec: agent,
                    assets,
                },
            )
            .is_some()
        {
            return Err(ProjectError::new(format!(
                "agents directory defines duplicate slug {slug:?}"
            )));
        }
    }
    Ok(agents)
}

/// Loads optional global agents from `~/.ansi/agents` when the directory exists.
pub fn load_global_agents() -> Result<BTreeMap<String, LoadedAgent>, ProjectError> {
    let Some(dir) = global_agents_dir() else {
        return Ok(BTreeMap::new());
    };
    load_optional_agents_dir(&dir)
}

/// Loads agents from `dir` when it exists, or returns an empty map when absent.
pub(super) fn load_optional_agents_dir(
    dir: &Path,
) -> Result<BTreeMap<String, LoadedAgent>, ProjectError> {
    match fs::symlink_metadata(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(ProjectError::new(format!(
            "cannot inspect agents directory '{}': {error}",
            dir.display()
        ))),
        Ok(_) => read_agents_dir(dir),
    }
}

/// Loads workspace agents and resolves every `extends:` parent against
/// workspace agents first, then optional `~/.ansi/agents/`.
pub(super) fn load_workspace_agents(
    project_root: &Path,
) -> Result<LoadedAgentBundle, ProjectError> {
    let agents_directory = project_root.join("agents");
    let raw_workspace = read_agents_dir(&agents_directory)?;
    if raw_workspace.is_empty() {
        return Err(ProjectError::new(format!(
            "agents directory contains no Markdown agents: {}",
            agents_directory.display()
        )));
    }
    let raw_global = load_global_agents()?;
    let resolved = resolve_extends_map(&raw_workspace, &raw_global)?;
    if !resolved.agents.values().any(|agent| agent.enabled) {
        return Err(ProjectError::new(format!(
            "agents directory has no enabled agents: {}",
            agents_directory.display()
        )));
    }
    Ok(resolved)
}

/// Holds the resolved agent set alongside the specifically requested agent.
pub struct LoadedAgentSelection {
    /// All resolved agents in scope (workspace plus any requested global agent).
    pub agents: BTreeMap<String, AgentSpec>,
    /// Directory assets for agents in scope.
    pub assets: BTreeMap<String, AgentAssets>,
    /// The selected agent specification.
    pub selected: AgentSpec,
}

/// Loads all workspace agents plus a requested `slug` from `~/.ansi/agents/`
/// when the slug is defined globally instead of in the workspace.
pub(super) fn load_agents_including_global(
    project_root: &Path,
    slug: &str,
) -> Result<Option<LoadedAgentSelection>, ProjectError> {
    let workspace_dir = project_root.join("agents");
    let raw_workspace = load_optional_agents_dir(&workspace_dir)?;
    let raw_global = load_global_agents()?;
    if !raw_workspace.contains_key(slug) && !raw_global.contains_key(slug) {
        return Ok(None);
    }
    let mut targets = raw_workspace;
    if !targets.contains_key(slug)
        && let Some(global) = raw_global.get(slug)
    {
        targets.insert(slug.to_owned(), global.clone());
    }
    let resolved = resolve_extends_map(&targets, &raw_global)?;
    let selected = resolved.agents.get(slug).cloned();
    Ok(selected.map(|spec| LoadedAgentSelection {
        agents: resolved.agents,
        assets: resolved.assets,
        selected: spec,
    }))
}

/// Loads the user-owned `~/.ansi/agents/default` agent when present, resolving
/// any `extends:` chain within `~/.ansi/agents/`.
pub(super) fn load_default_global_agent() -> Result<Option<LoadedAgent>, ProjectError> {
    let raw_global = load_global_agents()?;
    if !raw_global.contains_key(DEFAULT_AGENT_SLUG) {
        return Ok(None);
    }
    let mut cache = BTreeMap::new();
    let mut visiting = BTreeSet::new();
    let resolved = resolve_one(
        DEFAULT_AGENT_SLUG,
        &BTreeMap::new(),
        &raw_global,
        &mut cache,
        &mut visiting,
    )?;
    Ok(Some(resolved))
}

/// Resolves `extends:` chains for every agent in `targets`, searching `targets`
/// first and falling back to `globals`.
pub(super) fn resolve_extends_map(
    targets: &BTreeMap<String, LoadedAgent>,
    globals: &BTreeMap<String, LoadedAgent>,
) -> Result<LoadedAgentBundle, ProjectError> {
    let mut cache = BTreeMap::new();
    let mut agents = BTreeMap::new();
    let mut assets = BTreeMap::new();
    for slug in targets.keys() {
        let mut visiting = BTreeSet::new();
        let loaded = resolve_one(slug, targets, globals, &mut cache, &mut visiting)?;
        if !loaded.assets.is_empty() {
            assets.insert(slug.clone(), loaded.assets);
        }
        agents.insert(slug.clone(), loaded.spec);
    }
    Ok(LoadedAgentBundle { agents, assets })
}

fn resolve_one(
    slug: &str,
    workspace: &BTreeMap<String, LoadedAgent>,
    globals: &BTreeMap<String, LoadedAgent>,
    cache: &mut BTreeMap<String, LoadedAgent>,
    visiting: &mut BTreeSet<String>,
) -> Result<LoadedAgent, ProjectError> {
    if let Some(cached) = cache.get(slug) {
        return Ok(cached.clone());
    }
    let raw = workspace
        .get(slug)
        .or_else(|| globals.get(slug))
        .ok_or_else(|| ProjectError::new(format!("unknown parent agent {slug:?} in extends")))?;
    if !visiting.insert(slug.to_owned()) {
        return Err(ProjectError::new(format!(
            "cyclic agent extends chain involving {slug:?}"
        )));
    }
    let resolved = match raw.spec.extends.as_deref() {
        None => raw.clone(),
        Some(parent_slug) => {
            let parent = resolve_one(parent_slug, workspace, globals, cache, visiting)?;
            let spec = merge_agent_specs(&parent.spec, &raw.spec).map_err(|error| {
                ProjectError::new(format!(
                    "cannot resolve extends {parent_slug:?} for agent {slug:?}: {error}"
                ))
            })?;
            let assets = merge_agent_assets(&parent.assets, &raw.assets);
            LoadedAgent { spec, assets }
        }
    };
    visiting.remove(slug);
    cache.insert(slug.to_owned(), resolved.clone());
    Ok(resolved)
}
