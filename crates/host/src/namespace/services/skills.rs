//! Read-only `/skills` directory served over 9P for a session's permitted skills.
//!
//! Without projecting skills into the session's 9P namespace, prompts would
//! have to cite host filesystem paths that are unreachable inside the Linux VM
//! (such as `~/.ansi/skills`, `~/.ansi/plugins`, or agent-private skill roots).
//! Serving `/skills/help` and `/skills/<name>/...` directly lets every session
//! discover and read its permitted skills uniformly through files, with writes
//! refused at the 9P boundary and unpermitted skills absent (`ENOENT`).

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, RwLock};

use ansi_ninep::{Entry, Listing};

/// The reserved index filename inside `/skills/`.
pub(crate) const SKILLS_HELP_NAME: &str = "help";

/// One file inside a mounted skill directory tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SkillFile {
    /// Read-only regular file (`0o444`), such as `SKILL.md` or reference docs.
    Regular(Arc<[u8]>),
    /// Read-only executable file (`0o555`), such as helper scripts in `scripts/` or `bin/`.
    Executable(Arc<[u8]>),
}

/// One directory node in a mounted skill tree.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SkillNode {
    pub(crate) files: BTreeMap<String, SkillFile>,
    pub(crate) dirs: BTreeMap<String, SkillNode>,
}

/// One skill projected read-only at `/skills/<name>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MountedSkill {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) root: SkillNode,
}

/// Dynamic read-only `/skills` directory mounted in every session's 9P namespace.
#[derive(Default)]
pub(crate) struct SkillsDirectory {
    skills: Arc<RwLock<BTreeMap<String, MountedSkill>>>,
}

impl SkillsDirectory {
    /// Atomically replaces the session's visible skills for the active turn.
    pub(crate) fn replace(&self, mounted: Vec<MountedSkill>) -> io::Result<()> {
        let mut next = BTreeMap::new();
        for skill in mounted {
            validate_skill_mount_name(&skill.name)?;
            if next.insert(skill.name.clone(), skill).is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "duplicate skill name in mount set",
                ));
            }
        }
        let mut guard = self
            .skills
            .write()
            .map_err(|_poison| io::Error::other("skills directory lock poisoned"))?;
        *guard = next;
        Ok(())
    }
}

impl Listing for SkillsDirectory {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .skills
            .read()
            .map_err(|_poison| io::Error::other("skills directory lock poisoned"))?;
        let mut out = Vec::with_capacity(guard.len() + 1);
        out.push((
            SKILLS_HELP_NAME.to_owned(),
            Entry::File(render_help(&guard)),
        ));
        for name in guard.keys() {
            out.push((
                name.clone(),
                Entry::Directory(Arc::new(SkillSubdir {
                    skills: Arc::clone(&self.skills),
                    skill: name.clone(),
                    path: Vec::new(),
                })),
            ));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .skills
            .read()
            .map_err(|_poison| io::Error::other("skills directory lock poisoned"))?;
        if name == SKILLS_HELP_NAME {
            return Ok(Some(Entry::File(render_help(&guard))));
        }
        Ok(guard.contains_key(name).then(|| {
            Entry::Directory(Arc::new(SkillSubdir {
                skills: Arc::clone(&self.skills),
                skill: name.to_owned(),
                path: Vec::new(),
            }))
        }))
    }
}

fn render_help(skills: &BTreeMap<String, MountedSkill>) -> Arc<[u8]> {
    if skills.is_empty() {
        return Arc::from(b"No skills are mounted for this session.\n".as_slice());
    }
    let mut text = String::from(
        "Skills available in this session; read /skills/<name>/SKILL.md before using a skill:\n\n",
    );
    for skill in skills.values() {
        text.push_str(&format!(
            "- {}: {} (/skills/{}/SKILL.md)\n",
            skill.name, skill.description, skill.name
        ));
    }
    Arc::from(text.into_bytes())
}

struct SkillSubdir {
    skills: Arc<RwLock<BTreeMap<String, MountedSkill>>>,
    skill: String,
    path: Vec<String>,
}

impl SkillSubdir {
    fn resolve<'a>(&self, map: &'a BTreeMap<String, MountedSkill>) -> Option<&'a SkillNode> {
        let mut node = &map.get(&self.skill)?.root;
        for segment in &self.path {
            node = node.dirs.get(segment)?;
        }
        Some(node)
    }

    fn file_entry(file: &SkillFile) -> Entry {
        match file {
            SkillFile::Regular(bytes) => Entry::File(Arc::clone(bytes)),
            SkillFile::Executable(bytes) => Entry::Executable(Arc::clone(bytes)),
        }
    }
}

impl Listing for SkillSubdir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .skills
            .read()
            .map_err(|_poison| io::Error::other("skills directory lock poisoned"))?;
        let Some(node) = self.resolve(&guard) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(node.dirs.len() + node.files.len());
        for dir_name in node.dirs.keys() {
            let mut next_path = self.path.clone();
            next_path.push(dir_name.clone());
            out.push((
                dir_name.clone(),
                Entry::Directory(Arc::new(SkillSubdir {
                    skills: Arc::clone(&self.skills),
                    skill: self.skill.clone(),
                    path: next_path,
                })),
            ));
        }
        for (file_name, file) in &node.files {
            out.push((file_name.clone(), Self::file_entry(file)));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .skills
            .read()
            .map_err(|_poison| io::Error::other("skills directory lock poisoned"))?;
        let Some(node) = self.resolve(&guard) else {
            return Ok(None);
        };
        if let Some(file) = node.files.get(name) {
            return Ok(Some(Self::file_entry(file)));
        }
        if node.dirs.contains_key(name) {
            let mut next_path = self.path.clone();
            next_path.push(name.to_owned());
            return Ok(Some(Entry::Directory(Arc::new(SkillSubdir {
                skills: Arc::clone(&self.skills),
                skill: self.skill.clone(),
                path: next_path,
            }))));
        }
        Ok(None)
    }
}

fn validate_skill_mount_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name == SKILLS_HELP_NAME
        || name.contains('/')
        || name.contains('\0')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid mounted skill name {name:?}"),
        ));
    }
    Ok(())
}
