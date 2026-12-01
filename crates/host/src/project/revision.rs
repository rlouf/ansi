//! Loads a project and persists its immutable revisions.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use ansi_dispatch::{EventPattern, Route, SessionRule};
use ansi_manifest::{AgentSpec, EventRegistry, parse_agent};
use ansi_substrate::{canonical_json, hash_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use ansi_worktree::ChildWorkspace;
pub mod agents;
pub mod assets;
mod executors;
pub use agents::global_agents_dir as global_agents_root;
pub use assets::{AgentAssets, AssetRef};
pub use executors::{ExecutorProfile, ExecutorReuse};
use executors::{default_executor_profiles, load_executor_profiles};
#[cfg(test)]
mod tests;

const ACTIVE_PROJECT_SCHEMA: &str = "ansi.active_project";
const ACTIVE_PROJECT_VERSION: u64 = 4;
const EXECUTOR_PROFILES_FILE: &str = "executors.yaml";
const EXECUTOR_PROFILES_VERSION: u64 = 1;

static NEXT_TEMPORARY_ID: AtomicU64 = AtomicU64::new(0);

/// Reports a project-source or revision failure.
#[derive(Debug)]
pub struct ProjectError {
    detail: String,
}

impl ProjectError {
    fn new(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for ProjectError {}

impl From<ProjectError> for ansi_interpreter::InterpreterError {
    fn from(error: ProjectError) -> Self {
        ansi_interpreter::SessionError::io(error.to_string()).into()
    }
}

/// Lets `?` carry a lower-level failure into [`ProjectError`] as its message.
macro_rules! projecterror_from {
    ($($error:ty),* $(,)?) => {$(
        impl From<$error> for ProjectError {
            fn from(error: $error) -> Self {
                Self::new(error.to_string())
            }
        }
    )*};
}

projecterror_from!(
    std::io::Error,
    std::path::StripPrefixError,
    ansi_worktree::WorktreeError
);

/// Locates the editable source directory for one project.
#[derive(Clone, Debug)]
pub struct Project {
    root: PathBuf,
}

impl Project {
    /// Opens one existing project source directory.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, ProjectError> {
        let root = root.as_ref();
        let metadata = fs::symlink_metadata(root).map_err(|error| {
            ProjectError::new(format!(
                "cannot inspect project '{}': {error}",
                root.display()
            ))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(ProjectError::new(format!(
                "project is not a directory: {}",
                root.display()
            )));
        }
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    /// Returns the editable project directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Loads the current immutable revision from project source.
    pub fn revision(&self) -> Result<ProjectRevision, ProjectError> {
        ProjectRevision::load(&self.root)
    }
}

/// Describes one enabled agent in the active project revision.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ActiveAgent {
    /// Identifies the agent file and stable runtime identity.
    pub slug: String,
    /// Contains the authored display name.
    pub name: String,
    /// Contains the authored summary.
    pub description: String,
    /// Counts the agent's authored recurring schedules.
    pub schedule_count: usize,
    /// Identifies the exact loaded Markdown source.
    pub source_address: String,
}

/// Returns a safe public view of the active project revision.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct ActiveProjectStatus {
    /// Identifies the immutable active revision.
    pub revision_id: String,
    /// Lists enabled agents in slug order.
    pub agents: Vec<ActiveAgent>,
}

/// Stores immutable project revisions for active and queued work.
#[derive(Clone, Debug)]
pub struct ProjectRevisionStore {
    directory: PathBuf,
}

impl ProjectRevisionStore {
    /// Creates a store rooted at one private runtime directory.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Persists one verified revision under its content identity.
    pub fn record(&self, revision: &ProjectRevision) -> Result<(), ProjectError> {
        ensure_archive_directory(&self.directory)?;
        revision.write(&self.path_for(revision.revision_id()))
    }

    /// Loads the immutable revision identified by one queued item.
    pub fn load(&self, revision_id: &str) -> Result<Option<ProjectRevision>, ProjectError> {
        let path = self.path_for(revision_id);
        let revision = ProjectRevision::read(&path)?;
        if let Some(revision) = &revision
            && revision.revision_id() != revision_id
        {
            return Err(ProjectError::new(format!(
                "revision store has a different revision at '{}': {revision_id}",
                path.display()
            )));
        }
        Ok(revision)
    }

    fn path_for(&self, revision_id: &str) -> PathBuf {
        self.directory
            .join(format!("{}.json", hash_bytes(revision_id.as_bytes())))
    }
}

/// Stores one immutable project revision that a runtime can activate.
///
/// The source revision retains full agent declarations. Later
/// runtime stages can construct execution manifests without rereading draft
/// project files.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectRevision {
    schema: String,
    version: u64,
    project_root: PathBuf,
    revision_id: String,
    agents: BTreeMap<String, AgentSpec>,
    #[serde(default = "default_executor_profiles")]
    executor_profiles: BTreeMap<String, ExecutorProfile>,
    #[serde(default, skip_serializing_if = "event_registry_is_empty")]
    event_schemas: EventRegistry,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agent_assets: BTreeMap<String, AgentAssets>,
}

fn event_registry_is_empty(registry: &EventRegistry) -> bool {
    registry.iter().next().is_none()
}

impl ProjectRevision {
    /// Loads direct Markdown agent declarations from one project root.
    pub fn load(project_root: &Path) -> Result<Self, ProjectError> {
        let bundle = Self::load_agent_bundle(project_root)?;
        Self::from_agents_with_assets(project_root, bundle.agents, bundle.assets)
    }

    /// Loads workspace agents and their directory assets, resolving `extends:`.
    pub fn load_agent_bundle(
        project_root: &Path,
    ) -> Result<agents::LoadedAgentBundle, ProjectError> {
        agents::load_workspace_agents(project_root)
    }

    /// Loads workspace agents plus `slug` from `~/.ansi/agents/` when absent
    /// from the workspace, resolving `extends:` chains across both.
    pub fn load_agents_for_slug(
        project_root: &Path,
        slug: &str,
    ) -> Result<Option<agents::LoadedAgentSelection>, ProjectError> {
        agents::load_agents_including_global(project_root, slug)
    }

    /// Loads the optional user-global `~/.ansi/agents/default` agent when present.
    pub fn load_default_global_agent() -> Result<Option<agents::LoadedAgent>, ProjectError> {
        agents::load_default_global_agent()
    }

    /// Loads and validates optional user-global agents under `~/.ansi/agents/`.
    pub fn load_global_agents() -> Result<agents::LoadedAgentBundle, ProjectError> {
        let raw_global = agents::load_global_agents()?;
        if raw_global.is_empty() {
            return Ok(agents::LoadedAgentBundle::default());
        }
        agents::resolve_extends_map(&raw_global, &raw_global)
    }

    /// Reads and verifies the active project document when it exists.
    pub fn read(path: &Path) -> Result<Option<Self>, ProjectError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(ProjectError::new(format!(
                    "cannot read active project '{}': {error}",
                    path.display()
                )));
            }
        };
        let revision: ProjectRevision = serde_json::from_slice(&bytes).map_err(|error| {
            ProjectError::new(format!(
                "active project '{}' is invalid JSON: {error}",
                path.display()
            ))
        })?;
        revision.validate(path)?;
        Ok(Some(revision))
    }

    /// Atomically replaces the active project document.
    pub fn write(&self, path: &Path) -> Result<(), ProjectError> {
        self.validate(path)?;
        let mut bytes = serde_json::to_vec(self).map_err(|error| {
            ProjectError::new(format!(
                "cannot encode active project '{}': {error}",
                path.display()
            ))
        })?;
        bytes.push(b'\n');
        write_atomic(path, &bytes)
    }

    /// Returns the immutable revision identity.
    pub fn revision_id(&self) -> &str {
        &self.revision_id
    }

    /// Returns the project root that produced this revision.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// Returns enabled agents in stable slug order.
    pub fn active_agents(&self) -> Vec<ActiveAgent> {
        self.agents
            .values()
            .filter(|agent| agent.enabled)
            .map(|agent| ActiveAgent {
                slug: agent.slug.clone(),
                name: agent.name.clone(),
                description: agent.description.clone(),
                schedule_count: agent.schedules.len(),
                source_address: agent.content_address.to_string(),
            })
            .collect()
    }

    /// Returns an exact enabled or disabled agent declaration by slug.
    pub fn agent(&self, slug: &str) -> Option<&AgentSpec> {
        self.agents.get(slug)
    }

    /// Returns all loaded agent declarations in stable slug order.
    pub fn agents(&self) -> impl Iterator<Item = &AgentSpec> {
        self.agents.values()
    }

    /// Returns the named executor profiles selected for this revision.
    pub fn executor_profiles(&self) -> &BTreeMap<String, ExecutorProfile> {
        &self.executor_profiles
    }

    /// Returns opt-in event schemas loaded from `<project_root>/events/*.json`.
    pub fn event_schemas(&self) -> &EventRegistry {
        &self.event_schemas
    }

    /// Returns directory-backed assets (`bin/`, `hooks/`, private `skills/`)
    /// pinned for one agent, when present.
    pub fn agent_assets(&self, slug: &str) -> Option<&AgentAssets> {
        self.agent_assets.get(slug)
    }

    /// Returns all pinned agent directory assets keyed by agent slug.
    pub fn all_agent_assets(&self) -> &BTreeMap<String, AgentAssets> {
        &self.agent_assets
    }

    /// Returns the public active-revision view.
    pub fn status(&self) -> ActiveProjectStatus {
        ActiveProjectStatus {
            revision_id: self.revision_id().to_owned(),
            agents: self.active_agents(),
        }
    }

    /// Compiles enabled agent declarations into durable ingress routes.
    pub fn routes(&self) -> Result<Vec<Route>, ProjectError> {
        let mut routes = Vec::new();
        for agent in self.agents.values() {
            if !agent.enabled {
                continue;
            }
            let session = SessionRule::from_str(&agent.session).map_err(|error| {
                ProjectError::new(format!(
                    "agent {:?} has an invalid session rule: {error}",
                    agent.slug
                ))
            })?;
            routes.push(Route::new(
                agent.slug.clone(),
                agent
                    .accepts
                    .iter()
                    .cloned()
                    .map(EventPattern::new)
                    .collect(),
                session,
                agent.locks.clone(),
                Some(self.revision_id.clone()),
            ));
        }
        Ok(routes)
    }

    pub(crate) fn from_agents(
        project_root: &Path,
        agents: BTreeMap<String, AgentSpec>,
    ) -> Result<Self, ProjectError> {
        Self::from_agents_with_assets(project_root, agents, BTreeMap::new())
    }

    pub(crate) fn from_agents_with_assets(
        project_root: &Path,
        agents: BTreeMap<String, AgentSpec>,
        agent_assets: BTreeMap<String, AgentAssets>,
    ) -> Result<Self, ProjectError> {
        let project_root = fs::canonicalize(project_root).map_err(|error| {
            ProjectError::new(format!(
                "cannot resolve project root '{}': {error}",
                project_root.display()
            ))
        })?;
        let agent_assets: BTreeMap<String, AgentAssets> = agent_assets
            .into_iter()
            .filter(|(slug, assets)| agents.contains_key(slug) && !assets.is_empty())
            .collect();
        let unknown =
            crate::skills::unknown_skills_with_assets(&project_root, &agents, &agent_assets);
        if !unknown.is_empty() {
            return Err(ProjectError::new(unknown.join("; ")));
        }
        let executor_profiles = load_executor_profiles(&project_root)?;
        let event_schemas = load_event_schemas(&project_root)?;
        let mut revision = Self {
            schema: ACTIVE_PROJECT_SCHEMA.to_owned(),
            version: ACTIVE_PROJECT_VERSION,
            project_root,
            revision_id: String::new(),
            agents,
            executor_profiles,
            event_schemas,
            agent_assets,
        };
        revision.validate_provider_references(&revision.project_root)?;
        revision.revision_id = revision.expected_id()?;
        Ok(revision)
    }

    fn validate(&self, path: &Path) -> Result<(), ProjectError> {
        if self.schema != ACTIVE_PROJECT_SCHEMA || self.version != ACTIVE_PROJECT_VERSION {
            return Err(ProjectError::new(format!(
                "active project '{}' has unsupported schema or version",
                path.display()
            )));
        }
        if !self.project_root.is_absolute() {
            return Err(ProjectError::new(format!(
                "active project '{}' has a relative project root",
                path.display()
            )));
        }
        if self.agents.is_empty() {
            return Err(ProjectError::new(format!(
                "active project '{}' has no agents",
                path.display()
            )));
        }
        if !self.agents.values().any(|agent| agent.enabled) {
            return Err(ProjectError::new(format!(
                "active project '{}' has no enabled agents",
                path.display()
            )));
        }
        for (slug, agent) in &self.agents {
            if agent.slug != *slug {
                return Err(ProjectError::new(format!(
                    "active project '{}' stores agent {slug:?} under a different slug",
                    path.display()
                )));
            }
            let parsed = parse_agent(slug, agent.source.as_bytes()).map_err(|error| {
                ProjectError::new(format!(
                    "active project '{}' has invalid source for {slug:?}: {error}",
                    path.display()
                ))
            })?;
            if parsed != *agent {
                return Err(ProjectError::new(format!(
                    "active project '{}' has altered source metadata for {slug:?}",
                    path.display()
                )));
            }
        }
        self.validate_provider_references(path)?;
        let expected = self.expected_id()?;
        if self.revision_id != expected {
            return Err(ProjectError::new(format!(
                "active project '{}' has an invalid revision id",
                path.display()
            )));
        }
        Ok(())
    }

    fn expected_id(&self) -> Result<String, ProjectError> {
        let mut value = serde_json::json!({
            "schema": self.schema,
            "version": self.version,
            "project_root": self.project_root,
            "agents": self.agents,
            "executor_profiles": self.executor_profiles,
        });
        if !event_registry_is_empty(&self.event_schemas)
            && let Some(object) = value.as_object_mut()
        {
            object.insert(
                "event_schemas".to_owned(),
                serde_json::to_value(&self.event_schemas).map_err(|error| {
                    ProjectError::new(format!("cannot encode event schemas: {error}"))
                })?,
            );
        }
        if !self.agent_assets.is_empty()
            && let Some(object) = value.as_object_mut()
        {
            object.insert(
                "agent_assets".to_owned(),
                serde_json::to_value(&self.agent_assets).map_err(|error| {
                    ProjectError::new(format!("cannot encode agent assets: {error}"))
                })?,
            );
        }
        let bytes = canonical_json(&value).map_err(|error| {
            ProjectError::new(format!("cannot calculate project revision id: {error}"))
        })?;
        Ok(format!("project:{}", hash_bytes(&bytes)))
    }

    fn validate_provider_references(&self, path: &Path) -> Result<(), ProjectError> {
        for agent in self.agents.values().filter(|agent| agent.enabled) {
            let Some(executor_profile) = self.executor_profiles.get(&agent.executor.provider)
            else {
                return Err(ProjectError::new(format!(
                    "active project '{}' has agent {:?} with unavailable executor profile {:?}",
                    path.display(),
                    agent.slug,
                    agent.executor.provider
                )));
            };
            if executor_profile.provider() != "local" {
                return Err(ProjectError::new(format!(
                    "active project '{}' has agent {:?} with executor driver {:?}, but no executor driver is installed",
                    path.display(),
                    agent.slug,
                    executor_profile.provider()
                )));
            }
            if let Some(model) = &agent.model {
                crate::model::validate_profile(model, &self.project_root).map_err(|error| {
                    ProjectError::new(format!(
                        "active project '{}' has agent {:?} with unavailable model {:?}: {error}",
                        path.display(),
                        agent.slug,
                        model.profile().unwrap_or("default")
                    ))
                })?;
            }
        }
        Ok(())
    }
}

