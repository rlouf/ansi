//! Discovers, validates, hashes, and merges directory-backed agent assets:
//! `bin/` executables, `hooks/` lifecycle scripts, private `skills/`, and
//! the agent's own policy.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use ansi_substrate::hash_bytes;
use serde::{Deserialize, Serialize};

use super::ProjectError;
use super::policies::{PolicySources, load_policy};

/// Known Git-style executable hook names supported inside `agents/<slug>/hooks/`.
pub const HOOK_PRE_COMMAND: &str = "pre-command";
pub const HOOK_POST_COMMAND: &str = "post-command";
pub const HOOK_PRE_FINISH: &str = "pre-finish";
const KNOWN_HOOKS: [&str; 3] = [HOOK_PRE_COMMAND, HOOK_POST_COMMAND, HOOK_PRE_FINISH];

/// Content-addressed reference to one regular executable or script file.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssetRef {
    /// Absolute path on the host to the pinned asset file.
    pub path: PathBuf,
    /// BLAKE3 content address of the file bytes at revision load time.
    pub content_address: String,
}

impl AssetRef {
    /// Reads the file bytes and verifies that they still match `content_address`.
    pub fn read_verified(&self) -> Result<Vec<u8>, std::io::Error> {
        let bytes = fs::read(&self.path)?;
        let actual = hash_bytes(&bytes).to_string();
        if actual != self.content_address {
            return Err(std::io::Error::other(format!(
                "agent asset '{}' changed after revision load (expected {}, got {actual})",
                self.path.display(),
                self.content_address
            )));
        }
        Ok(bytes)
    }
}

/// Directory-backed executable tools, hooks, and private skills for one agent.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentAssets {
    /// Merged `bin/` executables keyed by command name (child shadows parent).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bin: BTreeMap<String, AssetRef>,
    /// Ordered `hooks/pre-command` scripts (parent before child).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_command: Vec<AssetRef>,
    /// Ordered `hooks/post-command` scripts (parent before child).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub post_command: Vec<AssetRef>,
    /// Ordered `hooks/pre-finish` scripts (parent before child).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_finish: Vec<AssetRef>,
    /// Agent-private `skills/` root directories (child-most first).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_roots: Vec<PathBuf>,
    /// Content addresses of all files under private `skills/` directories.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub private_skill_hashes: BTreeMap<String, String>,
    /// The agent's own policies, `policy.rbr` in its directory, as they
    /// were loaded (parent before child). Each one restricts further.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<PolicySources>,
}

impl AgentAssets {
    /// Returns whether the agent carries no directory-backed assets.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bin.is_empty()
            && self.pre_command.is_empty()
            && self.post_command.is_empty()
            && self.pre_finish.is_empty()
            && self.skill_roots.is_empty()
            && self.private_skill_hashes.is_empty()
            && self.policies.is_empty()
    }
}

/// Loads and validates `bin/`, `hooks/`, and `skills/` inside one agent directory.
pub(super) fn load_directory_assets(agent_dir: &Path) -> Result<AgentAssets, ProjectError> {
    let mut assets = AgentAssets::default();
    let bin_dir = agent_dir.join("bin");
    if let Some(entries) = load_executable_dir(&bin_dir, "bin")? {
        assets.bin = entries;
    }
    let hooks_dir = agent_dir.join("hooks");
    load_hooks_dir(&hooks_dir, &mut assets)?;
    let skills_dir = agent_dir.join("skills");
    load_private_skills_dir(&skills_dir, &mut assets)?;
    let name = agent_dir
        .file_name()
        .and_then(|name| name.to_str())
        .map_or_else(|| "agents".to_owned(), |slug| format!("agents/{slug}"));
    assets.policies = load_policy(agent_dir, &name)?.into_iter().collect();
    Ok(assets)
}

/// Merges parent and child directory assets according to `extends:` precedence.
pub(super) fn merge_agent_assets(parent: &AgentAssets, child: &AgentAssets) -> AgentAssets {
    let mut bin = parent.bin.clone();
    for (name, asset) in &child.bin {
        bin.insert(name.clone(), asset.clone());
    }
    let mut pre_command = parent.pre_command.clone();
    pre_command.extend(child.pre_command.iter().cloned());
    let mut post_command = parent.post_command.clone();
    post_command.extend(child.post_command.iter().cloned());
    let mut pre_finish = parent.pre_finish.clone();
    pre_finish.extend(child.pre_finish.iter().cloned());
    let mut skill_roots = child.skill_roots.clone();
    skill_roots.extend(parent.skill_roots.iter().cloned());
    let mut private_skill_hashes = parent.private_skill_hashes.clone();
    for (rel, digest) in &child.private_skill_hashes {
        private_skill_hashes.insert(rel.clone(), digest.clone());
    }
    let mut policies = parent.policies.clone();
    policies.extend(child.policies.iter().cloned());
    AgentAssets {
        bin,
        pre_command,
        post_command,
        pre_finish,
        skill_roots,
        private_skill_hashes,
        policies,
    }
}

