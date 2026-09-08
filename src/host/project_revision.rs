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
use ansi_manifest::{AgentSpec, load_agent, parse_agent};
use ansi_substrate::{canonical_json, hash_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const ACTIVE_PROJECT_SCHEMA: &str = "ansi.active_project";
const ACTIVE_PROJECT_VERSION: u64 = 4;
const EXECUTOR_PROFILES_FILE: &str = "executors.yaml";
const EXECUTOR_PROFILES_VERSION: u64 = 1;

static NEXT_TEMPORARY_ID: AtomicU64 = AtomicU64::new(0);

/// Selects how Zeta reuses one executor environment.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorReuse {
    /// Creates and closes an environment for each capability call.
    #[default]
    Call,
    /// Reuses one environment for one agent session.
    Session,
    /// Reuses one environment across eligible agent sessions.
    Durable,
}

impl ExecutorReuse {
    /// Returns the stable configuration value for this reuse mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Session => "session",
            Self::Durable => "durable",
        }
    }
}

/// Declares the trusted execution environment for one named profile.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ExecutorProfile {
    /// Names the trusted executor driver.
    provider: String,
    /// Selects the environment reuse lifetime.
    #[serde(default)]
    reuse: ExecutorReuse,
    /// Carries declarative project policy for the driver.
    #[serde(flatten)]
    policy: Map<String, Value>,
}

impl ExecutorProfile {
    /// Returns the selected trusted executor driver.
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// Returns the selected environment reuse lifetime.
    pub fn reuse(&self) -> ExecutorReuse {
        self.reuse
    }

    /// Returns the declarative project policy for the driver.
    pub fn policy(&self) -> &Map<String, Value> {
        &self.policy
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutorProfilesFile {
    version: u64,
    profiles: BTreeMap<String, ExecutorProfile>,
}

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

/// Retains a delegated job's input baseline independently of the parent's index.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct JobWorkspace {
    /// Identifies the original repository for inspection and explicit merging.
    pub repository: PathBuf,
    /// Preserves the parent's committed baseline before snapshotting.
    pub original_head: String,
    /// Identifies the actual tracked and non-ignored input given to the child.
    pub input_snapshot: String,
    /// Keeps completed work addressable without automatically merging it.
    pub branch: String,
    /// Isolates the child's edits from the invoking tree.
    pub directory: PathBuf,
    /// Preserves the invoking subdirectory within the child's tree.
    pub cwd: PathBuf,
}

impl JobWorkspace {
    pub(crate) fn changes(&self) -> Result<serde_json::Value, ProjectError> {
        let stat = snapshot_git(
            &self.directory,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat",
                &self.input_snapshot,
                "--",
            ],
            None,
        )?;
        let untracked = snapshot_git(
            &self.directory,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            None,
        )?;
        let files: Vec<&str> = untracked
            .split('\0')
            .filter(|path| !path.is_empty())
            .take(100)
            .collect();
        Ok(serde_json::json!({"relative_to": self.input_snapshot,
            "tracked_stat": stat.chars().take(4_000).collect::<String>(), "untracked": files}))
    }

