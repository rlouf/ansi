//! Filesystem-backed semantic world for one canonical workspace root.
//!
//! Model-visible surfaces in [`crate::surface`] lower tool calls into typed
//! [`Action`]s; this world is the only component that touches the workspace
//! and the only authority on what it contains. Path checks and revision-bound
//! mutations are re-run here on every action because model-authored JSON,
//! the action domain, and persisted journals are all untrusted inputs: every
//! write or edit names the revision it was generated against, and the world
//! rehashes the file immediately before replacing it.

mod dir;
mod edit;
mod process;
mod revision;
mod search;

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use cap_std::fs::Permissions as CapPermissions;

use crate::capability::CancellationToken;
use crate::capability::{ProviderSetupError, SessionContext, ToolContract};
use crate::environment::ExecutionEnvironment;
use crate::semantic::action::{Action, WriteTarget};
use crate::semantic::observation::{
    ActionRejected, FileRead, FileWritten, FilesFound, Observation, ObservedFile, RejectionReason,
    WorkspaceObserved,
};
use crate::semantic::refs::{FileRef, Revision, WorkspacePath, WorkspaceRevision};
use crate::world::filesystem::dir::{
    RootIdentity, WorkspaceDir, WorkspaceError, WorkspaceKind, content_hash, read_bounded,
};
use crate::world::filesystem::revision::{
    FileFingerprint, FileIndex, hex_revision, oversized_revision, supplied_hash,
};
use crate::world::filesystem::search::compile_glob;
use crate::world::{WorkspaceRefresh, World, WorldError, WorldExecution, WorldProvider};

/// Capture and result budgets enforced by [`FilesystemWorld`].
///
/// The defaults keep every observation small enough to journal and to show a
/// model in one result; embedders with different context budgets adjust the
/// fields and pass the value to [`FilesystemWorld::new`].
///
/// # Examples
///
/// ```
/// use ansi::world::filesystem::WorldLimits;
///
/// let limits = WorldLimits {
///     max_glob_results: 500,
///     ..WorldLimits::default()
/// };
/// assert_eq!(limits.max_read_lines, 10_000);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldLimits {
    /// Largest file, in bytes, that is read, edited, searched, or hashed.
    pub max_file_bytes: u64,
    /// Largest content, in bytes, accepted by a write or produced by an edit.
    pub max_write_bytes: usize,
    /// Lines returned by a read that does not specify a limit.
    pub default_read_lines: usize,
    /// Largest line limit a read may request.
    pub max_read_lines: usize,
    /// Files returned by one glob before the result is marked truncated.
    pub max_glob_results: usize,
    /// Entries returned by a search that does not specify `head_limit`.
    pub default_search_results: usize,
    /// Largest `head_limit` a search may request.
    pub max_search_results: usize,
    /// Largest number of context lines before or after a search match.
    ///
    /// Zero is accepted and disables context.
    pub max_search_context_lines: usize,
    /// Largest single search excerpt, in bytes.
    pub max_search_excerpt_bytes: usize,
    /// Largest encoded search observation, in bytes.
    pub max_search_observation_bytes: usize,
    /// Deadline, in milliseconds, for a command that does not specify one.
    pub default_bash_timeout_millis: u64,
    /// Largest deadline, in milliseconds, a command may request.
    pub max_bash_timeout_millis: u64,
    /// Bytes captured from each of a command's output streams.
    pub max_bash_capture_bytes: usize,
}

impl Default for WorldLimits {
    /// Returns the packaged budgets: 16 MiB files, 8 MiB writes, 2,000 default
    /// and 10,000 maximum read lines, 100 glob results, 250 default and
    /// 10,000 maximum search entries, 100 context lines, 20,000-byte excerpts,
    /// 1 MiB search observations, 2-minute default and 10-minute maximum
    /// command deadlines, and 1 MiB per captured stream.
    fn default() -> Self {
        Self {
            max_file_bytes: 16 * 1_024 * 1_024,
            max_write_bytes: 8 * 1_024 * 1_024,
            default_read_lines: 2_000,
            max_read_lines: 10_000,
            max_glob_results: 100,
            default_search_results: 250,
            max_search_results: 10_000,
            max_search_context_lines: 100,
            max_search_excerpt_bytes: 20_000,
            max_search_observation_bytes: 1_048_576,
            default_bash_timeout_millis: 120_000,
            max_bash_timeout_millis: 600_000,
            max_bash_capture_bytes: 1_048_576,
        }
    }
}

