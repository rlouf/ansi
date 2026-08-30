//! Discovers, selects, and reads interoperable Agent Skills packages.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

const MAX_DEPTH: usize = 8;
const MAX_DIRECTORIES: usize = 4_096;
const MAX_MANIFEST_BYTES: u64 = 256 * 1_024;
const MAX_SKILLS: usize = 512;
const MAX_RESOURCES: usize = 2_048;
const MAX_RESOURCE_BYTES: u64 = 1024 * 1_024;

/// Identifies the scope from which a skill was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// Indicates an explicitly configured root.
    Explicit,
    /// Indicates a root between the workspace and Git root.
    Project,
    /// Indicates a root below the user's home.
    Global,
}

/// Identifies a content-addressed skill value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SkillDigest(String);

impl SkillDigest {
    /// Returns the domain-separated digest text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Stores one immutable parsed SKILL.md value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillManifest {
    /// Stores the model-visible skill name.
    pub name: String,
    /// Stores the model-visible discovery description.
    pub description: String,
    /// Retains optional standard license metadata.
    pub license: Option<String>,
    /// Retains optional standard compatibility metadata.
    pub compatibility: Option<String>,
    /// Retains optional standard metadata values.
    pub metadata: BTreeMap<String, serde_json::Value>,
    /// Retains informative allowed-tools metadata without granting authority.
    pub allowed_tools: Option<serde_json::Value>,
    /// Stores the exact Markdown body without YAML frontmatter.
    pub body: String,
    /// Stores the discovered SKILL.md path.
    pub discovered_path: PathBuf,
    /// Stores the canonical root used to contain resource reads.
    pub canonical_root: PathBuf,
    /// Stores the discovery scope.
    pub scope: SkillScope,
    /// Stores bounded, ordered resource paths relative to the root.
    pub resources: Vec<PathBuf>,
    /// Stores a digest of the exact SKILL.md bytes.
    pub digest: SkillDigest,
}

/// Identifies the severity of a skill diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticSeverity {
    /// Indicates a recoverable incompatibility or collision.
    Warning,
    /// Indicates a candidate that could not be cataloged.
    Error,
}

/// Stores one stable discovery or selection diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDiagnostic {
    /// Stores the severity.
    pub severity: SkillDiagnosticSeverity,
    /// Stores a machine-readable category.
    pub code: String,
    /// Stores bounded human-readable detail.
    pub message: String,
    /// Stores the affected path when one exists.
    pub path: Option<PathBuf>,
}

/// Stores a candidate hidden by normal precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowedSkill {
    /// Stores the colliding name.
    pub name: String,
    /// Stores the selected manifest path.
    pub selected: PathBuf,
    /// Stores the hidden manifest path.
    pub shadowed: PathBuf,
}

/// Stores the exact selected catalog and discovery diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCatalogSnapshot {
    /// Stores effective manifests in precedence order.
    pub effective: Vec<SkillManifest>,
    /// Stores hidden candidates.
    pub shadowed: Vec<ShadowedSkill>,
    /// Stores stable discovery and filtering diagnostics.
    pub diagnostics: Vec<SkillDiagnostic>,
    /// Stores the ordered catalog digest.
    pub digest: SkillDigest,
}

impl SkillCatalogSnapshot {
    /// Creates an empty catalog.
    #[must_use]
    pub fn empty() -> Self {
        catalog(Vec::new(), Vec::new(), Vec::new())
    }

    /// Returns one effective manifest by exact name.
    #[must_use]
    #[allow(clippy::manual_find)]
    pub fn get(&self, name: &str) -> Option<&SkillManifest> {
        for manifest in &self.effective {
            if manifest.name == name {
                return Some(manifest);
            }
        }
        None
    }
}

/// Selects a subset of the merged effective catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillSelector {
    /// Selects every effective skill.
    All,
    /// Selects no skills.
    None,
    /// Selects project and explicit skills.
    Project,
    /// Selects global skills.
    Global,
    /// Selects exact effective names.
    Only(Vec<String>),
}