    /// Includes dirty inputs without staging or checking out files in the parent.
    ///
    /// Ignored untracked files are excluded. The resulting worktree is retained;
    /// its edits are measured against `input_snapshot`, not the original HEAD.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let directory = tempfile::tempdir()?;
    /// let job = ansi::host::project_revision::JobWorkspace::snapshot(
    ///     std::path::Path::new("."), &directory.path().join("job"), "ansi/example",
    /// )?;
    /// assert!(job.cwd.starts_with(&job.directory));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ProjectError`] for non-repositories, unborn or unfinished Git
    /// operations, sparse checkouts, submodules, existing destinations, or Git failures.
    pub fn snapshot(cwd: &Path, directory: &Path, branch: &str) -> Result<Self, ProjectError> {
        let cwd = fs::canonicalize(cwd).map_err(|error| ProjectError::new(error.to_string()))?;
        let repository =
            snapshot_git(&cwd, &["rev-parse", "--show-toplevel"], None).map_err(|error| {
                ProjectError::new(format!("delegation requires a Git repository: {error}"))
            })?;
        let repository =
            fs::canonicalize(repository).map_err(|error| ProjectError::new(error.to_string()))?;
        let original_head = snapshot_git(&repository, &["rev-parse", "--verify", "HEAD"], None)?;
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "BISECT_LOG",
        ] {
            let path = snapshot_git(&repository, &["rev-parse", "--git-path", marker], None)?;
            if repository.join(path).exists() {
                return Err(ProjectError::new(format!(
                    "cannot snapshot an unfinished Git operation: {marker}"
                )));
            }
        }
        if !snapshot_git(&repository, &["ls-files", "--unmerged"], None)?.is_empty() {
            return Err(ProjectError::new("cannot snapshot an unmerged index"));
        }
        if snapshot_git(
            &repository,
            &["config", "--bool", "core.sparseCheckout"],
            None,
        )
        .ok()
        .as_deref()
            == Some("true")
        {
            return Err(ProjectError::new(
                "delegated worktrees do not yet support sparse checkouts",
            ));
        }
        for entry in snapshot_git(&repository, &["ls-files", "--stage"], None)?.lines() {
            if entry.starts_with("160000 ") {
                return Err(ProjectError::new(
                    "delegated worktrees do not yet support submodules",
                ));
            }
        }
        if fs::symlink_metadata(directory).is_ok() {
            return Err(ProjectError::new(
                "the delegated worktree destination already exists",
            ));
        }
        snapshot_git(&repository, &["check-ref-format", "--branch", branch], None)?;
        let temporary =
            tempfile::tempdir().map_err(|error| ProjectError::new(error.to_string()))?;
        let index = temporary.path().join("index");
        snapshot_git(&repository, &["read-tree", "HEAD"], Some(&index))?;
        snapshot_git(&repository, &["add", "--all", "--", "."], Some(&index))?;
        let tree = snapshot_git(&repository, &["write-tree"], Some(&index))?;
        let input_snapshot = snapshot_git(
            &repository,
            &[
                "commit-tree",
                &tree,
                "-p",
                &original_head,
                "-m",
                "ansi job input snapshot",
            ],
            Some(&index),
        )?;
        let directory =
            std::path::absolute(directory).map_err(|error| ProjectError::new(error.to_string()))?;
        let destination = directory
            .to_str()
            .ok_or_else(|| ProjectError::new("the worktree path must be UTF-8"))?;
        snapshot_git(
            &repository,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                branch,
                destination,
                &input_snapshot,
            ],
            None,
        )?;
        let relative = cwd
            .strip_prefix(&repository)
            .map_err(|error| ProjectError::new(error.to_string()))?;
        let cwd = directory.join(relative);
        fs::create_dir_all(&cwd).map_err(|error| ProjectError::new(error.to_string()))?;
        Ok(Self {
            repository,
            original_head,
            input_snapshot,
            branch: branch.to_owned(),
            directory,
            cwd,
        })
    }
}

fn snapshot_git(
    directory: &Path,
    arguments: &[&str],
    index: Option<&Path>,
) -> Result<String, ProjectError> {
    let mut command = std::process::Command::new("git");
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(arguments)
        .current_dir(directory)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "ansi")
        .env("GIT_AUTHOR_EMAIL", "ansi@localhost")
        .env("GIT_COMMITTER_NAME", "ansi")
        .env("GIT_COMMITTER_EMAIL", "ansi@localhost");
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command
        .output()
        .map_err(|error| ProjectError::new(error.to_string()))?;
    if !output.status.success() {
        return Err(ProjectError::new(format!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.strip_suffix('\n').unwrap_or(&text).to_owned())
        .map_err(|error| ProjectError::new(error.to_string()))
}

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
}

impl ProjectRevision {
    /// Loads direct Markdown agent declarations from one project root.
    pub(crate) fn load(project_root: &Path) -> Result<Self, ProjectError> {
        let agents = Self::load_agents(project_root)?;
        Self::from_agents(project_root, agents)
    }