impl WorldLimits {
    fn validate(&self) -> io::Result<()> {
        let Self {
            max_file_bytes,
            max_write_bytes,
            default_read_lines,
            max_read_lines,
            max_glob_results,
            default_search_results,
            max_search_results,
            max_search_context_lines: _max_search_context_lines,
            max_search_excerpt_bytes,
            max_search_observation_bytes,
            default_bash_timeout_millis,
            max_bash_timeout_millis,
            max_bash_capture_bytes,
        } = self;
        let sized = [
            ("max_write_bytes", *max_write_bytes),
            ("default_read_lines", *default_read_lines),
            ("max_read_lines", *max_read_lines),
            ("max_glob_results", *max_glob_results),
            ("default_search_results", *default_search_results),
            ("max_search_results", *max_search_results),
            ("max_search_excerpt_bytes", *max_search_excerpt_bytes),
            (
                "max_search_observation_bytes",
                *max_search_observation_bytes,
            ),
            ("max_bash_capture_bytes", *max_bash_capture_bytes),
        ];
        let wide = [
            ("max_file_bytes", *max_file_bytes),
            ("default_bash_timeout_millis", *default_bash_timeout_millis),
            ("max_bash_timeout_millis", *max_bash_timeout_millis),
        ];
        for (name, value) in sized {
            if value == 0 {
                return Err(zero_limit(name));
            }
        }
        for (name, value) in wide {
            if value == 0 {
                return Err(zero_limit(name));
            }
        }
        Ok(())
    }
}

fn zero_limit(name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("world limit {name} must be nonzero"),
    )
}

#[derive(Debug)]
struct ActionFailure {
    code: RejectionReason,
    message: String,
    refresh_required: bool,
}

impl ActionFailure {
    fn new(code: RejectionReason, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            refresh_required: false,
        }
    }

    fn after_effect(mut self) -> Self {
        self.refresh_required = true;
        self
    }
}

impl From<WorkspaceError> for ActionFailure {
    fn from(error: WorkspaceError) -> Self {
        let code = match &error {
            WorkspaceError::Symlink
            | WorkspaceError::NotNormalized
            | WorkspaceError::RootChanged => RejectionReason::InvalidPath,
            WorkspaceError::NotAFile => RejectionReason::NotAFile,
            WorkspaceError::NotADirectory => RejectionReason::NotADirectory,
            WorkspaceError::Changed => RejectionReason::StaleRevision,
            WorkspaceError::Io(error) => io_rejection(error),
        };
        Self::new(code, error.to_string())
    }
}

fn io_rejection(error: &io::Error) -> RejectionReason {
    match error.kind() {
        io::ErrorKind::NotFound => RejectionReason::NotFound,
        io::ErrorKind::PermissionDenied => RejectionReason::PermissionDenied,
        _ => RejectionReason::Io,
    }
}

/// Attributes a sandbox failure to the workspace-relative path the model used.
fn workspace_failure(relative: &Path, error: WorkspaceError) -> ActionFailure {
    let failure = ActionFailure::from(error);
    ActionFailure {
        message: format!("{}: {}", relative.display(), failure.message),
        ..failure
    }
}

#[derive(Debug)]
struct OperationResult {
    observation: Observation,
    refresh_required: bool,
}

impl OperationResult {
    fn new(observation: Observation) -> Self {
        Self {
            observation,
            refresh_required: false,
        }
    }

    fn after_effect(mut self) -> Self {
        self.refresh_required = true;
        self
    }
}

/// Selects which entry kinds a glob or search scope may name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeAccepts {
    DirectoryOnly,
    FileOrDirectory,
}