impl SkillSelector {
    /// Parses one required CLI selector value.
    ///
    /// # Errors
    ///
    /// Returns SkillError for unsupported or empty selectors.
    pub fn parse(value: &str) -> Result<Self, SkillError> {
        match value {
            "all" => Ok(Self::All),
            "none" => Ok(Self::None),
            "project" => Ok(Self::Project),
            "global" => Ok(Self::Global),
            value => {
                let Some(value) = value.strip_prefix("only:") else {
                    return Err(SkillError::Selection(format!(
                        "invalid skill selector {value}; expected all, none, project, global, or only:NAME[,NAME...]"
                    )));
                };
                let mut names = Vec::new();
                for name in value.split(',') {
                    let name = name.trim();
                    if name.is_empty() {
                        return Err(SkillError::Selection(
                            "only: requires at least one non-empty skill name".to_owned(),
                        ));
                    }
                    if !names.iter().any(|selected| selected == name) {
                        names.push(name.to_owned());
                    }
                }
                Ok(Self::Only(names))
            }
        }
    }
}

/// Configures discovery independently of capabilities and worlds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiscoveryPolicy {
    default_roots: bool,
    explicit_roots: Vec<PathBuf>,
    home: Option<PathBuf>,
}

impl SkillDiscoveryPolicy {
    /// Creates default project and user discovery behavior.
    #[must_use]
    pub fn defaults() -> Self {
        Self {
            default_roots: true,
            explicit_roots: Vec::new(),
            home: env::var_os("HOME").map(PathBuf::from),
        }
    }

    /// Creates ambient-free discovery from exact roots.
    #[must_use]
    pub fn explicit(roots: Vec<PathBuf>) -> Self {
        Self {
            default_roots: false,
            explicit_roots: roots,
            home: None,
        }
    }

    /// Adds one higher-precedence root.
    #[must_use]
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.explicit_roots.push(root.into());
        self
    }
}

impl Default for SkillDiscoveryPolicy {
    fn default() -> Self {
        Self::defaults()
    }
}

/// Stores one durable skill activation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillActivation {
    /// Stores the immutable activated manifest.
    pub manifest: SkillManifest,
}

/// Stores one exact, bounded skill resource result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResourceRead {
    /// Stores the active skill name.
    pub skill: String,
    /// Binds the resource to the immutable manifest that authorized its read.
    pub manifest_digest: SkillDigest,
    /// Stores the normalized relative path.
    pub path: PathBuf,
    /// Stores the exact UTF-8 contents.
    pub contents: String,
    /// Stores the exact resource digest.
    pub digest: SkillDigest,
}

/// Reports selection or resource failures.
#[derive(Debug)]
pub enum SkillError {
    /// Reports invalid selection input.
    Selection(String),
    /// Reports a rejected resource request.
    Resource(String),
}

impl fmt::Display for SkillError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Selection(message) | Self::Resource(message) => formatter.write_str(message),
        }
    }
}

impl Error for SkillError {}

#[derive(Deserialize)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    #[serde(default)]
    metadata: BTreeMap<String, serde_yaml_ng::Value>,
    #[serde(rename = "allowed-tools")]
    allowed_tools: Option<serde_yaml_ng::Value>,
}

struct DiscoveryRoot {
    path: PathBuf,
    scope: SkillScope,
}

/// Discovers and selects one workspace-bound catalog.
///
/// # Errors
///
/// Returns SkillError when an exact selector names an unavailable skill.
pub fn discover_skills(
    workspace: &Path,
    policy: &SkillDiscoveryPolicy,
    selector: &SkillSelector,
) -> Result<SkillCatalogSnapshot, SkillError> {
    let mut effective = BTreeMap::new();
    let mut order = Vec::new();
    let mut shadowed = Vec::new();
    let mut diagnostics = Vec::new();
    let mut visited = 0_usize;
    let mut candidates = 0_usize;
    for root in roots(workspace, policy) {
        discover_root(
            &root,
            &mut effective,
            &mut order,
            &mut shadowed,
            &mut diagnostics,
            &mut visited,
            &mut candidates,
        );
    }
    let mut manifests = Vec::new();
    for name in order {
        let Some(manifest) = effective.remove(&name) else {
            continue;
        };
        manifests.push(manifest);
    }
    let manifests = select(manifests, selector)?;
    Ok(catalog(manifests, shadowed, diagnostics))
}