/// Loads regular executable files from a `bin/` directory (ignoring dotfiles).
pub fn load_executable_dir(
    dir: &Path,
    kind: &str,
) -> Result<Option<BTreeMap<String, AssetRef>>, ProjectError> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect {kind} directory '{}': {error}",
                dir.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "{kind} path must be a real directory: {}",
            dir.display()
        )));
    }
    let mut entries = BTreeMap::new();
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        paths.push(entry?.path());
    }
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(ProjectError::new(format!(
                "{kind} entry has a non-UTF-8 filename: {}",
                path.display()
            )));
        };
        if name.starts_with('.') {
            continue;
        }
        if !is_valid_bin_name(name) {
            return Err(ProjectError::new(format!(
                "invalid {kind} executable name {name:?} in {}",
                dir.display()
            )));
        }
        let asset = load_executable_file(&path, kind)?;
        entries.insert(name.to_owned(), asset);
    }
    Ok(Some(entries))
}

fn load_hooks_dir(dir: &Path, assets: &mut AgentAssets) -> Result<(), ProjectError> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect hooks directory '{}': {error}",
                dir.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "hooks path must be a real directory: {}",
            dir.display()
        )));
    }
    for hook_name in KNOWN_HOOKS {
        let path = dir.join(hook_name);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(ProjectError::new(format!(
                    "cannot inspect hook '{}': {error}",
                    path.display()
                )));
            }
            Ok(_) => {}
        }
        let asset = load_executable_file(&path, "hook")?;
        match hook_name {
            HOOK_PRE_COMMAND => assets.pre_command.push(asset),
            HOOK_POST_COMMAND => assets.post_command.push(asset),
            HOOK_PRE_FINISH => assets.pre_finish.push(asset),
            _ => {}
        }
    }
    Ok(())
}

fn load_executable_file(path: &Path, kind: &str) -> Result<AssetRef, ProjectError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        ProjectError::new(format!(
            "cannot inspect {kind} '{}': {error}",
            path.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ProjectError::new(format!(
            "{kind} entry cannot be a symbolic link: {}",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(ProjectError::new(format!(
            "{kind} entry must be a regular file: {}",
            path.display()
        )));
    }
    if metadata.permissions().mode() & 0o111 == 0 {
        return Err(ProjectError::new(format!(
            "{kind} '{}' is not executable (run chmod +x)",
            path.display()
        )));
    }
    let canonical = fs::canonicalize(path)?;
    let bytes = fs::read(&canonical)?;
    Ok(AssetRef {
        path: canonical,
        content_address: hash_bytes(&bytes).to_string(),
    })
}

fn load_private_skills_dir(dir: &Path, assets: &mut AgentAssets) -> Result<(), ProjectError> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect agent skills directory '{}': {error}",
                dir.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "agent skills path must be a real directory: {}",
            dir.display()
        )));
    }
    let canonical = fs::canonicalize(dir)?;
    let mut hashes = BTreeMap::new();
    hash_tree(&canonical, &canonical, &mut hashes)?;
    assets.skill_roots.push(canonical);
    assets.private_skill_hashes = hashes;
    Ok(())
}

fn hash_tree(
    root: &Path,
    current: &Path,
    out: &mut BTreeMap<String, String>,
) -> Result<(), ProjectError> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(current)? {
        paths.push(entry?.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(ProjectError::new(format!(
                "agent skill entry cannot be a symbolic link: {}",
                path.display()
            )));
        }
        if meta.is_dir() {
            hash_tree(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path.strip_prefix(root)?;
            let rel_key = rel.to_string_lossy().replace('\\', "/");
            let bytes = fs::read(&path)?;
            out.insert(rel_key, hash_bytes(&bytes).to_string());
        }
    }
    Ok(())
}

fn is_valid_bin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Checks whether a hook script file looks runnable (shebang or ELF/Mach-O binary).
pub fn hook_has_valid_header(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.starts_with(b"#!")
        || bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"\xcf\xfa\xed\xfe")
        || bytes.starts_with(b"\xca\xfe\xba\xbe")
}