/// Executes canonical actions inside one canonical workspace root.
///
/// File mutations require a current full-file digest established by a read.
/// `Bash` is intentionally a general shell action and therefore clears all
/// cached revisions after it starts.
/// Unix file actions retain no-follow directory handles across final access.
/// Windows path checks are cooperative and do not defend against adversarial
/// reparse-point replacement.
#[derive(Debug)]
pub struct FilesystemWorld {
    root: PathBuf,
    workspace: WorkspaceDir,
    root_identity: RootIdentity,
    index: FileIndex,
    limits: WorldLimits,
    shell: PathBuf,
    revision_reads: usize,
    #[cfg(test)]
    workspace_scans: usize,
}

/// Provides tool contracts whose actions execute in a [`FilesystemWorld`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilesystemProvider;

impl FilesystemProvider {
    /// Creates the stateless filesystem-world provider.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Returns the tool contracts implemented by its semantic world.
    #[must_use]
    pub fn contracts() -> Vec<ToolContract> {
        crate::world::contracts::contracts()
    }
}

impl WorldProvider for FilesystemProvider {
    fn contracts(&self) -> Vec<ToolContract> {
        Self::contracts()
    }

    fn start(&self, context: &SessionContext) -> Result<Box<dyn World>, ProviderSetupError> {
        let mut world = FilesystemWorld::new(context.workspace_root(), WorldLimits::default())?;
        if let Some(bash) = context
            .execution_environment()
            .and_then(ExecutionEnvironment::bash)
        {
            world = world.with_shell(bash);
        }
        Ok(Box::new(world))
    }
}