fn roots(workspace: &Path, policy: &SkillDiscoveryPolicy) -> Vec<DiscoveryRoot> {
    let mut roots = Vec::new();
    for root in &policy.explicit_roots {
        roots.push(DiscoveryRoot {
            path: if root.is_absolute() {
                root.clone()
            } else {
                workspace.join(root)
            },
            scope: SkillScope::Explicit,
        });
    }
    if !policy.default_roots {
        return roots;
    }
    let git_root = git_root(workspace);
    let mut current = Some(workspace);
    while let Some(directory) = current {
        for relative in [".ansi/skills", ".agents/skills"] {
            roots.push(DiscoveryRoot {
                path: directory.join(relative),
                scope: SkillScope::Project,
            });
        }
        if directory == git_root {
            break;
        }
        current = directory.parent();
    }
    if let Some(home) = &policy.home {
        for relative in [".ansi/skills", ".agents/skills"] {
            roots.push(DiscoveryRoot {
                path: home.join(relative),
                scope: SkillScope::Global,
            });
        }
    }
    roots
}

fn git_root(workspace: &Path) -> &Path {
    let mut current = Some(workspace);
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return directory;
        }
        current = directory.parent();
    }
    workspace
}

#[allow(clippy::too_many_arguments)]
fn discover_root(
    root: &DiscoveryRoot,
    effective: &mut BTreeMap<String, SkillManifest>,
    order: &mut Vec<String>,
    shadowed: &mut Vec<ShadowedSkill>,
    diagnostics: &mut Vec<SkillDiagnostic>,
    visited: &mut usize,
    candidates: &mut usize,
) {
    if !root.path.is_dir() {
        return;
    }
    let mut queue = VecDeque::from([(root.path.clone(), 0_usize)]);
    while let Some((directory, depth)) = queue.pop_front() {
        if *visited >= MAX_DIRECTORIES || *candidates >= MAX_SKILLS {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Error,
                "discovery_limit",
                "skill discovery reached a safety limit",
                Some(directory),
            );
            return;
        }
        *visited = visited.saturating_add(1);
        let path = directory.join("SKILL.md");
        if path.is_file() {
            *candidates = candidates.saturating_add(1);
            let Some(manifest) = parse_manifest(&path, root.scope, diagnostics) else {
                continue;
            };
            if let Some(winner) = effective.get(&manifest.name) {
                shadowed.push(ShadowedSkill {
                    name: manifest.name.clone(),
                    selected: winner.discovered_path.clone(),
                    shadowed: manifest.discovered_path.clone(),
                });
                diag(
                    diagnostics,
                    SkillDiagnosticSeverity::Warning,
                    "shadowed",
                    format!(
                        "selected {} and shadowed {}",
                        winner.discovered_path.display(),
                        manifest.discovered_path.display()
                    ),
                    Some(manifest.discovered_path),
                );
            } else {
                order.push(manifest.name.clone());
                effective.insert(manifest.name.clone(), manifest);
            }
            continue;
        }
        if depth >= MAX_DEPTH {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Warning,
                "depth_limit",
                "skill discovery reached its depth limit",
                Some(directory),
            );
            continue;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut paths = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Some(name) = path.file_name() else {
                continue;
            };
            if path.is_dir() && !skip(&name.to_string_lossy()) {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths {
            queue.push_back((path, depth.saturating_add(1)));
        }
    }
}

fn skip(name: &str) -> bool {
    match name {
        ".git" | "node_modules" | "target" | "build" | "dist" | ".next" => true,
        _name => false,
    }
}

