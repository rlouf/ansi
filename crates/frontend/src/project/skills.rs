//! Discovers the skills a workspace offers and folds them into an agent's
//! instructions. Revisions check agents' skills against it when they are
//! pinned, the root lists it, and the interactive frontend inspects it.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ansi_manifest::{AgentSpec, parse_skill};

use crate::project_revision::assets::{AgentAssets, AssetRef, load_executable_dir};
/// The reserved index filename inside `/skills/`.
pub const SKILLS_HELP_NAME: &str = "help";

/// One file inside a mounted skill directory tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillFile {
    /// Read-only regular file (`0o444`), such as `SKILL.md` or reference docs.
    Regular(Arc<[u8]>),
    /// Read-only executable file (`0o555`), such as helper scripts in `scripts/` or `bin/`.
    Executable(Arc<[u8]>),
}

/// One directory node in a mounted skill tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillNode {
    pub files: BTreeMap<String, SkillFile>,
    pub dirs: BTreeMap<String, SkillNode>,
}

/// One skill projected read-only at `/skills/<name>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedSkill {
    pub name: String,
    pub description: String,
    pub root: SkillNode,
}

use ansi_interpreter::SkillSummary;

const MAX_SKILL_TREE_DEPTH: usize = 16;
const MAX_SKILL_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SKILL_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

/// The skills a workspace offers, and what discovery had to skip.
#[derive(Clone, Debug, Default)]
pub struct SkillCatalog {
    /// Every usable skill, narrowest scope first (agent -> project -> global).
    pub skills: Vec<SkillSummary>,
    /// A `SKILL.md` that does not parse, or a name an earlier root already
    /// took, one line each.
    pub diagnostics: Vec<String>,
}

/// Discovers `skills/<name>/SKILL.md` in the workspace and under `~/.ansi/skills`.
pub fn discover_skills(workspace: &Path) -> SkillCatalog {
    discover_skills_with_private_roots(workspace, &[])
}

