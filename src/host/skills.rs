//! Discovers the skills a workspace offers and folds them into an agent's
//! instructions. Revisions check agents' skills against it when they are
//! pinned, the root lists it, and the interactive frontend inspects it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use ansi_manifest::{AgentSpec, parse_skill};

use crate::interpreter::SkillSummary;

/// The skills a workspace offers, and what discovery had to skip.
#[derive(Clone, Debug, Default)]
pub(crate) struct SkillCatalog {
    /// Every usable skill, project skills before global ones.
    pub skills: Vec<SkillSummary>,
    /// A `SKILL.md` that does not parse, or a name an earlier root already
    /// took, one line each.
    pub diagnostics: Vec<String>,
}

/// Discovers `skills/<name>/SKILL.md` in the workspace and under `~/.ansi`.
pub(crate) fn discover_skills(workspace: &Path) -> SkillCatalog {
    let mut roots = vec![(workspace.join("skills"), "project")];
    if let Some(home) = std::env::var_os("HOME") {
        roots.push((PathBuf::from(&home).join(".ansi").join("skills"), "global"));
        roots.push((PathBuf::from(&home).join(".ansi").join("plugins"), "plugin"));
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

/// Returns the agent's instructions followed by the skills it may use, so
/// the model knows what exists and where to read it. An agent without a
/// `skills:` list sees every discovered skill; a list selects by name.
#[must_use]
pub fn instructions_with_skills(agent: &AgentSpec, workspace: &Path) -> String {
    let catalog = discover_skills(workspace);
    let selected: Vec<&SkillSummary> = catalog
        .skills
        .iter()
        .filter(|skill| agent.skills_inherit || agent.skills.contains(&skill.name))
        .collect();
    let mut instructions = agent.instructions.trim().to_owned();
    instructions.push_str(&skills_section(&selected));
    instructions
}

pub(crate) fn skills_section(skills: &[&SkillSummary]) -> String {
    let mut section = String::new();
    if skills.is_empty() {
        return section;
    }
    section
        .push_str("\n\nSkills available in this workspace; read a skill's file before using it:\n");
    for skill in skills {
        section.push_str(&format!(
            "- {}: {} ({})\n",
            skill.name,
            skill.description,
            skill.path.display()
        ));
    }
    section
}

/// Reports every declared skill the workspace does not offer, so an agent's
/// author hears about a typo when the revision loads rather than never.
pub(crate) fn unknown_skills(
    workspace: &Path,
    agents: &BTreeMap<String, AgentSpec>,
) -> Vec<String> {
    let catalog = discover_skills(workspace);
    let mut unknown = Vec::new();
    for agent in agents.values() {
        for name in &agent.skills {
            if !catalog.skills.iter().any(|skill| &skill.name == name) {
                unknown.push(format!(
                    "agent {} declares skill {name:?}, which is not under skills/ in the workspace or ~/.ansi/skills",
                    agent.slug
                ));
            }
        }
    }
    unknown
}