impl FilesystemWorld {
    /// Opens an existing directory as the coding workspace.
    ///
    /// Commands run through `bash` resolved on `PATH` until
    /// [`FilesystemWorld::with_shell`] names the discovered executable.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the root is missing, inaccessible, or not a
    /// directory, and an [`io::ErrorKind::InvalidInput`] error when a limit
    /// is zero.
    pub fn new(root: impl AsRef<Path>, limits: WorldLimits) -> io::Result<Self> {
        limits.validate()?;
        let root = fs::canonicalize(root)?;
        let metadata = fs::metadata(&root)?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "coding workspace root is not a directory",
            ));
        }
        let root_identity = RootIdentity::capture(&metadata);
        let workspace = WorkspaceDir::open(&root, root_identity)?;
        Ok(Self {
            root,
            workspace,
            root_identity,
            index: FileIndex::new(),
            limits,
            shell: PathBuf::from("bash"),
            revision_reads: 0,
            #[cfg(test)]
            workspace_scans: 0,
        })
    }

    /// Runs commands with this shell executable instead of `bash` on `PATH`.
    ///
    /// The session tells the model which shell it discovered, so the world
    /// must run that same executable; the `PATH` fallback exists only for
    /// sessions without environment discovery or without a discovered bash.
    #[must_use]
    pub fn with_shell(mut self, shell: impl Into<PathBuf>) -> Self {
        self.shell = shell.into();
        self
    }

    /// Returns the canonical workspace directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the shell executable used for commands.
    #[must_use]
    pub fn shell(&self) -> &Path {
        &self.shell
    }

    fn observe_workspace(&mut self) -> Result<WorkspaceObserved, ActionFailure> {
        #[cfg(test)]
        {
            self.workspace_scans = self.workspace_scans.saturating_add(1);
        }
        self.verify_root()?;
        let mut paths = self.walk_files(Path::new(""))?;
        paths.sort();
        let mut hasher = blake3::Hasher::new();
        let mut files = Vec::with_capacity(paths.len());
        let mut present = BTreeSet::new();
        for relative in paths {
            present.insert(relative.clone());
            let file = self.observe_file(relative)?;
            let path_bytes = file.path.as_os_str().as_encoded_bytes();
            hasher.update(&(path_bytes.len() as u64).to_le_bytes());
            hasher.update(path_bytes);
            hasher.update(file.revision.as_str().as_bytes());
            files.push(file);
        }
        self.index.retain_present(&present);
        Ok(WorkspaceObserved {
            files,
            workspace_revision: WorkspaceRevision::new(hasher.finalize().to_hex().to_string()),
        })
    }

    fn observe_file(&mut self, relative: PathBuf) -> Result<ObservedFile, ActionFailure> {
        let (file, metadata) = self
            .workspace
            .open_file(&relative)
            .map_err(|error| workspace_failure(&relative, error))?;
        let fingerprint = FileFingerprint::capture_workspace(&metadata);
        let revision = match self.index.cached_revision(&relative, &fingerprint) {
            Some(revision) => revision,
            None if fingerprint.length > self.limits.max_file_bytes => {
                oversized_revision(&fingerprint)
            }
            None => {
                self.revision_reads = self.revision_reads.saturating_add(1);
                let hash = content_hash(file)
                    .map_err(|error| workspace_failure(&relative, error.into()))?;
                hex_revision(&hash)
            }
        };
        self.index.record(&relative, fingerprint, revision.clone());
        Ok(ObservedFile {
            file: self.index.reference(&relative),
            path: relative,
            revision,
        })
    }

    fn cache_revision(&mut self, relative: &Path, revision: Revision) {
        let Ok((_file, metadata)) = self.workspace.open_file(relative) else {
            return;
        };
        self.index.record(
            relative,
            FileFingerprint::capture_workspace(&metadata),
            revision,
        );
    }

    fn read(
        &mut self,
        file: FileRef,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<OperationResult, ActionFailure> {
        let relative = self.file_path(file)?;
        let max_file_bytes = self.limits.max_file_bytes;
        let (opened, metadata) = self
            .workspace
            .open_action_file(&relative)
            .map_err(|error| workspace_failure(&relative, error))?;
        if metadata.len() > max_file_bytes {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!(
                    "{} is {} bytes; Read accepts at most {max_file_bytes} bytes",
                    relative.display(),
                    metadata.len()
                ),
            ));
        }
        let bytes = read_bounded(opened, max_file_bytes)
            .map_err(|error| workspace_failure(&relative, error.into()))?;
        if bytes.len() as u64 > max_file_bytes {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!(
                    "{} grew beyond {max_file_bytes} bytes while it was read",
                    relative.display()
                ),
            ));
        }
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ActionFailure::new(
                RejectionReason::InvalidUtf8,
                format!("{} is not a UTF-8 text file", relative.display()),
            )
        })?;

        let offset = offset.unwrap_or(1);
        let limit = limit.unwrap_or(self.limits.default_read_lines);
        if offset == 0 || limit == 0 || limit > self.limits.max_read_lines {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!(
                    "offset must be at least 1 and limit must be between 1 and {}",
                    self.limits.max_read_lines
                ),
            ));
        }

        let revision = hex_revision(&blake3::hash(&bytes));
        self.index.record(
            &relative,
            FileFingerprint::capture_workspace(&metadata),
            revision.clone(),
        );
        let file = self.index.reference(&relative);
        let observation = Observation::FileRead(FileRead {
            file,
            revision,
            offset,
            limit,
            contents: content.to_owned().into(),
        });
        Ok(OperationResult::new(observation))
    }

    fn create(
        &mut self,
        path: &WorkspacePath,
        content: String,
    ) -> Result<OperationResult, ActionFailure> {
        self.verify_root()?;
        self.write(path.as_path(), content, None)
    }

    fn overwrite(
        &mut self,
        file: FileRef,
        base_revision: &Revision,
        content: String,
    ) -> Result<OperationResult, ActionFailure> {
        let relative = self.file_path(file)?;
        let expected = supplied_hash(base_revision)?;
        self.write(&relative, content, Some(expected))
    }

    fn write(
        &mut self,
        relative: &Path,
        content: String,
        base_revision: Option<blake3::Hash>,
    ) -> Result<OperationResult, ActionFailure> {
        if content.len() > self.limits.max_write_bytes {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!(
                    "Write accepts at most {} bytes",
                    self.limits.max_write_bytes
                ),
            ));
        }
        let existing = match self.workspace.open_file(relative) {
            Ok((_file, metadata)) => Some(metadata),
            Err(WorkspaceError::Io(error)) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(workspace_failure(relative, error)),
        };

        let (permissions, expected_revision) = match &existing {
            Some(metadata) => {
                let Some(expected) = base_revision else {
                    return Err(ActionFailure::new(
                        RejectionReason::StaleRevision,
                        format!(
                            "{} was created after the action was generated; read it and overwrite it with its revision",
                            relative.display()
                        ),
                    ));
                };
                self.ensure_current_revision(relative, expected)?;
                (Some(metadata.permissions()), Some(expected))
            }
            None => (None, None),
        };

        self.atomic_write(
            relative,
            content.as_bytes(),
            permissions,
            existing.is_none(),
            expected_revision,
        )?;
        let revision = hex_revision(&blake3::hash(content.as_bytes()));
        self.cache_revision(relative, revision.clone());
        let file = self.index.reference(relative);
        let observation = Observation::FileWritten(FileWritten {
            file,
            path: relative.to_path_buf(),
            previous_revision: expected_revision.map(|hash| hex_revision(&hash)),
            revision,
            contents: content.into(),
        });
        Ok(OperationResult::new(observation).after_effect())
    }

    fn glob(
        &mut self,
        pattern: String,
        path: Option<WorkspacePath>,
    ) -> Result<OperationResult, ActionFailure> {
        if pattern.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let scope = path.as_ref().map_or(Path::new(""), WorkspacePath::as_path);
        self.check_scope(scope, ScopeAccepts::DirectoryOnly)?;
        let matcher = compile_glob(&pattern)?;
        let max_results = self.limits.max_glob_results;
        let mut matches = Vec::new();
        for relative in self.walk_files(scope)? {
            let scoped = relative.strip_prefix(scope).unwrap_or(&relative);
            if matcher.is_match(&relative) || matcher.is_match(scoped) {
                matches.push(relative);
                if matches.len() > max_results {
                    break;
                }
            }
        }
        let truncated = matches.len() > max_results;
        matches.truncate(max_results);
        let mut files = Vec::with_capacity(matches.len());
        for path in matches {
            files.push(self.observe_file(path)?);
        }
        let observation = Observation::FilesFound(FilesFound {
            pattern,
            files,
            truncated,
        });
        Ok(OperationResult::new(observation))
    }

    fn verify_root(&self) -> Result<(), ActionFailure> {
        let current = fs::canonicalize(&self.root)
            .map_err(|error| ActionFailure::from(WorkspaceError::Io(error)))?;
        let metadata = fs::metadata(&current)
            .map_err(|error| ActionFailure::from(WorkspaceError::Io(error)))?;
        if current != self.root
            || !metadata.is_dir()
            || RootIdentity::capture(&metadata) != self.root_identity
        {
            return Err(ActionFailure::from(WorkspaceError::RootChanged));
        }
        Ok(())
    }

    /// Resolves a reference to its path and confirms it still names a file.
    fn file_path(&self, file: FileRef) -> Result<PathBuf, ActionFailure> {
        self.verify_root()?;
        let Some(relative) = self.index.path(file) else {
            return Err(ActionFailure::new(
                RejectionReason::NotFound,
                format!("{file} is not present in this workspace"),
            ));
        };
        let kind = self
            .workspace
            .kind(relative)
            .map_err(|error| workspace_failure(relative, error))?;
        match kind {
            WorkspaceKind::File => Ok(relative.to_path_buf()),
            WorkspaceKind::Directory => Err(ActionFailure::new(
                RejectionReason::NotAFile,
                format!("{} is not an ordinary file", relative.display()),
            )),
        }
    }

    fn check_scope(&self, scope: &Path, accepts: ScopeAccepts) -> Result<(), ActionFailure> {
        self.verify_root()?;
        let kind = self
            .workspace
            .kind(scope)
            .map_err(|error| workspace_failure(scope, error))?;
        match (kind, accepts) {
            (WorkspaceKind::Directory, ScopeAccepts::DirectoryOnly)
            | (WorkspaceKind::Directory | WorkspaceKind::File, ScopeAccepts::FileOrDirectory) => {
                Ok(())
            }
            (WorkspaceKind::File, ScopeAccepts::DirectoryOnly) => Err(ActionFailure::new(
                RejectionReason::NotADirectory,
                format!("{} is not a directory", scope.display()),
            )),
        }
    }

    fn ensure_current_revision(
        &mut self,
        relative: &Path,
        expected: blake3::Hash,
    ) -> Result<(), ActionFailure> {
        let revision = self
            .workspace
            .content_revision(relative)
            .map_err(|error| workspace_failure(relative, error))?;
        if revision != expected {
            self.index.forget(relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after the action was generated; read it again",
                    relative.display()
                ),
            ));
        }
        Ok(())
    }

    fn atomic_write(
        &mut self,
        relative: &Path,
        content: &[u8],
        permissions: Option<CapPermissions>,
        create_new: bool,
        expected_revision: Option<blake3::Hash>,
    ) -> Result<(), ActionFailure> {
        self.verify_root()?;
        let Err(error) = self.workspace.atomic_write(
            relative,
            content,
            permissions,
            create_new,
            expected_revision,
        ) else {
            return Ok(());
        };
        let stale = match &error {
            WorkspaceError::Changed => true,
            WorkspaceError::Io(error) => {
                create_new && error.kind() == io::ErrorKind::AlreadyExists
                    || expected_revision.is_some() && error.kind() == io::ErrorKind::NotFound
            }
            WorkspaceError::Symlink
            | WorkspaceError::NotNormalized
            | WorkspaceError::NotAFile
            | WorkspaceError::NotADirectory
            | WorkspaceError::RootChanged => false,
        };
        if stale {
            self.index.forget(relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!("{} changed while preparing the update", relative.display()),
            ));
        }
        let failure = ActionFailure::from(error);
        Err(ActionFailure {
            message: format!(
                "could not replace {}: {}",
                relative.display(),
                failure.message
            ),
            ..failure
        })
    }

    fn walk_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ActionFailure> {
        self.workspace
            .walk_files(scope)
            .map_err(|error| workspace_failure(scope, error))
    }

    fn search_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ActionFailure> {
        let kind = self
            .workspace
            .kind(scope)
            .map_err(|error| workspace_failure(scope, error))?;
        match kind {
            WorkspaceKind::File => Ok(vec![scope.to_path_buf()]),
            WorkspaceKind::Directory => self.walk_files(scope),
        }
    }

    fn current_revision_for_action(&self, action: &Action) -> Option<Revision> {
        let file = match action {
            Action::Read(read) => Some(read.file),
            Action::Write(write) => match &write.target {
                WriteTarget::Create { .. } => None,
                WriteTarget::Overwrite { file, .. } => Some(*file),
            },
            Action::Edit(edit) => Some(edit.file),
            Action::Glob(_) | Action::Search(_) | Action::Bash(_) => None,
        }?;
        let path = self.index.path(file)?;
        let (opened, metadata) = self.workspace.open_file(path).ok()?;
        let fingerprint = FileFingerprint::capture_workspace(&metadata);
        if fingerprint.length > self.limits.max_file_bytes {
            return Some(oversized_revision(&fingerprint));
        }
        let hash = content_hash(opened).ok()?;
        Some(hex_revision(&hash))
    }
}

