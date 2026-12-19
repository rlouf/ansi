//! Loads a project and persists its immutable revisions.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ansi_dispatch::{EventPattern, Route, SessionRule};
use ansi_manifest::{AgentSpec, EventRegistry, parse_agent};
use ansi_substrate::{canonical_json, hash_bytes};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod agents;
pub mod assets;
pub mod policies;
pub use agents::global_agents_dir as global_agents_root;
pub use assets::{AgentAssets, AssetRef};
pub use policies::{POLICY_FILE, PolicySources};
#[cfg(test)]
mod tests;

const ACTIVE_PROJECT_SCHEMA: &str = "ansi.active_project";
const ACTIVE_PROJECT_VERSION: u64 = 5;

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

projecterror_from!(std::io::Error, std::path::StripPrefixError);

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
    /// The authored input contract, when declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<ansi_manifest::InputSpec>,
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
    #[serde(default, skip_serializing_if = "event_registry_is_empty")]
    event_schemas: EventRegistry,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agent_assets: BTreeMap<String, AgentAssets>,
    /// The project's `ansi.toml` as it was loaded, empty when the file was
    /// absent. Model profiles and the sandbox come from this copy, so an
    /// edit on disk applies only when a new revision is loaded. `None` only
    /// in revisions recorded before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_config: Option<String>,
    /// The project's policy, `agents/policy.rbr`, as it was loaded. It
    /// governs every agent's tool calls and a person's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy: Option<Box<PolicySources>>,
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

    /// Reports whether the workspace declares agents: an `agents/` directory
    /// with something in it. An empty one, such as the placeholder a sandbox
    /// creates to protect it, declares nothing.
    #[must_use]
    pub fn declares_agents(project_root: &Path) -> bool {
        fs::read_dir(project_root.join("agents")).is_ok_and(|mut entries| entries.next().is_some())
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
                input: agent.input.clone(),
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

    /// Returns opt-in event schemas loaded from `<project_root>/events/*.json`.
    pub fn event_schemas(&self) -> &EventRegistry {
        &self.event_schemas
    }

    /// Returns directory-backed assets (`bin/`, `hooks/`, private `skills/`)
    /// pinned for one agent, when present.
    pub fn agent_assets(&self, slug: &str) -> Option<&AgentAssets> {
        self.agent_assets.get(slug)
    }

    /// Returns the `ansi.toml` this revision loaded, empty when there was
    /// none, or `None` for a revision recorded before it was kept.
    pub fn project_config(&self) -> Option<&str> {
        self.project_config.as_deref()
    }

    /// Returns the workspace paths every session's shell mounts read-only.
    pub fn read_only_paths(&self) -> Vec<String> {
        self.project_config
            .as_deref()
            .and_then(|source| crate::project::config::parse_project_config(source).ok())
            .unwrap_or_default()
            .sandbox
            .read_only
    }

    /// Returns the project's policy, when `agents/policy.rbr` exists.
    pub fn policy(&self) -> Option<&PolicySources> {
        self.policy.as_deref()
    }

    /// Returns the policies that govern one caller's tool calls, outermost
    /// first: the project's, then the agent's own, an agent it extends
    /// before itself. A call must pass every one, so a policy nearer the
    /// agent can only restrict further. A person's session and the
    /// built-in agent have only the project's.
    pub fn policies_for(&self, slug: &str) -> Vec<PolicySources> {
        let own = self
            .agent_assets
            .get(slug)
            .map(|assets| assets.policies.as_slice())
            .unwrap_or_default();
        self.policy().into_iter().chain(own).cloned().collect()
    }

    /// Reads the project's policy from disk, for a session that is not
    /// pinned to a revision.
    pub fn load_project_policy(project_root: &Path) -> Result<Option<PolicySources>, ProjectError> {
        policies::load_policy(&project_root.join("agents"), "agents")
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
                    .subscribes
                    .iter()
                    .map(|sub| EventPattern::new(&sub.event).with_filter(sub.filter.clone()))
                    .collect(),
                session,
                agent.locks.clone(),
                Some(self.revision_id.clone()),
            ));
        }
        Ok(routes)
    }

    pub fn from_agents(
        project_root: &Path,
        agents: BTreeMap<String, AgentSpec>,
    ) -> Result<Self, ProjectError> {
        Self::from_agents_with_assets(project_root, agents, BTreeMap::new())
    }

    pub fn from_agents_with_assets(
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
        ansi_manifest::validate_mount_graph(&agents)
            .map_err(|error| ProjectError::new(error.to_string()))?;
        let unknown =
            crate::skills::unknown_skills_with_assets(&project_root, &agents, &agent_assets);
        if !unknown.is_empty() {
            return Err(ProjectError::new(unknown.join("; ")));
        }
        let event_schemas = load_event_schemas(&project_root)?;
        let project_config = load_project_config(&project_root)?;
        let policy = Self::load_project_policy(&project_root)?.map(Box::new);
        let mut revision = Self {
            schema: ACTIVE_PROJECT_SCHEMA.to_owned(),
            version: ACTIVE_PROJECT_VERSION,
            project_root,
            revision_id: String::new(),
            agents,
            event_schemas,
            agent_assets,
            project_config: Some(project_config),
            policy,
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
            if agent.enabled && agent.executor.provider != "local" {
                return Err(ProjectError::new(format!(
                    "active project '{}' has agent {:?} with unavailable executor provider {:?}",
                    path.display(),
                    agent.slug,
                    agent.executor.provider
                )));
            }
        }
        if let Some(source) = &self.project_config {
            crate::project::config::parse_project_config(source).map_err(|error| {
                ProjectError::new(format!(
                    "active project '{}' has an invalid ansi.toml: {error}",
                    path.display()
                ))
            })?;
        }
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
        if let Some(source) = &self.project_config
            && let Some(object) = value.as_object_mut()
        {
            object.insert("project_config".to_owned(), Value::String(source.clone()));
        }
        if let Some(policy) = &self.policy
            && let Some(object) = value.as_object_mut()
        {
            object.insert(
                "policy".to_owned(),
                serde_json::to_value(policy).map_err(|error| {
                    ProjectError::new(format!("cannot encode the project policy: {error}"))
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
            if agent.executor.provider != "local" {
                return Err(ProjectError::new(format!(
                    "active project '{}' has agent {:?} with unavailable executor provider {:?}",
                    path.display(),
                    agent.slug,
                    agent.executor.provider
                )));
            }
            if agent.runner_kind().is_native()
                && let Some(model) = &agent.model
            {
                crate::model::validate_loaded_profile(
                    model,
                    &self.project_root,
                    self.project_config.as_deref(),
                )
                .map_err(|error| {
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

/// Reads `<project_root>/ansi.toml` for a revision to keep, or an empty
/// string when the project has none. The file must parse, so a revision
/// never runs with a sandbox it could not read.
fn load_project_config(project_root: &Path) -> Result<String, ProjectError> {
    let path = project_root.join("ansi.toml");
    let source = match fs::read_to_string(&path) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot read '{}': {error}",
                path.display()
            )));
        }
    };
    crate::project::config::parse_project_config(&source)
        .map_err(|error| ProjectError::new(format!("{}: {error}", path.display())))?;
    Ok(source)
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

    crate::fs_util::atomic_write(path, bytes, 0o600, false).map_err(|error| {
        ProjectError::new(format!(
            "cannot activate project '{}': {error}",
            path.display()
        ))
    })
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