/// Discovers skills across optional agent-private roots (highest precedence),
/// followed by `<workspace>/skills` and `~/.ansi/skills`.
pub fn discover_skills_with_private_roots(
    workspace: &Path,
    private_roots: &[PathBuf],
) -> SkillCatalog {
    let mut roots: Vec<(PathBuf, &str)> = private_roots
        .iter()
        .map(|root| (root.clone(), "agent"))
        .collect();
    roots.push((workspace.join("skills"), "project"));
    if let Some(home) = std::env::var_os("HOME") {
        roots.push((PathBuf::from(&home).join(".ansi").join("skills"), "global"));
    }
    let mut catalog = SkillCatalog::default();
    let mut seen: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (root, scope) in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for directory in paths {
            let path = directory.join("SKILL.md");
            let Ok(source) = fs::read(&path) else {
                continue;
            };
            let fallback = directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let skill = match parse_skill(&fallback, &source) {
                Ok(skill) => skill,
                Err(error) => {
                    catalog
                        .diagnostics
                        .push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            if skill.name == SKILLS_HELP_NAME {
                catalog.diagnostics.push(format!(
                    "{}: skill name {SKILLS_HELP_NAME:?} is reserved for /skills/{SKILLS_HELP_NAME}",
                    path.display()
                ));
                continue;
            }
            if let Some(earlier) = seen.get(&skill.name) {
                catalog.diagnostics.push(format!(
                    "{}: skill {} is shadowed by {}",
                    path.display(),
                    skill.name,
                    earlier.display()
                ));
                continue;
            }
            seen.insert(skill.name.clone(), path.clone());
            catalog.skills.push(SkillSummary {
                name: skill.name,
                description: skill.description,
                path,
                scope: scope.to_owned(),
            });
        }
    }
    catalog
}

fn skill_visible_to_agent(agent: &AgentSpec, skill: &SkillSummary) -> bool {
    skill.scope == "agent" || agent.skills_inherit || agent.skills.contains(&skill.name)
}

/// Returns the agent's instructions followed by the skills it may use, so
/// the model knows what exists and where to read it. An agent without a
/// `skills:` list sees every discovered skill; a list selects by name.
#[must_use]
pub fn instructions_with_skills(agent: &AgentSpec, workspace: &Path) -> String {
    instructions_with_skills_and_roots(agent, workspace, &[])
}

/// Like [`instructions_with_skills`], also including optional agent-private
/// `skills/` roots (which always remain visible to the owning agent).
#[must_use]
pub fn instructions_with_skills_and_roots(
    agent: &AgentSpec,
    workspace: &Path,
    private_roots: &[PathBuf],
) -> String {
    let catalog = discover_skills_with_private_roots(workspace, private_roots);
    instructions_with_skill_catalog(agent, &catalog)
}

/// Renders an agent's instructions followed by its permitted skills from a
/// previously discovered [`SkillCatalog`].
#[must_use]
pub fn instructions_with_skill_catalog(agent: &AgentSpec, catalog: &SkillCatalog) -> String {
    let selected: Vec<&SkillSummary> = catalog
        .skills
        .iter()
        .filter(|skill| skill_visible_to_agent(agent, skill))
        .collect();
    let mut instructions = agent.instructions.trim().to_owned();
    instructions.push_str(&skills_section(&selected));
    instructions
}

/// Collects optional executable helpers under `<skill_dir>/bin/` for every
/// skill permitted to `agent` from a previously discovered [`SkillCatalog`].
pub fn collect_skill_bins_from_catalog(
    agent: &AgentSpec,
    catalog: &SkillCatalog,
) -> Result<BTreeMap<String, AssetRef>, String> {
    let mut bins = BTreeMap::new();
    for skill in catalog
        .skills
        .iter()
        .filter(|skill| skill_visible_to_agent(agent, skill))
    {
        let Some(skill_dir) = skill.path.parent() else {
            continue;
        };
        let bin_dir = skill_dir.join("bin");
        let entries = load_executable_dir(&bin_dir, "skill bin")
            .map_err(|error| format!("skill {} has invalid bin/: {error}", skill.name))?;
        if let Some(entries) = entries {
            for (name, asset) in entries {
                bins.entry(name).or_insert(asset);
            }
        }
    }
    Ok(bins)
}

/// Collects the read-only `/skills/<name>/` directory trees for every skill
/// permitted to `agent`, preserving scope precedence (agent -> project ->
/// global). Symlinks that escape the skill's canonical root or point
/// to directories are skipped so a skill cannot expose outside host files or
/// break unrelated sessions.
pub fn collect_mounted_skills(
    agent: &AgentSpec,
    workspace: &Path,
    private_roots: &[PathBuf],
) -> Result<Vec<MountedSkill>, String> {
    let catalog = discover_skills_with_private_roots(workspace, private_roots);
    collect_mounted_skills_from_catalog(agent, &catalog)
}

/// Collects the read-only `/skills/<name>/` directory trees for every skill
/// permitted to `agent` from a previously discovered [`SkillCatalog`].
pub fn collect_mounted_skills_from_catalog(
    agent: &AgentSpec,
    catalog: &SkillCatalog,
) -> Result<Vec<MountedSkill>, String> {
    let mut mounted = Vec::new();
    for skill in catalog
        .skills
        .iter()
        .filter(|skill| skill_visible_to_agent(agent, skill))
    {
        let Some(skill_dir) = skill.path.parent() else {
            continue;
        };
        let canonical = fs::canonicalize(skill_dir).map_err(|error| {
            format!(
                "cannot resolve skill {} directory '{}': {error}",
                skill.name,
                skill_dir.display()
            )
        })?;
        let mut remaining_bytes = MAX_SKILL_TOTAL_BYTES;
        let root = load_skill_node(&canonical, &canonical, &skill.name, 0, &mut remaining_bytes)?;
        mounted.push(MountedSkill {
            name: skill.name.clone(),
            description: skill.description.clone(),
            root,
        });
    }
    Ok(mounted)
}

fn load_skill_node(
    skill_root: &Path,
    dir: &Path,
    skill_name: &str,
    depth: usize,
    remaining_bytes: &mut u64,
) -> Result<SkillNode, String> {
    if depth > MAX_SKILL_TREE_DEPTH {
        return Err(format!(
            "skill {skill_name} exceeds maximum directory depth ({MAX_SKILL_TREE_DEPTH})"
        ));
    }
    let mut paths = Vec::new();
    let entries = fs::read_dir(dir).map_err(|error| {
        format!(
            "cannot read skill {skill_name} directory '{}': {error}",
            dir.display()
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "cannot inspect skill {skill_name} entry in '{}': {error}",
                dir.display()
            )
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    let mut node = SkillNode::default();
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(format!(
                "skill {skill_name} contains non-UTF-8 entry '{}'",
                path.display()
            ));
        };
        if name.starts_with('.') {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|error| {
            format!(
                "cannot inspect skill {skill_name} entry '{}': {error}",
                path.display()
            )
        })?;
        if meta.file_type().is_symlink() {
            // Never follow directory symlinks, broken symlinks, or symlinks
            // escaping this skill's canonical root.
            let Ok(target) = fs::canonicalize(&path) else {
                continue;
            };
            if !target.starts_with(skill_root) {
                continue;
            }
            let Ok(target_meta) = fs::metadata(&target) else {
                continue;
            };
            if !target_meta.is_file() {
                continue;
            }
            let file = read_skill_file(&target, &target_meta, skill_name, remaining_bytes)?;
            node.files.insert(name.to_owned(), file);
            continue;
        }
        if meta.is_dir() {
            let child = load_skill_node(skill_root, &path, skill_name, depth + 1, remaining_bytes)?;
            node.dirs.insert(name.to_owned(), child);
        } else if meta.is_file() {
            let file = read_skill_file(&path, &meta, skill_name, remaining_bytes)?;
            node.files.insert(name.to_owned(), file);
        }
    }
    Ok(node)
}

fn read_skill_file(
    path: &Path,
    meta: &fs::Metadata,
    skill_name: &str,
    remaining_bytes: &mut u64,
) -> Result<SkillFile, String> {
    let size = meta.len();
    if size > MAX_SKILL_FILE_BYTES {
        return Err(format!(
            "skill {skill_name} file '{}' exceeds {MAX_SKILL_FILE_BYTES} bytes",
            path.display()
        ));
    }
    if size > *remaining_bytes {
        return Err(format!(
            "skill {skill_name} exceeds total mounted size limit ({MAX_SKILL_TOTAL_BYTES} bytes)"
        ));
    }
    let bytes = fs::read(path).map_err(|error| {
        format!(
            "cannot read skill {skill_name} file '{}': {error}",
            path.display()
        )
    })?;
    *remaining_bytes = remaining_bytes.saturating_sub(bytes.len() as u64);
    if meta.permissions().mode() & 0o111 != 0 {
        Ok(SkillFile::Executable(Arc::from(bytes)))
    } else {
        Ok(SkillFile::Regular(Arc::from(bytes)))
    }
}

pub fn skills_section(skills: &[&SkillSummary]) -> String {
    let mut section = String::new();
    if skills.is_empty() {
        return section;
    }
    section.push_str(
        "\n\nSkills available under /skills; read /skills/<name>/SKILL.md before using a skill:\n",
    );
    for skill in skills {
        section.push_str(&format!(
            "- {}: {} (/skills/{}/SKILL.md)\n",
            skill.name, skill.description, skill.name
        ));
    }
    section
}

/// Reports every declared skill the workspace does not offer.
#[cfg(test)]
pub fn unknown_skills(workspace: &Path, agents: &BTreeMap<String, AgentSpec>) -> Vec<String> {
    unknown_skills_with_assets(workspace, agents, &BTreeMap::new())
}

/// Reports every declared skill the workspace (or an agent's private `skills/`)
/// does not offer, so an agent's author hears about a typo when the revision
/// loads rather than never.
pub fn unknown_skills_with_assets(
    workspace: &Path,
    agents: &BTreeMap<String, AgentSpec>,
    agent_assets: &BTreeMap<String, AgentAssets>,
) -> Vec<String> {
    let shared_catalog = discover_skills(workspace);
    let mut unknown = Vec::new();
    for agent in agents.values() {
        if agent.skills.is_empty() {
            continue;
        }
        let private_roots = agent_assets
            .get(&agent.slug)
            .map(|assets| assets.skill_roots.as_slice())
            .unwrap_or(&[]);
        let catalog = if private_roots.is_empty() {
            &shared_catalog
        } else {
            // Re-discover only for agents that own private skills.
            &discover_skills_with_private_roots(workspace, private_roots)
        };
        for name in &agent.skills {
            if !catalog.skills.iter().any(|skill| &skill.name == name) {
                unknown.push(format!(
                    "agent {} declares skill {name:?}, which is not under skills/ in the agent, workspace, or ~/.ansi/skills",
                    agent.slug
                ));
            }
        }
    }
    unknown
}