impl World for FilesystemWorld {
    fn invalidate(&mut self) {
        self.index.invalidate();
    }

    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError> {
        self.observe_workspace()
            .map_err(|failure| WorldError::new(failure.code, failure.message))
    }

    fn execute(
        &mut self,
        action: Action,
        cancellation: &CancellationToken,
    ) -> Result<WorldExecution, WorldError> {
        let attempted = action.clone();
        let result = match action {
            Action::Read(read) => self.read(read.file, read.offset, read.limit),
            Action::Write(write) => match write.target {
                WriteTarget::Create { path } => self.create(&path, write.content),
                WriteTarget::Overwrite {
                    file,
                    base_revision,
                } => self.overwrite(file, &base_revision, write.content),
            },
            Action::Edit(edit) => self.edit(edit),
            Action::Glob(glob) => self.glob(glob.pattern, glob.path),
            Action::Search(search) => self.search(search),
            Action::Bash(bash) => self.bash(bash, cancellation),
        };

        let operation = match result {
            Ok(operation) => operation,
            Err(failure) => {
                let current_revision = self.current_revision_for_action(&attempted);
                let observation = Observation::ActionRejected(ActionRejected {
                    action: attempted,
                    reason: failure.code,
                    message: failure.message,
                    current_revision,
                });
                OperationResult {
                    observation,
                    refresh_required: failure.refresh_required,
                }
            }
        };
        let refresh = if operation.refresh_required {
            match self.observe_workspace() {
                Ok(observed) => WorkspaceRefresh::Observed(observed),
                Err(failure) => {
                    WorkspaceRefresh::Failed(WorldError::new(failure.code, failure.message))
                }
            }
        } else {
            WorkspaceRefresh::NotRequired
        };
        Ok(WorldExecution {
            primary: operation.observation,
            refresh,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{FilesystemWorld, WorldLimits};
    use crate::capability::CancellationToken;
    use crate::semantic::action::{Action, Read, Write, WriteTarget};
    use crate::semantic::refs::WorkspacePath;
    use crate::world::{WorkspaceRefresh, World};

    #[test]
    fn zero_limits_are_rejected_when_the_world_opens() {
        let root = tempfile::tempdir().unwrap();
        let limits = WorldLimits {
            max_glob_results: 0,
            ..WorldLimits::default()
        };
        let error = FilesystemWorld::new(root.path(), limits).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("max_glob_results"));
    }

    #[test]
    fn ambient_observation_hashes_only_new_or_changed_files() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.txt"), "one").unwrap();
        fs::write(root.path().join("two.txt"), "two").unwrap();
        let mut world = FilesystemWorld::new(root.path(), WorldLimits::default()).unwrap();

        world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 2);
        world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 2);