/// Loads opt-in JSON Schema files from `<project_root>/events/*.json`.
///
/// An absent `events/` directory is normal: event schemas are optional until a
/// project adds them for payload validation.
fn load_event_schemas(project_root: &Path) -> Result<EventRegistry, ProjectError> {
    let mut registry = EventRegistry::new();
    let directory = project_root.join("events");
    let metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(registry),
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect events directory '{}': {error}",
                directory.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "events path is not a directory: {}",
            directory.display()
        )));
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(ProjectError::new(format!(
                "event schema entry is a symbolic link: {}",
                path.display()
            )));
        }
        if file_type.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    paths.sort();
    for path in paths {
        let Some(event_type) = path.file_stem().and_then(|stem| stem.to_str()) else {
            return Err(ProjectError::new(format!(
                "event schema filename must be UTF-8: {}",
                path.display()
            )));
        };
        let bytes = fs::read(&path)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
            ProjectError::new(format!(
                "event schema '{}' is invalid JSON: {error}",
                path.display()
            ))
        })?;
        let Some(schema) = value.as_object() else {
            return Err(ProjectError::new(format!(
                "event schema '{}' must be a JSON object",
                path.display()
            )));
        };
        registry
            .register(event_type, Some(schema.clone()))
            .map_err(|error| {
                ProjectError::new(format!("event schema '{}': {error}", path.display()))
            })?;
    }
    Ok(registry)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ProjectError> {
    let parent = path.parent().ok_or_else(|| {
        ProjectError::new(format!(
            "active project path has no parent: {}",
            path.display()
        ))
    })?;
    let parent_metadata = fs::metadata(parent).map_err(|error| {
        ProjectError::new(format!(
            "cannot inspect active project directory '{}': {error}",
            parent.display()
        ))
    })?;
    if !parent_metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "active project parent is not a directory: {}",
            parent.display()
        )));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(ProjectError::new(format!(
                "active project path is not a regular file: {}",
                path.display()
            )));
        }
        Ok(_metadata) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect active project '{}': {error}",
                path.display()
            )));
        }
    }

    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            ProjectError::new(format!(
                "active project path has no UTF-8 name: {}",
                path.display()
            ))
        })?;
    let temporary = loop {
        let id = NEXT_TEMPORARY_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), id));
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate);
        match opened {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(ProjectError::new(format!(
                    "cannot create active project temporary file in '{}': {error}",
                    parent.display()
                )));
            }
        }
    };
    let (temporary_path, mut temporary_file) = temporary;
    let result = temporary_file
        .write_all(bytes)
        .and_then(|()| temporary_file.sync_all())
        .map_err(|error| {
            ProjectError::new(format!(
                "cannot write active project temporary file '{}': {error}",
                temporary_path.display()
            ))
        });
    drop(temporary_file);
    if let Err(error) = result {
        let _removed = fs::remove_file(&temporary_path);
        return Err(error);
    }
    fs::rename(&temporary_path, path).map_err(|error| {
        let _removed = fs::remove_file(&temporary_path);
        ProjectError::new(format!(
            "cannot activate project '{}': {error}",
            path.display()
        ))
    })?;
    Ok(())
}