#[allow(clippy::manual_map)]
fn parse_manifest(
    path: &Path,
    scope: SkillScope,
    diagnostics: &mut Vec<SkillDiagnostic>,
) -> Option<SkillManifest> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Error,
                "manifest_metadata",
                error.to_string(),
                Some(path.to_path_buf()),
            );
            return None;
        }
    };
    if metadata.len() > MAX_MANIFEST_BYTES {
        diag(
            diagnostics,
            SkillDiagnosticSeverity::Error,
            "manifest_size",
            "skill manifest is too large",
            Some(path.to_path_buf()),
        );
        return None;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Error,
                "manifest_read",
                error.to_string(),
                Some(path.to_path_buf()),
            );
            return None;
        }
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) => {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Error,
                "manifest_utf8",
                error.to_string(),
                Some(path.to_path_buf()),
            );
            return None;
        }
    };
    let Some((yaml, body)) = frontmatter(text) else {
        diag(
            diagnostics,
            SkillDiagnosticSeverity::Error,
            "frontmatter_missing",
            "manifest must start with YAML frontmatter",
            Some(path.to_path_buf()),
        );
        return None;
    };
    let value = match serde_yaml_ng::from_str::<Frontmatter>(yaml) {
        Ok(value) => value,
        Err(error) => {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Error,
                "frontmatter_yaml",
                error.to_string(),
                Some(path.to_path_buf()),
            );
            return None;
        }
    };
    let name = value.name.unwrap_or_default().trim().to_owned();
    let description = value.description.unwrap_or_default().trim().to_owned();
    if name.is_empty() || description.is_empty() {
        diag(
            diagnostics,
            SkillDiagnosticSeverity::Error,
            "required_field",
            "manifest name and description are required",
            Some(path.to_path_buf()),
        );
        return None;
    }
    let root = path.parent()?;
    let canonical_root = match fs::canonicalize(root) {
        Ok(root) => root,
        Err(error) => {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Error,
                "canonical_root",
                error.to_string(),
                Some(root.to_path_buf()),
            );
            return None;
        }
    };
    let parent_name = match root.file_name() {
        Some(name) => Some(name.to_string_lossy().into_owned()),
        None => None,
    };
    if parent_name.as_deref() != Some(name.as_str()) {
        diag(
            diagnostics,
            SkillDiagnosticSeverity::Warning,
            "directory_name",
            format!("skill name {name} differs from its directory"),
            Some(path.to_path_buf()),
        );
    }
    if !valid_name(&name) {
        diag(
            diagnostics,
            SkillDiagnosticSeverity::Warning,
            "name_format",
            format!("skill name {name} is not strict lowercase-hyphen form"),
            Some(path.to_path_buf()),
        );
    }
    let resources = resources(&canonical_root, diagnostics);
    let mut hasher = blake3::Hasher::new_derive_key("ansi 2026-08 skill manifest v1");
    hasher.update(&bytes);
    let mut metadata = BTreeMap::new();
    for (key, value) in value.metadata {
        if let Ok(value) = serde_json::to_value(value) {
            metadata.insert(key, value);
        }
    }
    Some(SkillManifest {
        name,
        description,
        license: value.license,
        compatibility: value.compatibility,
        metadata,
        allowed_tools: value
            .allowed_tools
            .and_then(|value| serde_json::to_value(value).ok()),
        body: body.to_owned(),
        discovered_path: path.to_path_buf(),
        canonical_root,
        scope,
        resources,
        digest: SkillDigest(format!("skill:{}", hasher.finalize().to_hex())),
    })
}

fn frontmatter(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix("---")?;
    let text = text
        .strip_prefix("\r\n")
        .or_else(|| text.strip_prefix('\n'))?;
    let mut offset = 0_usize;
    for line in text.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Some((&text[..offset], &text[offset.saturating_add(line.len())..]));
        }
        offset = offset.saturating_add(line.len());
    }
    None
}

fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') || name.ends_with('-') {
        return false;
    }
    let mut hyphen = false;
    for character in name.chars() {
        let valid =
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-';
        if !valid || (hyphen && character == '-') {
            return false;
        }
        hyphen = character == '-';
    }
    true
}

fn resources(root: &Path, diagnostics: &mut Vec<SkillDiagnostic>) -> Vec<PathBuf> {
    let mut resources = Vec::new();
    let mut queue = VecDeque::from([(root.to_path_buf(), 0_usize)]);
    while let Some((directory, depth)) = queue.pop_front() {
        if resources.len() >= MAX_RESOURCES {
            diag(
                diagnostics,
                SkillDiagnosticSeverity::Warning,
                "resource_limit",
                "skill resource enumeration reached its limit",
                Some(root.to_path_buf()),
            );
            break;
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        let mut paths = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            paths.push(entry.path());
        }
        paths.sort();
        for path in paths {
            if path == root.join("SKILL.md") {
                continue;
            }
            if path.is_dir() && depth < MAX_DEPTH {
                let Some(name) = path.file_name() else {
                    continue;
                };
                if !skip(&name.to_string_lossy()) {
                    queue.push_back((path, depth.saturating_add(1)));
                }
            } else if path.is_file() {
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                resources.push(relative.to_path_buf());
            }
        }
    }
    resources.sort();
    resources
}