        fs::write(root.path().join("one.txt"), "one changed").unwrap();
        world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 3);
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_root_remains_a_valid_workspace_root() {
        let world = FilesystemWorld::new("/", WorldLimits::default()).unwrap();
        assert_eq!(world.root(), Path::new("/"));
    }

    #[test]
    fn ambient_observation_does_not_read_oversized_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.bin");
        let file = fs::File::create(&path).unwrap();
        let max_file_bytes = WorldLimits::default().max_file_bytes;
        file.set_len(max_file_bytes + 1).unwrap();
        let mut world = FilesystemWorld::new(root.path(), WorldLimits::default()).unwrap();

        let first = world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 0);
        assert_eq!(first.files.len(), 1);
        let first_revision = first.files[0].revision.clone();

        file.set_len(max_file_bytes + 2).unwrap();
        let second = world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 0);
        assert_ne!(second.files[0].revision, first_revision);
    }

    #[test]
    fn workspace_revision_is_derived_from_observed_contents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("value.txt");
        fs::write(&path, "one").unwrap();
        let mut world = FilesystemWorld::new(root.path(), WorldLimits::default()).unwrap();

        let initial = world.observe_workspace().unwrap().workspace_revision;
        world.invalidate();
        let unchanged = world.observe_workspace().unwrap().workspace_revision;
        assert_eq!(unchanged, initial);

        world.invalidate();
        fs::write(path, "two").unwrap();
        let changed = world.observe_workspace().unwrap().workspace_revision;
        assert_ne!(changed, initial);
    }

    #[test]
    fn execution_refreshes_once_only_after_a_possible_workspace_change() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.txt"), "one").unwrap();
        let mut world = FilesystemWorld::new(root.path(), WorldLimits::default()).unwrap();
        let file = world.observe_workspace().unwrap().files[0].file;
        let scans = world.workspace_scans;

        let read = world
            .execute(
                Action::Read(Read {
                    file,
                    offset: None,
                    limit: None,
                }),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(read.refresh, WorkspaceRefresh::NotRequired);
        assert_eq!(world.workspace_scans, scans);

        let write = world
            .execute(
                Action::Write(Write {
                    target: WriteTarget::Create {
                        path: WorkspacePath::new("two.txt").unwrap(),
                    },
                    content: "two".to_owned(),
                }),
                &CancellationToken::new(),
            )
            .unwrap();
        let WorkspaceRefresh::Observed(_observed) = write.refresh else {
            panic!("write should refresh the workspace");
        };
        assert_eq!(world.workspace_scans, scans + 1);
    }
}