fn ensure_archive_directory(directory: &Path) -> Result<(), ProjectError> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(ProjectError::new(format!(
                "revision archive is not a directory: {}",
                directory.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(directory).map_err(|error| {
                ProjectError::new(format!(
                    "cannot create revision archive '{}': {error}",
                    directory.display()
                ))
            })?;
        }
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect revision archive '{}': {error}",
                directory.display()
            )));
        }
    }
    let metadata = fs::symlink_metadata(directory).map_err(|error| {
        ProjectError::new(format!(
            "cannot inspect revision archive '{}': {error}",
            directory.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ProjectError::new(format!(
            "revision archive is not a directory: {}",
            directory.display()
        )));
    }
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).map_err(|error| {
        ProjectError::new(format!(
            "cannot secure revision archive '{}': {error}",
            directory.display()
        ))
    })?;
    Ok(())
}

/// Converts a verified authored project into deterministic runtime routes.
///
/// Disabled agents are omitted. The manifest's slug order becomes the stable
/// route order, and authored accepted event types retain exact-match semantics.
///
/// # Examples
///
/// ```
/// # fn convert(
/// #     manifest: &ansi_manifest::ProjectManifest,
/// # ) -> Result<(), ansi_manifest::ManifestError> {
/// let routes = ansi_host::routes_from_project(manifest)?;
/// assert!(routes.iter().all(|route| !route.agent_id().is_empty()));
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns [`ansi_manifest::ManifestError`] when the manifest body does not
/// match its canonical project revision or violates its schema contract.
pub fn routes_from_project(
    manifest: &ansi_manifest::ProjectManifest,
) -> Result<Vec<ansi_dispatch::Route>, ansi_manifest::ManifestError> {
    ansi_manifest::verify_project_manifest(manifest)?;
    let mut routes = Vec::new();
    for spec in manifest.agents.values() {
        if !spec.enabled {
            continue;
        }
        let mut accepts = Vec::new();
        for event_type in &spec.accepts {
            accepts.push(ansi_dispatch::EventPattern::exact(event_type));
        }
        let session = if spec.session == "shared" {
            ansi_dispatch::SessionRule::Shared
        } else if spec.session == "per-event" {
            ansi_dispatch::SessionRule::PerEvent
        } else {
            ansi_dispatch::SessionRule::Template(spec.session.clone())
        };
        routes.push(ansi_dispatch::Route::new(
            &spec.slug,
            accepts,
            session,
            spec.locks.clone(),
            Some(manifest.id.to_string()),
        ));
    }
    Ok(routes)
}