    /// Loads the agents declared under `<project_root>/agents`.
    pub(crate) fn load_agents(
        project_root: &Path,
    ) -> Result<BTreeMap<String, AgentSpec>, ProjectError> {
        let agents_directory = project_root.join("agents");
        let directory_metadata = fs::symlink_metadata(&agents_directory).map_err(|error| {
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
        let entries = fs::read_dir(&agents_directory).map_err(|error| {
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
                paths.push(path);
            }
        }
        paths.sort();
        if paths.is_empty() {
            return Err(ProjectError::new(format!(
                "agents directory contains no Markdown agents: {}",
                agents_directory.display()
            )));
        }

        let mut agents = BTreeMap::new();
        for path in paths {
            let agent = load_agent(&path).map_err(|error| {
                ProjectError::new(format!("cannot load agent '{}': {error}", path.display()))
            })?;
            let slug = agent.slug.clone();
            if agents.insert(slug.clone(), agent).is_some() {
                return Err(ProjectError::new(format!(
                    "agents directory defines duplicate slug {slug:?}"
                )));
            }
        }
        if !agents.values().any(|agent| agent.enabled) {
            return Err(ProjectError::new(format!(
                "agents directory has no enabled agents: {}",
                agents_directory.display()
            )));
        }
        Ok(agents)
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
    pub(crate) fn agents(&self) -> impl Iterator<Item = &AgentSpec> {
        self.agents.values()
    }

    /// Returns the named executor profiles selected for this revision.
    pub fn executor_profiles(&self) -> &BTreeMap<String, ExecutorProfile> {
        &self.executor_profiles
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
        let project_root = fs::canonicalize(project_root).map_err(|error| {
            ProjectError::new(format!(
                "cannot resolve project root '{}': {error}",
                project_root.display()
            ))
        })?;
        let unknown = crate::host::interactive::unknown_skills(&project_root, &agents);
        if !unknown.is_empty() {
            return Err(ProjectError::new(unknown.join("; ")));
        }
        let executor_profiles = load_executor_profiles(&project_root)?;
        let mut revision = Self {
            schema: ACTIVE_PROJECT_SCHEMA.to_owned(),
            version: ACTIVE_PROJECT_VERSION,
            project_root,
            revision_id: String::new(),
            agents,
            executor_profiles,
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
        let value = serde_json::json!({
            "schema": self.schema,
            "version": self.version,
            "project_root": self.project_root,
            "agents": self.agents,
            "executor_profiles": self.executor_profiles,
        });
        let bytes = canonical_json(&value).map_err(|error| {
            ProjectError::new(format!("cannot calculate project revision id: {error}"))
        })?;
        Ok(format!("project:{}", hash_bytes(&bytes)))
    }

    fn validate_provider_references(&self, path: &Path) -> Result<(), ProjectError> {
        let native = ansi_agent::native_capabilities();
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
                crate::host::host_model::validate_profile(model, &self.project_root).map_err(
                    |error| {
                        ProjectError::new(format!(
                            "active project '{}' has agent {:?} with unavailable model {:?}: {error}",
                            path.display(),
                            agent.slug,
                            model.profile()
                        ))
                    },
                )?;
            }
            for binding in &agent.ingress {
                let Some(connector) = &binding.connector else {
                    continue;
                };
                if binding.idempotency_key.is_none() {
                    return Err(ProjectError::new(format!(
                        "active project '{}' has agent {:?} with connector ingress that lacks an idempotency key",
                        path.display(),
                        agent.slug
                    )));
                }
                return Err(ProjectError::new(format!(
                    "active project '{}' has agent {:?} with connector {connector:?}, but no connector provider is installed",
                    path.display(),
                    agent.slug
                )));
            }
            for binding in &agent.egress {
                let Some(connector) = &binding.connector else {
                    continue;
                };
                return Err(ProjectError::new(format!(
                    "active project '{}' has agent {:?} with connector {connector:?}, but no connector provider is installed",
                    path.display(),
                    agent.slug
                )));
            }
            if agent.tools_inherit {
                continue;
            }
            for tool in &agent.tools {
                let selected_native = native.iter().any(|capability| {
                    capability.id.as_str() == tool || capability.id.model_name() == tool
                });
                if !selected_native {
                    return Err(ProjectError::new(format!(
                        "active project '{}' has agent {:?} with unavailable tool {tool:?}",
                        path.display(),
                        agent.slug
                    )));
                }
            }
        }
        Ok(())
    }
}

fn default_executor_profiles() -> BTreeMap<String, ExecutorProfile> {
    BTreeMap::from([(
        "local".to_owned(),
        ExecutorProfile {
            provider: "local".to_owned(),
            reuse: ExecutorReuse::Call,
            policy: Map::new(),
        },
    )])
}

fn load_executor_profiles(
    project_root: &Path,
) -> Result<BTreeMap<String, ExecutorProfile>, ProjectError> {
    let path = project_root.join(EXECUTOR_PROFILES_FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(default_executor_profiles());
        }
        Err(error) => {
            return Err(ProjectError::new(format!(
                "cannot inspect executor profiles '{}': {error}",
                path.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ProjectError::new(format!(
            "executor profiles path is not a regular file: {}",
            path.display()
        )));
    }
    let source = fs::read_to_string(&path).map_err(|error| {
        ProjectError::new(format!(
            "cannot read executor profiles '{}': {error}",
            path.display()
        ))
    })?;
    let profiles: ExecutorProfilesFile = yaml_serde::from_str(&source).map_err(|error| {
        ProjectError::new(format!(
            "cannot parse executor profiles '{}': {error}",
            path.display()
        ))
    })?;
    if profiles.version != EXECUTOR_PROFILES_VERSION {
        return Err(ProjectError::new(format!(
            "executor profiles '{}' have unsupported version {}",
            path.display(),
            profiles.version
        )));
    }
    if profiles.profiles.is_empty() {
        return Err(ProjectError::new(format!(
            "executor profiles '{}' contain no profiles",
            path.display()
        )));
    }
    for (name, profile) in &profiles.profiles {
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(ProjectError::new(format!(
                "executor profile name is invalid: {name:?}"
            )));
        }
        if profile.provider().is_empty() || profile.provider().chars().any(char::is_whitespace) {
            return Err(ProjectError::new(format!(
                "executor profile {name:?} has an invalid provider"
            )));
        }
    }
    Ok(profiles.profiles)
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

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    fn write_agent(root: &Path, name: &str, enabled: bool) {
        let agents = root.join("agents");
        fs::create_dir_all(&agents).expect("agents directory");
        fs::write(
            agents.join(format!("{name}.md")),
            format!(
                "---\nname: {}\ndescription: Reports current state.\nenabled: {enabled}\n---\nReport current state.\n",
                name.replace('-', " ")
            ),
        )
        .expect("agent source");
    }

    #[test]
    fn load_builds_a_stable_revision_and_filters_disabled_agents() {
        let temporary = TempDir::new().expect("temporary directory");
        write_agent(temporary.path(), "zulu", true);
        write_agent(temporary.path(), "alpha", false);

        let revision = ProjectRevision::load(temporary.path()).expect("project loads");
        assert!(revision.revision_id().starts_with("project:b3:"));
        assert_eq!(
            revision.status().agents,
            vec![ActiveAgent {
                slug: "zulu".to_owned(),
                name: "zulu".to_owned(),
                description: "Reports current state.".to_owned(),
                schedule_count: 0,
                source_address: revision.agents["zulu"].content_address.to_string(),
            }]
        );
    }

    #[test]
    fn load_resolves_a_scalar_executor_profile() {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir(&agents).expect("agents directory");
        fs::write(
            agents.join("worker.md"),
            "---\nname: Worker\ndescription: Runs in one profile.\nexecutor: isolated-code\n---\nWork.\n",
        )
        .expect("agent source");
        fs::write(
            temporary.path().join(EXECUTOR_PROFILES_FILE),
            "version: 1\nprofiles:\n  isolated-code:\n    provider: local\n    reuse: session\n    network: none\n",
        )
        .expect("executor profiles");

        let first = ProjectRevision::load(temporary.path()).expect("project loads");
        assert_eq!(
            first
                .executor_profiles()
                .get("isolated-code")
                .expect("profile exists")
                .provider(),
            "local"
        );
        assert_eq!(
            first
                .executor_profiles()
                .get("isolated-code")
                .expect("profile exists")
                .reuse(),
            ExecutorReuse::Session
        );

        fs::write(
            temporary.path().join(EXECUTOR_PROFILES_FILE),
            "version: 1\nprofiles:\n  isolated-code:\n    provider: local\n    network: restricted\n",
        )
        .expect("changed executor profiles");
        let second = ProjectRevision::load(temporary.path()).expect("project reloads");
        assert_ne!(first.revision_id(), second.revision_id());
    }

    #[test]
    fn load_rejects_an_unknown_executor_reuse_mode() {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir(&agents).expect("agents directory");
        fs::write(
            agents.join("worker.md"),
            "---\nname: Worker\ndescription: Runs in one profile.\nexecutor: isolated-code\n---\nWork.\n",
        )
        .expect("agent source");
        fs::write(
            temporary.path().join(EXECUTOR_PROFILES_FILE),
            "version: 1\nprofiles:\n  isolated-code:\n    provider: local\n    reuse: forever\n",
        )
        .expect("executor profiles");

        let error = ProjectRevision::load(temporary.path()).expect_err("reuse must be known");
        assert!(error.to_string().contains("reuse"));
    }

    #[test]
    fn load_rejects_an_unknown_scalar_executor_profile() {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir(&agents).expect("agents directory");
        fs::write(
            agents.join("worker.md"),
            "---\nname: Worker\ndescription: Requires one profile.\nexecutor: missing\n---\nWork.\n",
        )
        .expect("agent source");

        let error = ProjectRevision::load(temporary.path()).expect_err("profile must exist");
        assert!(error.to_string().contains("unavailable executor profile"));
    }

    #[test]
    fn write_and_read_preserve_the_exact_revision() {
        let temporary = TempDir::new().expect("temporary directory");
        write_agent(temporary.path(), "worker", true);
        let revision = ProjectRevision::load(temporary.path()).expect("project loads");
        let state = temporary.path().join("state");
        fs::create_dir(&state).expect("state directory");
        let active = state.join("active-project.json");

        revision.write(&active).expect("project writes");
        let restored = ProjectRevision::read(&active)
            .expect("project reads")
            .expect("active project exists");
        assert_eq!(restored, revision);
    }

    #[test]
    fn load_rejects_symbolic_link_agent_entries() {
        use std::os::unix::fs::symlink;

        let temporary = TempDir::new().expect("temporary directory");
        write_agent(temporary.path(), "worker", true);
        let external = temporary.path().join("external.md");
        fs::write(
            &external,
            "---\nname: External\ndescription: External.\n---\nExternal.\n",
        )
        .expect("external agent");
        symlink(&external, temporary.path().join("agents/linked.md")).expect("agent link");

        let error = ProjectRevision::load(temporary.path()).expect_err("link must fail");
        assert!(error.to_string().contains("symbolic link"));
    }

    #[test]
    fn load_rejects_a_project_with_no_enabled_agents() {
        let temporary = TempDir::new().expect("temporary directory");
        write_agent(temporary.path(), "worker", false);

        let error = ProjectRevision::load(temporary.path()).expect_err("project must fail");
        assert!(error.to_string().contains("no enabled agents"));
    }

    #[test]
    fn load_rejects_an_unavailable_explicit_tool() {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir(&agents).expect("agents directory");
        fs::write(
            agents.join("worker.md"),
            "---\nname: Worker\ndescription: Runs one tool.\ntools: [missing]\n---\nRun.\n",
        )
        .expect("agent source");

        let error = ProjectRevision::load(temporary.path()).expect_err("tool must fail");

        assert!(error.to_string().contains("unavailable tool \"missing\""));
    }

    #[test]
    fn load_rejects_an_unavailable_explicit_model() {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir(&agents).expect("agents directory");
        fs::write(
            agents.join("worker.md"),
            "---\nname: Worker\ndescription: Uses one model.\nmodel: missing\n---\nRun.\n",
        )
        .expect("agent source");

        let error = ProjectRevision::load(temporary.path()).expect_err("model must fail");

        assert!(error.to_string().contains("unavailable model \"missing\""));
    }

    #[test]
    fn routes_preserve_agent_session_locks_and_revision() {
        let temporary = TempDir::new().expect("temporary directory");
        let agents = temporary.path().join("agents");
        fs::create_dir(&agents).expect("agents directory");
        fs::write(
            agents.join("worker.md"),
            "---\nname: Worker\ndescription: Routes work.\nsession: shared\naccepts: [example.created]\nlocks: [account]\n---\nRoute work.\n",
        )
        .expect("agent source");
        let revision = ProjectRevision::load(temporary.path()).expect("project loads");
        let routes = revision.routes().expect("routes compile");
        let event = ansi_journal::Event {
            id: "event-1".to_owned(),
            event_type: "example.created".to_owned(),
            source: "test".to_owned(),
            payload: serde_json::Map::new(),
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms: 1,
            cursor: None,
        };

        let decisions = ansi_dispatch::route_event(&event, &routes).expect("event routes");
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].agent_id(), "worker");
        assert_eq!(decisions[0].session_id().as_str(), "agent/worker");
        assert_eq!(decisions[0].lock_keys(), ["account"]);
        assert_eq!(
            decisions[0].project_revision(),
            Some(revision.revision_id())
        );
    }
}