fn select(
    manifests: Vec<SkillManifest>,
    selector: &SkillSelector,
) -> Result<Vec<SkillManifest>, SkillError> {
    match selector {
        SkillSelector::All => Ok(manifests),
        SkillSelector::None => Ok(Vec::new()),
        SkillSelector::Project => {
            let mut selected = Vec::new();
            for manifest in manifests {
                match manifest.scope {
                    SkillScope::Explicit | SkillScope::Project => selected.push(manifest),
                    SkillScope::Global => {}
                }
            }
            Ok(selected)
        }
        SkillSelector::Global => {
            let mut selected = Vec::new();
            for manifest in manifests {
                match manifest.scope {
                    SkillScope::Global => selected.push(manifest),
                    SkillScope::Explicit | SkillScope::Project => {}
                }
            }
            Ok(selected)
        }
        SkillSelector::Only(names) => {
            let mut available = BTreeSet::new();
            for manifest in &manifests {
                available.insert(manifest.name.clone());
            }
            let mut unknown = Vec::new();
            for name in names {
                if !available.contains(name) {
                    unknown.push(name.clone());
                }
            }
            if !unknown.is_empty() {
                return Err(SkillError::Selection(format!(
                    "unknown skills {}; effective discovered skills are {}",
                    unknown.join(", "),
                    join_names(&available)
                )));
            }
            let mut selected = Vec::new();
            for manifest in manifests {
                if names.iter().any(|name| name == &manifest.name) {
                    selected.push(manifest);
                }
            }
            Ok(selected)
        }
    }
}

fn join_names(names: &BTreeSet<String>) -> String {
    let mut rendered = String::new();
    for name in names {
        if !rendered.is_empty() {
            rendered.push_str(", ");
        }
        rendered.push_str(name);
    }
    rendered
}

fn catalog(
    effective: Vec<SkillManifest>,
    shadowed: Vec<ShadowedSkill>,
    diagnostics: Vec<SkillDiagnostic>,
) -> SkillCatalogSnapshot {
    let mut hasher = blake3::Hasher::new_derive_key("ansi 2026-08 skill catalog v1");
    for manifest in &effective {
        hasher.update(manifest.name.as_bytes());
        hasher.update(&[0]);
        hasher.update(manifest.digest.as_str().as_bytes());
        hasher.update(&[0]);
    }
    SkillCatalogSnapshot {
        effective,
        shadowed,
        diagnostics,
        digest: SkillDigest(format!("skillcat:{}", hasher.finalize().to_hex())),
    }
}

/// Reads one UTF-8 resource from an active manifest root.
///
/// # Errors
///
/// Returns SkillError for unsafe paths, unsupported files, non-UTF-8 contents,
/// and size-limit violations.
pub fn read_skill_resource(
    manifest: &SkillManifest,
    requested: &Path,
) -> Result<SkillResourceRead, SkillError> {
    if requested.as_os_str().is_empty() || requested.is_absolute() {
        return Err(SkillError::Resource(
            "skill resource path must be non-empty and relative".to_owned(),
        ));
    }
    let mut normalized = PathBuf::new();
    for component in requested.components() {
        match component {
            Component::Normal(component) => normalized.push(component),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SkillError::Resource(
                    "skill resource path cannot contain parent traversal".to_owned(),
                ));
            }
        }
    }
    let path = fs::canonicalize(manifest.canonical_root.join(&normalized))
        .map_err(|error| SkillError::Resource(error.to_string()))?;
    if !path.starts_with(&manifest.canonical_root) {
        return Err(SkillError::Resource(
            "skill resource resolves outside its canonical root".to_owned(),
        ));
    }
    let metadata = fs::metadata(&path).map_err(|error| SkillError::Resource(error.to_string()))?;
    if !metadata.is_file() {
        return Err(SkillError::Resource(
            "skill resource is not a regular file".to_owned(),
        ));
    }
    if metadata.len() > MAX_RESOURCE_BYTES {
        return Err(SkillError::Resource(
            "skill resource exceeds the byte limit".to_owned(),
        ));
    }
    let bytes = fs::read(&path).map_err(|error| SkillError::Resource(error.to_string()))?;
    let contents = String::from_utf8(bytes.clone())
        .map_err(|error| SkillError::Resource(format!("skill resource is not UTF-8: {error}")))?;
    let mut hasher = blake3::Hasher::new_derive_key("ansi 2026-08 skill resource v1");
    hasher.update(&bytes);
    Ok(SkillResourceRead {
        skill: manifest.name.clone(),
        manifest_digest: manifest.digest.clone(),
        path: normalized,
        contents,
        digest: SkillDigest(format!("skillres:{}", hasher.finalize().to_hex())),
    })
}

fn diag(
    diagnostics: &mut Vec<SkillDiagnostic>,
    severity: SkillDiagnosticSeverity,
    code: impl Into<String>,
    message: impl Into<String>,
    path: Option<PathBuf>,
) {
    diagnostics.push(SkillDiagnostic {
        severity,
        code: code.into(),
        message: message.into(),
        path,
    });
}
