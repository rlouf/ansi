//! Implements the local coding tools exposed by the packaged profiles.
//!
//! The executor supports Pi's lowercase four-tool surface and a six-tool
//! Claude Code compatibility surface. Runtime path checks and revision-bound
//! mutations provide authority that must not be delegated to model-authored
//! JSON: every write or edit names the file revision the action was generated
//! against, and the executor rehashes the file before replacing it.

#[cfg(test)]
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io::Read as _;
use std::io::{self, Write as _};
#[cfg(unix)]
use std::os::fd::AsFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(unix))]
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cap_fs_ext::{DirExt as _, FollowSymlinks, OpenOptionsFollowExt as _, ambient_authority};
use cap_std::fs::{
    Dir as CapDir, File as CapFile, Metadata as CapMetadata, OpenOptions as CapOpenOptions,
    Permissions as CapPermissions,
};
use globset::{Glob as CompiledGlob, GlobSet, GlobSetBuilder};
use ignore::Match as IgnoreMatch;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
#[cfg(unix)]
use nix::fcntl::{FcntlArg, OFlag, fcntl};
#[cfg(unix)]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
use regex::{Regex, RegexBuilder};
#[cfg(not(unix))]
use wait_timeout::ChildExt;

use crate::capability::{ProviderSetupError, SessionContext, ToolContract};
use crate::provider::model::CancellationToken;
use crate::semantic::action::{Action, Bash, Replacement, Search, SearchOutput, WriteTarget};
use crate::semantic::observation::{
    ActionRejected, CommandFinished, CommandTermination, EditApplied, FileRead, FileWritten,
    FilesFound, Observation, ObservedFile, RejectionReason, SearchCompleted, SearchMatch,
    WorkspaceObserved,
};
use crate::semantic::refs::{FileId, FileRef, Revision, WorkspaceRevision};
use crate::world::{WorkspaceRefresh, World, WorldError, WorldExecution, WorldProvider};

const DEFAULT_READ_LINES: usize = 2_000;
const MAX_READ_LINES: usize = 10_000;
const MAX_FILE_BYTES: u64 = 16 * 1_024 * 1_024;
const MAX_WRITE_BYTES: usize = 8 * 1_024 * 1_024;
const MAX_GLOB_RESULTS: usize = 100;
const DEFAULT_GREP_RESULTS: usize = 250;
const MAX_SEARCH_RESULTS: usize = 10_000;
const MAX_SEARCH_CONTEXT_LINES: usize = 100;
const MAX_SEARCH_EXCERPT_BYTES: usize = 20_000;
const MAX_SEARCH_OBSERVATION_BYTES: usize = 1_048_576;
const SEARCH_FILE_OVERHEAD_BYTES: usize = 128;
const SEARCH_MATCH_OVERHEAD_BYTES: usize = 64;
const DEFAULT_BASH_TIMEOUT_MILLIS: u64 = 120_000;
const MAX_BASH_TIMEOUT_MILLIS: u64 = 600_000;
const MAX_BASH_CAPTURE_BYTES: usize = 1_048_576;
const BASH_CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(unix)]
const BASH_PIPE_DRAIN_GRACE: Duration = Duration::from_millis(250);
const TEMP_FILE_ATTEMPTS: usize = 128;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct ActionFailure {
    code: RejectionReason,
    message: String,
    refresh_required: bool,
}

#[derive(Debug)]
struct OperationResult {
    observation: Observation,
    refresh_required: bool,
}

struct SearchCollector {
    offset: usize,
    limit: usize,
    skipped: usize,
    captured_bytes: usize,
    files: BTreeMap<FileRef, ObservedFile>,
    matches: Vec<SearchMatch>,
    truncated: bool,
}

impl SearchCollector {
    fn new(offset: usize, limit: usize) -> Self {
        Self {
            offset,
            limit,
            skipped: 0,
            captured_bytes: 0,
            files: BTreeMap::new(),
            matches: Vec::with_capacity(limit),
            truncated: false,
        }
    }

    fn push(&mut self, mut matched: SearchMatch, observed: &ObservedFile) -> bool {
        if self.skipped < self.offset {
            self.skipped = self.skipped.saturating_add(1);
            return false;
        }
        if self.matches.len() >= self.limit {
            self.truncated = true;
            return true;
        }
        if matched.excerpt.len() > MAX_SEARCH_EXCERPT_BYTES {
            matched.excerpt.truncate(
                matched
                    .excerpt
                    .floor_char_boundary(MAX_SEARCH_EXCERPT_BYTES),
            );
            self.truncated = true;
        }
        let file_bytes = if self.files.contains_key(&observed.file) {
            0
        } else {
            observed
                .path
                .as_os_str()
                .as_encoded_bytes()
                .len()
                .saturating_add(observed.revision.as_str().len())
                .saturating_add(SEARCH_FILE_OVERHEAD_BYTES)
        };
        let fixed_bytes = file_bytes.saturating_add(SEARCH_MATCH_OVERHEAD_BYTES);
        let remaining = MAX_SEARCH_OBSERVATION_BYTES.saturating_sub(self.captured_bytes);
        if fixed_bytes > remaining {
            self.truncated = true;
            return true;
        }
        let excerpt_bytes = remaining
            .saturating_sub(fixed_bytes)
            .min(matched.excerpt.len());
        let budget_truncated = excerpt_bytes < matched.excerpt.len();
        if budget_truncated {
            matched
                .excerpt
                .truncate(matched.excerpt.floor_char_boundary(excerpt_bytes));
            self.truncated = true;
        }
        self.captured_bytes = self
            .captured_bytes
            .saturating_add(fixed_bytes)
            .saturating_add(matched.excerpt.len());
        self.files
            .entry(observed.file)
            .or_insert_with(|| observed.clone());
        self.matches.push(matched);
        budget_truncated
    }

    fn finish(self) -> (Vec<ObservedFile>, Vec<SearchMatch>, bool) {
        let mut selected = BTreeSet::new();
        let mut files = Vec::new();
        for matched in &self.matches {
            if selected.insert(matched.file)
                && let Some(observed) = self.files.get(&matched.file)
            {
                files.push(observed.clone());
            }
        }
        (files, self.matches, self.truncated)
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    length: u64,
    modified: Option<SystemTime>,
}

impl FileFingerprint {
    fn capture_workspace(metadata: &CapMetadata) -> Self {
        Self {
            length: metadata.len(),
            modified: metadata.modified().map(|time| time.into_std()).ok(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedRevision {
    fingerprint: FileFingerprint,
    revision: Revision,
}

impl RootIdentity {
    fn capture(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }

    fn capture_workspace(metadata: &CapMetadata) -> Self {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt as _;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

/// Executes the packaged profile tools inside one canonical workspace root.
///
/// File mutations require a current full-file digest established by `Read`.
/// `Bash` is intentionally a general shell action and therefore clears all
/// such stamps after it starts.
/// Unix file actions retain no-follow directory handles across final access.
/// Windows path checks are cooperative and do not defend against adversarial
/// reparse-point replacement.
#[derive(Debug)]
pub struct FilesystemWorld {
    root: PathBuf,
    workspace: WorkspaceDir,
    root_identity: RootIdentity,
    observed_revisions: BTreeMap<PathBuf, ObservedRevision>,
    file_references: BTreeMap<PathBuf, FileRef>,
    next_file_id: u64,
    revision_reads: usize,
    #[cfg(test)]
    workspace_scans: usize,
}

struct WorkspaceDir {
    directory: CapDir,
    #[cfg(test)]
    before_final_access: RefCell<Option<Box<dyn FnOnce() + Send>>>,
}

impl WorkspaceDir {
    fn open(path: &Path, expected: RootIdentity) -> io::Result<Self> {
        #[cfg(unix)]
        let directory = {
            if path == Path::new("/") {
                CapDir::open_ambient_dir(path, ambient_authority())?
            } else {
                let Some(parent) = path.parent() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "workspace root has no parent",
                    ));
                };
                let Some(name) = path.file_name() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "workspace root has no name",
                    ));
                };
                CapDir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name)?
            }
        };
        #[cfg(not(unix))]
        let directory = CapDir::open_ambient_dir(path, ambient_authority())?;
        if RootIdentity::capture_workspace(&directory.dir_metadata()?) != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace root changed while it was opened",
            ));
        }
        Ok(Self {
            directory,
            #[cfg(test)]
            before_final_access: RefCell::new(None),
        })
    }

    #[cfg(test)]
    fn replace_before_final_access(&self, hook: impl FnOnce() + Send + 'static) {
        self.before_final_access.replace(Some(Box::new(hook)));
    }

    fn before_final_access(&self) {
        #[cfg(test)]
        if let Some(hook) = self.before_final_access.take() {
            hook();
        }
    }

    fn open_file(&self, relative: &Path) -> io::Result<(CapFile, CapMetadata)> {
        let (parent, name) = self.open_parent(relative, ParentMode::Existing)?;
        open_file(&parent, &name)
    }

    fn open_action_file(&self, relative: &Path) -> io::Result<(CapFile, CapMetadata)> {
        let (parent, name) = self.open_parent(relative, ParentMode::Existing)?;
        self.before_final_access();
        open_file(&parent, &name)
    }

    fn content_revision(&self, relative: &Path) -> io::Result<blake3::Hash> {
        let (file, _metadata) = self.open_file(relative)?;
        file_content_revision(file)
    }

    fn atomic_write(
        &self,
        relative: &Path,
        content: &[u8],
        permissions: Option<CapPermissions>,
        create_new: bool,
        expected_revision: Option<blake3::Hash>,
    ) -> io::Result<()> {
        let mode = if create_new {
            ParentMode::Create
        } else {
            ParentMode::Existing
        };
        let (parent, name) = self.open_parent(relative, mode)?;
        let mut temporary = WorkspaceTemp::create(&parent)?;
        temporary.write(content)?;
        if let Some(permissions) = permissions {
            temporary.file.set_permissions(permissions)?;
        }
        self.before_final_access();
        if let Some(expected) = expected_revision {
            let (current, _metadata) = open_file(&parent, &name)?;
            if file_content_revision(current)? != expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file changed while preparing the update",
                ));
            }
        }
        if create_new {
            temporary.persist_noclobber(&name)
        } else {
            temporary.persist(&name)
        }
    }

    fn open_parent(&self, relative: &Path, mode: ParentMode) -> io::Result<(CapDir, OsString)> {
        let Some(name) = relative.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file path must name a path below the workspace root",
            ));
        };
        let mut directory = self.directory.try_clone()?;
        if let Some(parent) = relative.parent() {
            for component in parent.components() {
                let Component::Normal(part) = component else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "workspace paths must be normalized",
                    ));
                };
                directory = match directory.symlink_metadata(part) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "symbolic links are not allowed in workspace paths",
                        ));
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        return Err(io::Error::new(
                            io::ErrorKind::NotADirectory,
                            "workspace path component is not a directory",
                        ));
                    }
                    Ok(_metadata) => directory.open_dir_nofollow(part)?,
                    Err(error)
                        if error.kind() == io::ErrorKind::NotFound
                            && mode == ParentMode::Create =>
                    {
                        directory.create_dir(part)?;
                        directory.open_dir_nofollow(part)?
                    }
                    Err(error) => return Err(error),
                };
            }
        }
        Ok((directory, name.to_os_string()))
    }

    fn open_dir(&self, relative: &Path) -> io::Result<CapDir> {
        let mut directory = self.directory.try_clone()?;
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workspace paths must be normalized",
                ));
            };
            directory = open_child_dir(&directory, part)?;
        }
        Ok(directory)
    }

    fn kind(&self, relative: &Path) -> io::Result<WorkspaceKind> {
        if relative.as_os_str().is_empty() {
            return Ok(WorkspaceKind::Directory);
        }
        let (parent, name) = self.open_parent(relative, ParentMode::Existing)?;
        let metadata = parent.symlink_metadata(&name)?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "symbolic links are not allowed in workspace paths",
            ));
        }
        if file_type.is_file() {
            open_file(&parent, &name)?;
            return Ok(WorkspaceKind::File);
        }
        if file_type.is_dir() {
            parent.open_dir_nofollow(&name)?;
            return Ok(WorkspaceKind::Directory);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workspace path is not a file or directory",
        ))
    }

    fn walk_files(&self, scope: &Path) -> io::Result<Vec<PathBuf>> {
        let directory = self.open_dir(scope)?;
        let mut ignores = Vec::new();
        let mut files = Vec::new();
        walk_workspace(&directory, scope, &mut ignores, &mut files)?;
        Ok(files)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParentMode {
    Existing,
    Create,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkspaceKind {
    File,
    Directory,
}

struct WorkspaceTemp {
    parent: CapDir,
    name: OsString,
    file: CapFile,
    remove_on_drop: bool,
}

impl WorkspaceTemp {
    fn create(parent: &CapDir) -> io::Result<Self> {
        for _attempt in 0..TEMP_FILE_ATTEMPTS {
            let sequence = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = OsString::from(format!(".ansi-{}-{sequence}.tmp", std::process::id()));
            let mut options = CapOpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            match parent.open_with(&name, &options) {
                Ok(file) => {
                    return Ok(Self {
                        parent: parent.try_clone()?,
                        name,
                        file,
                        remove_on_drop: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a private workspace temporary file",
        ))
    }

    fn write(&mut self, content: &[u8]) -> io::Result<()> {
        self.file.write_all(content)?;
        self.file.flush()?;
        self.file.sync_all()
    }

    fn persist(mut self, destination: &OsStr) -> io::Result<()> {
        self.parent.rename(&self.name, &self.parent, destination)?;
        self.remove_on_drop = false;
        Ok(())
    }

    fn persist_noclobber(mut self, destination: &OsStr) -> io::Result<()> {
        self.parent
            .hard_link(&self.name, &self.parent, destination)?;
        if self.parent.remove_file(&self.name).is_ok() {
            self.remove_on_drop = false;
        }
        Ok(())
    }
}

impl Drop for WorkspaceTemp {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = self.parent.remove_file(&self.name);
        }
    }
}

fn open_file(parent: &CapDir, name: &OsStr) -> io::Result<(CapFile, CapMetadata)> {
    let mut options = CapOpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = parent.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not an ordinary file",
        ));
    }
    Ok((file, metadata))
}

fn open_child_dir(parent: &CapDir, name: &OsStr) -> io::Result<CapDir> {
    let metadata = parent.symlink_metadata(name)?;
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symbolic links are not allowed in workspace paths",
        ));
    }
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "workspace path component is not a directory",
        ));
    }
    parent.open_dir_nofollow(name)
}

fn walk_workspace(
    directory: &CapDir,
    relative: &Path,
    ignores: &mut Vec<Gitignore>,
    files: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let ignore = workspace_ignore(directory, relative)?;
    let added_ignore = ignore.is_some();
    if let Some(ignore) = ignore {
        ignores.push(ignore);
    }
    let mut entries = Vec::new();
    for entry in directory.entries()? {
        let entry = entry?;
        entries.push((entry.file_name(), entry.file_type()?));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, file_type) in entries {
        if name == OsStr::new(".git") {
            continue;
        }
        let path = relative.join(&name);
        if ignored(ignores, &path, file_type.is_dir()) {
            continue;
        }
        if file_type.is_file() {
            files.push(path);
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }
        let child = directory.open_dir_nofollow(&name)?;
        walk_workspace(&child, &path, ignores, files)?;
    }
    if added_ignore {
        ignores.pop();
    }
    Ok(())
}

fn workspace_ignore(directory: &CapDir, relative: &Path) -> io::Result<Option<Gitignore>> {
    let mut builder = GitignoreBuilder::new(relative);
    let mut has_rules = false;
    for name in [".gitignore", ".ignore"] {
        let (mut file, _metadata) = match open_file(directory, OsStr::new(name)) {
            Ok(opened) => opened,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.kind() == io::ErrorKind::InvalidInput =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut content = String::new();
        if file.read_to_string(&mut content).is_err() {
            continue;
        }
        for line in content.lines() {
            if builder.add_line(Some(relative.join(name)), line).is_ok() {
                has_rules = true;
            }
        }
    }
    if !has_rules {
        return Ok(None);
    }
    Ok(builder.build().ok())
}

fn ignored(ignores: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    for ignore in ignores.iter().rev() {
        match ignore.matched_path_or_any_parents(path, is_dir) {
            IgnoreMatch::None => {}
            IgnoreMatch::Ignore(_glob) => return true,
            IgnoreMatch::Whitelist(_glob) => return false,
        }
    }
    false
}

impl std::fmt::Debug for WorkspaceDir {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("WorkspaceDir").finish()
    }
}

/// Provides tool contracts that lower to canonical filesystem and process actions.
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
        crate::capability::builtin::contracts()
    }
}

impl WorldProvider for FilesystemProvider {
    fn contracts(&self) -> Vec<ToolContract> {
        Self::contracts()
    }

    fn start(&self, context: &SessionContext) -> Result<Box<dyn World>, ProviderSetupError> {
        Ok(Box::new(FilesystemWorld::new(context.workspace_root())?))
    }
}

impl FilesystemWorld {
    /// Opens an existing directory as the coding workspace.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the root is missing, inaccessible, or not a
    /// directory.
    pub fn new(root: impl AsRef<Path>) -> io::Result<Self> {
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
            observed_revisions: BTreeMap::new(),
            file_references: BTreeMap::new(),
            next_file_id: 1,
            revision_reads: 0,
            #[cfg(test)]
            workspace_scans: 0,
        })
    }

    /// Returns the canonical workspace directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn file_reference(&mut self, relative: &Path) -> FileRef {
        if let Some(reference) = self.file_references.get(relative) {
            return *reference;
        }
        let reference = FileRef::new(FileId::new(self.next_file_id));
        self.next_file_id = self.next_file_id.saturating_add(1);
        self.file_references
            .insert(relative.to_path_buf(), reference);
        reference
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
            let relative = &file.path;
            let path_bytes = relative.as_os_str().as_encoded_bytes();
            hasher.update(&(path_bytes.len() as u64).to_le_bytes());
            hasher.update(path_bytes);
            hasher.update(file.revision.as_str().as_bytes());
            files.push(file);
        }
        self.observed_revisions
            .retain(|path, _revision| present.contains(path));
        Ok(WorkspaceObserved {
            files,
            workspace_revision: WorkspaceRevision::new(hasher.finalize().to_hex().to_string()),
        })
    }

    fn invalidate_observations(&mut self) {
        self.observed_revisions.clear();
    }

    fn observe_file(&mut self, relative: PathBuf) -> Result<ObservedFile, ActionFailure> {
        let absolute = self.root.join(&relative);
        let (file, metadata) = self
            .workspace
            .open_file(&relative)
            .map_err(|error| self.io_failure(&absolute, error))?;
        let fingerprint = FileFingerprint::capture_workspace(&metadata);
        let revision = match self.observed_revisions.get(&relative) {
            Some(observed) if observed.fingerprint == fingerprint => observed.revision.clone(),
            Some(_) | None if fingerprint.length > MAX_FILE_BYTES => {
                oversized_revision(&fingerprint)
            }
            Some(_) | None => {
                self.revision_reads = self.revision_reads.saturating_add(1);
                let revision = file_content_revision(file)
                    .map_err(|error| self.io_failure(&absolute, error))?;
                Revision::new(revision.to_hex().to_string())
            }
        };
        self.observed_revisions.insert(
            relative.clone(),
            ObservedRevision {
                fingerprint,
                revision: revision.clone(),
            },
        );
        Ok(ObservedFile {
            file: self.file_reference(&relative),
            path: relative,
            revision,
        })
    }

    fn cache_revision(&mut self, relative: &Path, revision: Revision) {
        let Ok((_file, metadata)) = self.workspace.open_file(relative) else {
            return;
        };
        self.observed_revisions.insert(
            relative.to_path_buf(),
            ObservedRevision {
                fingerprint: FileFingerprint::capture_workspace(&metadata),
                revision,
            },
        );
    }

    fn read(
        &mut self,
        file_path: String,
        offset: Option<usize>,
        limit: Option<usize>,
    ) -> Result<OperationResult, ActionFailure> {
        let relative = self.file_path(&file_path, false)?;
        let absolute = self.root.join(&relative);
        let (file, metadata) = self
            .workspace
            .open_action_file(&relative)
            .map_err(|error| self.io_failure(&absolute, error))?;
        if metadata.len() > MAX_FILE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!(
                    "{} is {} bytes; Read accepts at most {MAX_FILE_BYTES} bytes",
                    absolute.display(),
                    metadata.len()
                ),
            ));
        }
        let bytes = read_bounded(file, MAX_FILE_BYTES)
            .map_err(|error| self.io_failure(&absolute, error))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!(
                    "{} grew beyond {MAX_FILE_BYTES} bytes while it was read",
                    absolute.display()
                ),
            ));
        }
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ActionFailure::new(
                RejectionReason::InvalidUtf8,
                format!("{} is not a UTF-8 text file", absolute.display()),
            )
        })?;

        let offset = offset.unwrap_or(1);
        let limit = limit.unwrap_or(DEFAULT_READ_LINES);
        if offset == 0 || limit == 0 || limit > MAX_READ_LINES {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!(
                    "offset must be at least 1 and limit must be between 1 and {MAX_READ_LINES}"
                ),
            ));
        }

        let revision = blake3::hash(&bytes);
        self.observed_revisions.insert(
            relative.clone(),
            ObservedRevision {
                fingerprint: FileFingerprint {
                    length: metadata.len(),
                    modified: metadata.modified().map(|time| time.into_std()).ok(),
                },
                revision: Revision::new(revision.to_hex().to_string()),
            },
        );
        let file = self.file_reference(&relative);
        let observation = Observation::FileRead(FileRead {
            file,
            revision: Revision::new(revision.to_hex().to_string()),
            offset,
            limit,
            contents: content.to_owned().into(),
        });
        Ok(OperationResult::new(observation))
    }

    fn write(
        &mut self,
        file_path: String,
        content: String,
        base_revision: Option<blake3::Hash>,
    ) -> Result<OperationResult, ActionFailure> {
        if content.len() > MAX_WRITE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("Write accepts at most {MAX_WRITE_BYTES} bytes"),
            ));
        }
        let relative = self.file_path(&file_path, true)?;
        let absolute = self.root.join(&relative);
        let existing = match self.workspace.open_file(&relative) {
            Ok((_file, metadata)) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(self.io_failure(&absolute, error)),
        };

        let (permissions, expected_revision) = if let Some(metadata) = &existing {
            let Some(expected) = base_revision else {
                return Err(ActionFailure::new(
                    RejectionReason::StaleRevision,
                    format!(
                        "{} was created after the action was generated; read it and overwrite it with its revision",
                        absolute.display()
                    ),
                ));
            };
            self.ensure_current_revision(&relative, expected)?;
            (Some(metadata.permissions()), Some(expected))
        } else {
            (None, None)
        };

        self.atomic_write(
            &relative,
            content.as_bytes(),
            permissions,
            existing.is_none(),
            expected_revision,
        )?;
        let revision = blake3::hash(content.as_bytes());
        let revision = Revision::new(revision.to_hex().to_string());
        self.cache_revision(&relative, revision.clone());
        let file = self.file_reference(&relative);
        let observation = Observation::FileWritten(FileWritten {
            file,
            path: relative,
            previous_revision: expected_revision
                .map(|revision| Revision::new(revision.to_hex().to_string())),
            revision,
            contents: content.into(),
        });
        Ok(OperationResult::new(observation).after_effect())
    }

    fn edit_exact(
        &mut self,
        file_path: String,
        edits: Vec<Replacement>,
        replace_all: bool,
        expected: blake3::Hash,
    ) -> Result<OperationResult, ActionFailure> {
        if edits.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "edits must contain at least one replacement",
            ));
        }
        for edit in &edits {
            if edit.search.is_empty() {
                return Err(ActionFailure::new(
                    RejectionReason::InvalidArguments,
                    "edit target cannot be empty",
                ));
            }
            if edit.search == edit.replacement {
                return Err(ActionFailure::new(
                    RejectionReason::NoChange,
                    "edit target and replacement are identical",
                ));
            }
        }
        let relative = self.file_path(&file_path, false)?;
        let absolute = self.root.join(&relative);
        let (file, metadata) = self
            .workspace
            .open_file(&relative)
            .map_err(|error| self.io_failure(&absolute, error))?;
        if metadata.len() > MAX_FILE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("{} is too large to edit", absolute.display()),
            ));
        }
        let bytes = read_bounded(file, MAX_FILE_BYTES)
            .map_err(|error| self.io_failure(&absolute, error))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("{} is too large to edit", absolute.display()),
            ));
        }
        if blake3::hash(&bytes) != expected {
            self.observed_revisions.remove(&relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after the action was generated; read it again",
                    absolute.display()
                ),
            ));
        }
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ActionFailure::new(
                RejectionReason::InvalidUtf8,
                format!("{} is not a UTF-8 text file", absolute.display()),
            )
        })?;
        let mut spans = Vec::new();
        for edit in &edits {
            let matches = content
                .match_indices(&edit.search)
                .map(|(start, _matched)| start)
                .collect::<Vec<_>>();
            if matches.is_empty() {
                return Err(ActionFailure::new(
                    RejectionReason::EditTargetNotFound,
                    "edit target was not found in the file",
                ));
            }
            if matches.len() > 1 && !replace_all {
                return Err(ActionFailure::new(
                    RejectionReason::AmbiguousEditTarget,
                    format!(
                        "edit target matched {} spans; include more context",
                        matches.len()
                    ),
                ));
            }
            for start in matches
                .into_iter()
                .take(if replace_all { usize::MAX } else { 1 })
            {
                spans.push(EditSpan {
                    start,
                    end: start + edit.search.len(),
                    new_text: edit.replacement.as_str(),
                });
            }
        }
        spans.sort_by_key(|span| span.start);
        if spans.windows(2).any(|pair| pair[0].end > pair[1].start) {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "edit targets overlap; merge them into one replacement",
            ));
        }
        let mut replacement = String::with_capacity(content.len());
        let mut cursor = 0;
        for span in &spans {
            replacement.push_str(&content[cursor..span.start]);
            replacement.push_str(span.new_text);
            cursor = span.end;
        }
        replacement.push_str(&content[cursor..]);
        if replacement.len() > MAX_WRITE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("edited file would exceed {MAX_WRITE_BYTES} bytes"),
            ));
        }
        self.atomic_write(
            &relative,
            replacement.as_bytes(),
            Some(metadata.permissions()),
            false,
            Some(expected),
        )?;
        let revision = blake3::hash(replacement.as_bytes());
        let revision = Revision::new(revision.to_hex().to_string());
        self.cache_revision(&relative, revision.clone());
        let file = self.file_reference(&relative);
        let observation = Observation::EditApplied(EditApplied {
            file,
            previous_revision: Revision::new(expected.to_hex().to_string()),
            revision,
            contents: replacement.into(),
        });
        Ok(OperationResult::new(observation).after_effect())
    }

    fn glob(
        &mut self,
        pattern: String,
        path: Option<PathBuf>,
    ) -> Result<OperationResult, ActionFailure> {
        if pattern.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let path = path.map(|path| path.to_string_lossy().into_owned());
        let scope = self.scope_path(path.as_deref(), true)?;
        let kind = self
            .workspace
            .kind(&scope)
            .map_err(|error| self.io_failure(&self.root.join(&scope), error))?;
        if kind != WorkspaceKind::Directory {
            return Err(ActionFailure::new(
                RejectionReason::NotADirectory,
                format!("{} is not a directory", self.root.join(&scope).display()),
            ));
        }
        let matcher = compile_glob(&pattern)?;
        let mut matches = Vec::new();
        for relative in self.walk_files(&scope)? {
            let scoped = relative.strip_prefix(&scope).unwrap_or(&relative);
            if matcher.is_match(&relative) || matcher.is_match(scoped) {
                matches.push(relative);
                if matches.len() > MAX_GLOB_RESULTS {
                    break;
                }
            }
        }
        let truncated = matches.len() > MAX_GLOB_RESULTS;
        matches.truncate(MAX_GLOB_RESULTS);
        let files = matches
            .into_iter()
            .map(|path| self.observe_file(path))
            .collect::<Result<Vec<_>, _>>()?;
        let observation = Observation::FilesFound(FilesFound {
            pattern,
            files,
            truncated,
        });
        Ok(OperationResult::new(observation))
    }

    fn search(&mut self, search: Search) -> Result<OperationResult, ActionFailure> {
        let Search {
            pattern,
            path,
            glob,
            output,
            before,
            after,
            case_insensitive,
            file_type,
            head_limit,
            offset,
            multiline,
        } = search;
        if pattern.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        if before > MAX_SEARCH_CONTEXT_LINES || after > MAX_SEARCH_CONTEXT_LINES {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!("before and after must each be at most {MAX_SEARCH_CONTEXT_LINES} lines"),
            ));
        }
        let requested = head_limit.unwrap_or(DEFAULT_GREP_RESULTS);
        if requested == 0 || requested > MAX_SEARCH_RESULTS {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!("head_limit must be between 1 and {MAX_SEARCH_RESULTS}"),
            ));
        }
        let regex = compile_regex(&pattern, case_insensitive, multiline)?;
        let path = path.map(|path| path.to_string_lossy().into_owned());
        let scope = self.scope_path(path.as_deref(), true)?;
        let filter = glob.as_deref().map(compile_glob).transpose()?;
        let files = self.search_files(&scope)?;
        let mut collector = SearchCollector::new(offset, requested);
        for relative in files {
            if !matches_file_filter(&relative, filter.as_ref(), file_type.as_deref()) {
                continue;
            }
            let Ok((file, metadata)) = self.workspace.open_file(&relative) else {
                continue;
            };
            if metadata.len() > MAX_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = read_bounded(file, MAX_FILE_BYTES) else {
                continue;
            };
            if bytes.len() as u64 > MAX_FILE_BYTES {
                continue;
            }
            let Ok(content) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let file = self.file_reference(&relative);
            let revision = Revision::new(blake3::hash(&bytes).to_hex().to_string());
            self.observed_revisions.insert(
                relative.clone(),
                ObservedRevision {
                    fingerprint: FileFingerprint::capture_workspace(&metadata),
                    revision: revision.clone(),
                },
            );
            let observed = ObservedFile {
                file,
                path: relative,
                revision,
            };
            if search_file(
                &regex,
                content,
                multiline,
                output,
                before,
                after,
                &observed,
                &mut collector,
            ) {
                break;
            }
        }
        let (files, matches, truncated) = collector.finish();
        let observation = Observation::SearchCompleted(SearchCompleted {
            query: pattern,
            output,
            files,
            matches,
            truncated,
        });
        Ok(OperationResult::new(observation))
    }

    fn bash(
        &mut self,
        bash: Bash,
        cancellation: &CancellationToken,
    ) -> Result<OperationResult, ActionFailure> {
        let Bash {
            command: command_text,
            timeout_millis,
        } = bash;
        if command_text.trim().is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "command cannot be empty",
            ));
        }
        let timeout = timeout_millis.unwrap_or(DEFAULT_BASH_TIMEOUT_MILLIS);
        if timeout == 0 || timeout > MAX_BASH_TIMEOUT_MILLIS {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!("timeout must be between 1 and {MAX_BASH_TIMEOUT_MILLIS} milliseconds"),
            ));
        }
        self.verify_root()?;
        let started = Instant::now();
        let mut command = Command::new("bash");
        command
            .arg("-lc")
            .arg(&command_text)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|error| {
            ActionFailure::new(
                RejectionReason::SpawnFailed,
                format!("could not start bash: {error}"),
            )
        })?;
        self.invalidate_observations();
        let outcome = run_spawned_bash(&mut child, command_text, started, timeout, cancellation);
        outcome.map_err(ActionFailure::after_effect)
    }

    fn verify_root(&self) -> Result<(), ActionFailure> {
        let current =
            fs::canonicalize(&self.root).map_err(|error| self.io_failure(&self.root, error))?;
        let metadata = fs::metadata(&current).map_err(|error| self.io_failure(&current, error))?;
        if current != self.root
            || !metadata.is_dir()
            || RootIdentity::capture(&metadata) != self.root_identity
        {
            return Err(ActionFailure::new(
                RejectionReason::InvalidPath,
                "workspace root changed after the tool session started",
            ));
        }
        Ok(())
    }

    fn file_path(&self, value: &str, allow_missing: bool) -> Result<PathBuf, ActionFailure> {
        let relative = self.normalized_relative(value, false)?;
        if !allow_missing {
            let kind = self
                .workspace
                .kind(&relative)
                .map_err(|error| self.io_failure(&self.root.join(&relative), error))?;
            if kind != WorkspaceKind::File {
                return Err(ActionFailure::new(
                    RejectionReason::NotAFile,
                    format!(
                        "{} is not an ordinary file",
                        self.root.join(&relative).display()
                    ),
                ));
            }
        }
        Ok(relative)
    }

    fn scope_path(&self, value: Option<&str>, allow_file: bool) -> Result<PathBuf, ActionFailure> {
        let Some(value) = value else {
            self.verify_root()?;
            return Ok(PathBuf::new());
        };
        let relative = self.normalized_relative(value, true)?;
        let kind = self
            .workspace
            .kind(&relative)
            .map_err(|error| self.io_failure(&self.root.join(&relative), error))?;
        if kind != WorkspaceKind::Directory && !(allow_file && kind == WorkspaceKind::File) {
            return Err(ActionFailure::new(
                RejectionReason::NotADirectory,
                format!(
                    "{} is not a searchable path",
                    self.root.join(&relative).display()
                ),
            ));
        }
        Ok(relative)
    }

    fn normalized_relative(&self, value: &str, allow_root: bool) -> Result<PathBuf, ActionFailure> {
        self.verify_root()?;
        if value.contains('\0') || value.trim().is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidPath,
                "path cannot be empty or contain NUL",
            ));
        }
        let supplied = Path::new(value);
        let candidate = if supplied.is_absolute() {
            supplied.strip_prefix(&self.root).map_err(|_error| {
                ActionFailure::new(
                    RejectionReason::InvalidPath,
                    format!(
                        "{} is outside workspace {}",
                        supplied.display(),
                        self.root.display()
                    ),
                )
            })?
        } else {
            supplied
        };
        let mut relative = PathBuf::new();
        for component in candidate.components() {
            match component {
                Component::Normal(part) => relative.push(part),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(ActionFailure::new(
                        RejectionReason::InvalidPath,
                        format!("path traversal is not allowed: {value}"),
                    ));
                }
            }
        }
        if relative.as_os_str().is_empty() && !allow_root {
            return Err(ActionFailure::new(
                RejectionReason::InvalidPath,
                "file path must name a path below the workspace root",
            ));
        }
        Ok(relative)
    }

    fn ensure_current_revision(
        &mut self,
        relative: &Path,
        expected: blake3::Hash,
    ) -> Result<(), ActionFailure> {
        let absolute = self.root.join(relative);
        let revision = self
            .workspace
            .content_revision(relative)
            .map_err(|error| self.io_failure(&absolute, error))?;
        if revision != expected {
            self.observed_revisions.remove(relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after the action was generated; read it again",
                    absolute.display()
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
        let absolute = self.root.join(relative);
        self.workspace
            .atomic_write(
                relative,
                content,
                permissions,
                create_new,
                expected_revision,
            )
            .map_err(|error| {
                let kind = error.kind();
                let stale = create_new && kind == io::ErrorKind::AlreadyExists
                    || expected_revision.is_some()
                        && (kind == io::ErrorKind::NotFound || kind == io::ErrorKind::InvalidData);
                if stale {
                    self.observed_revisions.remove(relative);
                    return ActionFailure::new(
                        RejectionReason::StaleRevision,
                        format!("{} changed while preparing the update", absolute.display()),
                    );
                }
                ActionFailure::new(
                    io_error_code(&error),
                    format!("could not replace {}: {error}", absolute.display()),
                )
            })
    }

    fn walk_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ActionFailure> {
        self.workspace
            .walk_files(scope)
            .map_err(|error| self.io_failure(&self.root.join(scope), error))
    }

    fn search_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ActionFailure> {
        let absolute = self.root.join(scope);
        let kind = self
            .workspace
            .kind(scope)
            .map_err(|error| self.io_failure(&absolute, error))?;
        match kind {
            WorkspaceKind::File => Ok(vec![scope.to_path_buf()]),
            WorkspaceKind::Directory => self.walk_files(scope),
        }
    }

    fn io_failure(&self, path: &Path, error: io::Error) -> ActionFailure {
        let code = match error.kind() {
            io::ErrorKind::NotFound => RejectionReason::NotFound,
            io::ErrorKind::PermissionDenied => RejectionReason::PermissionDenied,
            io::ErrorKind::InvalidInput => RejectionReason::InvalidPath,
            _ => RejectionReason::Io,
        };
        ActionFailure::new(code, format!("{}: {error}", path.display()))
    }
}

impl World for FilesystemWorld {
    fn invalidate(&mut self) {
        self.invalidate_observations();
    }

    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError> {
        self.observe_workspace()
            .map_err(|failure| WorldError::new(failure.message))
    }

    fn execute(
        &mut self,
        action: Action,
        cancellation: &CancellationToken,
    ) -> Result<WorldExecution, WorldError> {
        let attempted = action.clone();
        let result = match action {
            Action::Read(read) => self
                .path_for_reference(read.file)
                .and_then(|path| self.read(path, read.offset, read.limit)),
            Action::Write(write) => match write.target {
                WriteTarget::Create { path } => {
                    self.write(path.to_string_lossy().into_owned(), write.content, None)
                }
                WriteTarget::Overwrite {
                    file,
                    base_revision,
                } => self.path_for_reference(file).and_then(|path| {
                    let base_revision = supplied_hash(&base_revision)?;
                    self.write(path, write.content, Some(base_revision))
                }),
            },
            Action::Edit(edit) => self.path_for_reference(edit.file).and_then(|path| {
                let base_revision = supplied_hash(&edit.base_revision)?;
                self.edit_exact(path, edit.replacements, edit.replace_all, base_revision)
            }),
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
                Err(failure) => WorkspaceRefresh::Failed(WorldError::new(failure.message)),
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

impl FilesystemWorld {
    fn path_for_reference(&self, file: FileRef) -> Result<String, ActionFailure> {
        self.file_references
            .iter()
            .find_map(|(path, reference)| (*reference == file).then_some(path))
            .map(|path| path.to_string_lossy().into_owned())
            .ok_or_else(|| {
                ActionFailure::new(
                    RejectionReason::NotFound,
                    format!("{file} is not present in this workspace"),
                )
            })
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
        let path = self
            .file_references
            .iter()
            .find_map(|(path, reference)| (*reference == file).then_some(path))?;
        let (opened, metadata) = self.workspace.open_file(path).ok()?;
        let fingerprint = FileFingerprint::capture_workspace(&metadata);
        if fingerprint.length > MAX_FILE_BYTES {
            return Some(oversized_revision(&fingerprint));
        }
        let revision = file_content_revision(opened).ok()?;
        Some(Revision::new(revision.to_hex().to_string()))
    }
}

fn file_content_revision(mut file: CapFile) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    Ok(hasher.finalize())
}

fn read_bounded(file: CapFile, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn oversized_revision(fingerprint: &FileFingerprint) -> Revision {
    let FileFingerprint { length, modified } = fingerprint;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ansi.filesystem.oversized-revision.v1\0");
    hasher.update(&length.to_le_bytes());
    match modified {
        Some(modified) => match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => {
                hasher.update(&[1]);
                hasher.update(&duration.as_secs().to_le_bytes());
                hasher.update(&duration.subsec_nanos().to_le_bytes());
            }
            Err(error) => {
                let duration = error.duration();
                hasher.update(&[2]);
                hasher.update(&duration.as_secs().to_le_bytes());
                hasher.update(&duration.subsec_nanos().to_le_bytes());
            }
        },
        None => {
            hasher.update(&[0]);
        }
    }
    Revision::new(hasher.finalize().to_hex().to_string())
}

fn supplied_hash(revision: &Revision) -> Result<blake3::Hash, ActionFailure> {
    blake3::Hash::from_hex(revision.as_str()).map_err(|_error| {
        ActionFailure::new(
            RejectionReason::InvalidArguments,
            format!("{revision} is not a file revision"),
        )
    })
}

#[derive(Debug)]
struct EditSpan<'a> {
    start: usize,
    end: usize,
    new_text: &'a str,
}

fn compile_glob(pattern: &str) -> Result<GlobSet, ActionFailure> {
    let compiled = CompiledGlob::new(pattern).map_err(|error| {
        ActionFailure::new(
            RejectionReason::InvalidGlob,
            format!("invalid glob pattern {pattern:?}: {error}"),
        )
    })?;
    let mut builder = GlobSetBuilder::new();
    builder.add(compiled);
    builder.build().map_err(|error| {
        ActionFailure::new(
            RejectionReason::InvalidGlob,
            format!("could not compile glob pattern {pattern:?}: {error}"),
        )
    })
}

fn compile_regex(
    pattern: &str,
    case_insensitive: bool,
    multiline: bool,
) -> Result<Regex, ActionFailure> {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .multi_line(true)
        .dot_matches_new_line(multiline)
        .build()
        .map_err(|error| {
            ActionFailure::new(
                RejectionReason::InvalidRegex,
                format!("invalid regular expression {pattern:?}: {error}"),
            )
        })
}

fn matches_file_filter(relative: &Path, glob: Option<&GlobSet>, file_type: Option<&str>) -> bool {
    if glob.is_some_and(|matcher| !matcher.is_match(relative)) {
        return false;
    }
    let Some(file_type) = file_type else {
        return true;
    };
    let extension = relative
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    match file_type {
        "rust" => extension == "rs",
        "py" | "python" => extension == "py",
        "js" | "javascript" => matches!(extension, "js" | "jsx" | "mjs" | "cjs"),
        "ts" | "typescript" => matches!(extension, "ts" | "tsx" | "mts" | "cts"),
        "json" => extension == "json",
        "md" | "markdown" => matches!(extension, "md" | "markdown"),
        "toml" => extension == "toml",
        "yaml" => matches!(extension, "yaml" | "yml"),
        "c" => matches!(extension, "c" | "h"),
        "cpp" => matches!(extension, "cc" | "cpp" | "cxx" | "hh" | "hpp"),
        "go" => extension == "go",
        "java" => extension == "java",
        "sh" | "shell" => matches!(extension, "sh" | "bash"),
        other => extension == other,
    }
}

#[allow(clippy::too_many_arguments)]
fn search_file(
    regex: &Regex,
    content: &str,
    multiline: bool,
    output: SearchOutput,
    before: usize,
    after: usize,
    observed: &ObservedFile,
    collector: &mut SearchCollector,
) -> bool {
    match output {
        SearchOutput::FilesWithMatches => {
            let mut found = false;
            visit_search_lines(content, regex, multiline, |_index, _line, matched| {
                found = matched;
                found
            });
            if !found {
                return false;
            }
            collector.push(
                SearchMatch {
                    file: observed.file,
                    line: None,
                    excerpt: String::new(),
                },
                observed,
            )
        }
        SearchOutput::Count => {
            let mut count = 0usize;
            visit_search_lines(content, regex, multiline, |_index, _line, matched| {
                count = count.saturating_add(usize::from(matched));
                false
            });
            if count == 0 {
                return false;
            }
            collector.push(
                SearchMatch {
                    file: observed.file,
                    line: None,
                    excerpt: count.to_string(),
                },
                observed,
            )
        }
        SearchOutput::Content => search_content_lines(
            content, regex, multiline, before, after, observed, collector,
        ),
    }
}

fn search_content_lines(
    content: &str,
    regex: &Regex,
    multiline: bool,
    before: usize,
    after: usize,
    observed: &ObservedFile,
    collector: &mut SearchCollector,
) -> bool {
    let mut history: VecDeque<(usize, &str)> = VecDeque::with_capacity(before);
    let mut after_remaining = 0usize;
    let mut last_emitted = None;
    let mut stop = false;
    visit_search_lines(content, regex, multiline, |index, line, matched| {
        if matched {
            for (history_index, history_line) in &history {
                if last_emitted.is_some_and(|last| *history_index <= last) {
                    continue;
                }
                stop = push_search_line(*history_index, history_line, observed, collector);
                last_emitted = Some(*history_index);
                if stop {
                    return true;
                }
            }
            if last_emitted.is_none_or(|last| index > last) {
                stop = push_search_line(index, line, observed, collector);
                last_emitted = Some(index);
                if stop {
                    return true;
                }
            }
            after_remaining = after;
        } else if after_remaining != 0 {
            stop = push_search_line(index, line, observed, collector);
            last_emitted = Some(index);
            after_remaining = after_remaining.saturating_sub(1);
            if stop {
                return true;
            }
        }
        if before != 0 {
            history.push_back((index, line));
            if history.len() > before {
                history.pop_front();
            }
        }
        false
    });
    stop
}

fn push_search_line(
    index: usize,
    line: &str,
    observed: &ObservedFile,
    collector: &mut SearchCollector,
) -> bool {
    collector.push(
        SearchMatch {
            file: observed.file,
            line: u64::try_from(index.saturating_add(1)).ok(),
            excerpt: line.to_owned(),
        },
        observed,
    )
}

fn visit_search_lines<'a>(
    content: &'a str,
    regex: &Regex,
    multiline: bool,
    mut visit: impl FnMut(usize, &'a str, bool) -> bool,
) {
    let line_count = content.lines().count();
    if line_count == 0 {
        return;
    }
    let mut matches = regex.find_iter(content).peekable();
    let mut byte_offset = 0usize;
    for (index, segment) in content.split_inclusive('\n').enumerate() {
        let without_newline = segment.strip_suffix('\n').unwrap_or(segment);
        let line = without_newline
            .strip_suffix('\r')
            .unwrap_or(without_newline);
        let content_end = byte_offset.saturating_add(without_newline.len());
        let segment_end = byte_offset.saturating_add(segment.len());
        let assignment_end = if index.saturating_add(1) == line_count {
            segment_end
        } else {
            content_end
        };
        let matched = if multiline {
            let mut matched = false;
            while matches
                .peek()
                .is_some_and(|candidate| candidate.start() <= assignment_end)
            {
                matches.next();
                matched = true;
            }
            matched
        } else {
            regex.is_match(line)
        };
        if visit(index, line, matched) {
            return;
        }
        byte_offset = segment_end;
    }
}

#[derive(Debug)]
struct CapturedPipe {
    bytes: Vec<u8>,
    truncated: bool,
}

impl CapturedPipe {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            truncated: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let remaining = MAX_BASH_CAPTURE_BYTES.saturating_sub(self.bytes.len());
        if bytes.len() > remaining {
            self.truncated = true;
        }
        self.bytes
            .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
    }
}

#[cfg(not(unix))]
fn capture_pipe<R>(mut pipe: R) -> thread::JoinHandle<io::Result<CapturedPipe>>
where
    R: io::Read + Send + 'static,
{
    thread::spawn(move || {
        let mut capture = CapturedPipe::new();
        let mut buffer = [0_u8; 8_192];
        loop {
            let count = pipe.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            capture.push(&buffer[..count]);
        }
        Ok(capture)
    })
}

#[cfg(not(unix))]
fn join_capture(
    handle: Option<thread::JoinHandle<io::Result<CapturedPipe>>>,
) -> Result<CapturedPipe, ActionFailure> {
    let Some(handle) = handle else {
        return Ok(CapturedPipe::new());
    };
    handle
        .join()
        .map_err(|_panic| ActionFailure::new(RejectionReason::Io, "bash output reader panicked"))?
        .map_err(|error| {
            ActionFailure::new(
                RejectionReason::Io,
                format!("reading bash output failed: {error}"),
            )
        })
}

#[cfg(unix)]
fn run_spawned_bash(
    child: &mut std::process::Child,
    command: String,
    started: Instant,
    timeout_millis: u64,
    cancellation: &CancellationToken,
) -> Result<OperationResult, ActionFailure> {
    let child_id = child.id();
    let result = capture_spawned_bash(child, command, started, timeout_millis, cancellation);
    if result.is_err() {
        terminate_process_group(child_id, child);
        let _ = child.wait();
    }
    result
}

#[cfg(unix)]
fn capture_spawned_bash(
    child: &mut std::process::Child,
    command: String,
    started: Instant,
    timeout_millis: u64,
    cancellation: &CancellationToken,
) -> Result<OperationResult, ActionFailure> {
    let child_id = child.id();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(pipe) = stdout.as_ref() {
        set_nonblocking(pipe).map_err(bash_read_failure)?;
    }
    if let Some(pipe) = stderr.as_ref() {
        set_nonblocking(pipe).map_err(bash_read_failure)?;
    }

    let mut captured_stdout = CapturedPipe::new();
    let mut captured_stderr = CapturedPipe::new();
    let deadline = started + Duration::from_millis(timeout_millis);
    let mut status = None;
    let mut cancelled = false;
    let mut timed_out = false;
    let mut drain_deadline = None;

    loop {
        if let Err(error) = drain_nonblocking(&mut stdout, &mut captured_stdout)
            .and_then(|()| drain_nonblocking(&mut stderr, &mut captured_stderr))
        {
            terminate_process_group(child_id, child);
            let _ = child.wait();
            return Err(bash_read_failure(error));
        }

        let now = Instant::now();
        if status.is_none() {
            if cancellation.is_cancelled() {
                cancelled = true;
                terminate_process_group(child_id, child);
                status = Some(reap_interrupted_bash(child)?);
            } else if now >= deadline {
                timed_out = true;
                terminate_process_group(child_id, child);
                status = Some(reap_interrupted_bash(child)?);
            } else {
                status = child.try_wait().map_err(|error| {
                    ActionFailure::new(
                        RejectionReason::Io,
                        format!("waiting for bash failed: {error}"),
                    )
                })?;
            }
            if status.is_some() {
                drain_deadline = Some(Instant::now() + BASH_PIPE_DRAIN_GRACE);
            }
        }

        if status.is_some() && stdout.is_none() && stderr.is_none() {
            break;
        }
        if drain_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            drop(stdout);
            drop(stderr);
            break;
        }

        let now = Instant::now();
        let wait = if let Some(drain_deadline) = drain_deadline {
            drain_deadline.saturating_duration_since(now)
        } else {
            deadline.saturating_duration_since(now)
        }
        .min(BASH_CANCELLATION_POLL_INTERVAL);
        poll_pipes(stdout.as_ref(), stderr.as_ref(), wait).map_err(bash_read_failure)?;
    }

    let status = status.expect("bash must terminate before output draining finishes");
    let duration_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    if cancelled {
        return Err(ActionFailure::new(
            RejectionReason::Cancelled,
            format!("command cancelled after {duration_millis} ms"),
        ));
    }
    Ok(command_result(
        command,
        status,
        timed_out,
        duration_millis,
        captured_stdout,
        captured_stderr,
    ))
}

#[cfg(not(unix))]
fn run_spawned_bash(
    child: &mut std::process::Child,
    command: String,
    started: Instant,
    timeout_millis: u64,
    cancellation: &CancellationToken,
) -> Result<OperationResult, ActionFailure> {
    let child_id = child.id();
    let stdout = child.stdout.take().map(capture_pipe);
    let stderr = child.stderr.take().map(capture_pipe);
    let deadline = started + Duration::from_millis(timeout_millis);
    let status = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let status = child
            .wait_timeout(remaining.min(BASH_CANCELLATION_POLL_INTERVAL))
            .map_err(|error| {
                ActionFailure::new(
                    RejectionReason::Io,
                    format!("waiting for bash failed: {error}"),
                )
            })?;
        if status.is_some() || cancellation.is_cancelled() || remaining.is_zero() {
            break status;
        }
    };
    let interrupted = status.is_none();
    let cancelled = interrupted && cancellation.is_cancelled();
    let timed_out = interrupted && !cancelled;
    let status = if let Some(status) = status {
        status
    } else {
        terminate_process_group(child_id, child);
        reap_interrupted_bash(child)?
    };
    let stdout = join_capture(stdout)?;
    let stderr = join_capture(stderr)?;
    let duration_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    if cancelled {
        return Err(ActionFailure::new(
            RejectionReason::Cancelled,
            format!("command cancelled after {duration_millis} ms"),
        ));
    }
    Ok(command_result(
        command,
        status,
        timed_out,
        duration_millis,
        stdout,
        stderr,
    ))
}

#[cfg(unix)]
fn set_nonblocking(pipe: &impl AsFd) -> io::Result<()> {
    let flags = fcntl(pipe, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    fcntl(
        pipe,
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(io::Error::from)?;
    Ok(())
}

#[cfg(unix)]
fn drain_nonblocking<R: io::Read>(
    pipe: &mut Option<R>,
    capture: &mut CapturedPipe,
) -> io::Result<()> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(());
    };
    let mut reached_eof = false;
    let mut buffer = [0_u8; 8_192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => {
                reached_eof = true;
                break;
            }
            Ok(count) => capture.push(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if reached_eof {
        *pipe = None;
    }
    Ok(())
}

#[cfg(unix)]
fn poll_pipes(
    stdout: Option<&std::process::ChildStdout>,
    stderr: Option<&std::process::ChildStderr>,
    timeout: Duration,
) -> io::Result<()> {
    let mut descriptors = Vec::with_capacity(2);
    if let Some(stdout) = stdout {
        descriptors.push(PollFd::new(
            stdout.as_fd(),
            PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
        ));
    }
    if let Some(stderr) = stderr {
        descriptors.push(PollFd::new(
            stderr.as_fd(),
            PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
        ));
    }
    let timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
    match poll(&mut descriptors, timeout) {
        Ok(_ready) => Ok(()),
        Err(error) if io::Error::from(error).kind() == io::ErrorKind::Interrupted => Ok(()),
        Err(error) => Err(io::Error::from(error)),
    }
}

fn reap_interrupted_bash(
    child: &mut std::process::Child,
) -> Result<std::process::ExitStatus, ActionFailure> {
    child.wait().map_err(|error| {
        ActionFailure::new(
            RejectionReason::Io,
            format!("reaping interrupted bash failed: {error}"),
        )
    })
}

fn bash_read_failure(error: io::Error) -> ActionFailure {
    ActionFailure::new(
        RejectionReason::Io,
        format!("reading bash output failed: {error}"),
    )
}

fn command_result(
    command: String,
    status: std::process::ExitStatus,
    timed_out: bool,
    duration_millis: u64,
    stdout: CapturedPipe,
    stderr: CapturedPipe,
) -> OperationResult {
    OperationResult::new(Observation::CommandFinished(CommandFinished {
        command,
        termination: command_termination(&status, timed_out),
        duration_millis,
        stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
        stdout_truncated: stdout.truncated,
        stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
        stderr_truncated: stderr.truncated,
    }))
    .after_effect()
}

#[cfg(unix)]
fn command_termination(status: &std::process::ExitStatus, timed_out: bool) -> CommandTermination {
    use std::os::unix::process::ExitStatusExt as _;

    if timed_out {
        CommandTermination::TimedOut
    } else if let Some(code) = status.code() {
        CommandTermination::Exited { code }
    } else {
        CommandTermination::Signaled {
            signal: status.signal(),
        }
    }
}

#[cfg(not(unix))]
fn command_termination(status: &std::process::ExitStatus, timed_out: bool) -> CommandTermination {
    if timed_out {
        CommandTermination::TimedOut
    } else if let Some(code) = status.code() {
        CommandTermination::Exited { code }
    } else {
        CommandTermination::Signaled { signal: None }
    }
}

#[cfg(unix)]
fn terminate_process_group(child_id: u32, child: &mut std::process::Child) {
    let _ = killpg(Pid::from_raw(child_id.cast_signed()), Signal::SIGKILL);
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_process_group(_child_id: u32, child: &mut std::process::Child) {
    let _ = child.kill();
}

fn io_error_code(error: &io::Error) -> RejectionReason {
    match error.kind() {
        io::ErrorKind::NotFound => RejectionReason::NotFound,
        io::ErrorKind::PermissionDenied => RejectionReason::PermissionDenied,
        _ => RejectionReason::Io,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use super::{FilesystemWorld, MAX_FILE_BYTES};
    use crate::provider::model::CancellationToken;
    use crate::semantic::action::{Action, Edit, Read, Replacement, Write, WriteTarget};
    use crate::semantic::observation::{Observation, RejectionReason};
    use crate::semantic::refs::{FileRef, Revision};
    use crate::world::{WorkspaceRefresh, World};

    fn file(world: &mut FilesystemWorld, path: &str) -> (FileRef, Revision) {
        let observed = world.observe().unwrap();
        let file = observed
            .files
            .into_iter()
            .find(|file| file.path == Path::new(path))
            .unwrap();
        (file.file, file.revision)
    }

    fn execute(world: &mut FilesystemWorld, action: Action) -> Observation {
        world
            .execute(action, &CancellationToken::new())
            .unwrap()
            .primary
    }

    #[test]
    fn ambient_observation_hashes_only_new_or_changed_files() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.txt"), "one").unwrap();
        fs::write(root.path().join("two.txt"), "two").unwrap();
        let mut world = FilesystemWorld::new(root.path()).unwrap();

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
        let world = FilesystemWorld::new("/").unwrap();
        assert_eq!(world.root(), Path::new("/"));
    }

    #[test]
    fn ambient_observation_does_not_read_oversized_files() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("large.bin");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        let mut world = FilesystemWorld::new(root.path()).unwrap();

        let first = world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 0);
        assert_eq!(first.files.len(), 1);
        let first_revision = first.files[0].revision.clone();

        file.set_len(MAX_FILE_BYTES + 2).unwrap();
        let second = world.observe_workspace().unwrap();
        assert_eq!(world.revision_reads, 0);
        assert_ne!(second.files[0].revision, first_revision);
    }

    #[test]
    fn workspace_revision_is_derived_from_observed_contents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("value.txt");
        fs::write(&path, "one").unwrap();
        let mut world = FilesystemWorld::new(root.path()).unwrap();

        let initial = world.observe_workspace().unwrap().workspace_revision;
        world.invalidate_observations();
        let unchanged = world.observe_workspace().unwrap().workspace_revision;
        assert_eq!(unchanged, initial);

        world.invalidate_observations();
        fs::write(path, "two").unwrap();
        let changed = world.observe_workspace().unwrap().workspace_revision;
        assert_ne!(changed, initial);
    }

    #[test]
    fn execution_refreshes_once_only_after_a_possible_workspace_change() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("one.txt"), "one").unwrap();
        let mut world = FilesystemWorld::new(root.path()).unwrap();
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
                        path: PathBuf::from("two.txt"),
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

    #[cfg(unix)]
    #[test]
    fn read_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("value.txt"), "inside\n").unwrap();
        fs::write(outside.join("value.txt"), "outside\n").unwrap();
        let mut world = FilesystemWorld::new(&root).unwrap();
        let (file, _revision) = file(&mut world, "nested/value.txt");
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Read(Read {
                file,
                offset: None,
                limit: None,
            }),
        );

        let Observation::FileRead(read) = observation else {
            panic!("expected file read, got {observation:?}");
        };
        assert_eq!(&*read.contents, "inside\n");
    }

    #[cfg(unix)]
    #[test]
    fn create_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        let mut world = FilesystemWorld::new(&root).unwrap();
        world.observe().unwrap();
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Write(Write {
                target: WriteTarget::Create {
                    path: PathBuf::from("nested/created.txt"),
                },
                content: "created\n".to_owned(),
            }),
        );

        let Observation::FileWritten(_written) = observation else {
            panic!("expected file written, got {observation:?}");
        };
        assert_eq!(
            fs::read_to_string(detached.join("created.txt")).unwrap(),
            "created\n"
        );
        assert!(!outside.join("created.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("value.txt"), "before\n").unwrap();
        fs::write(outside.join("value.txt"), "before\n").unwrap();
        let mut world = FilesystemWorld::new(&root).unwrap();
        let (file, revision) = file(&mut world, "nested/value.txt");
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Write(Write {
                target: WriteTarget::Overwrite {
                    file,
                    base_revision: revision,
                },
                content: "after\n".to_owned(),
            }),
        );

        let Observation::FileWritten(_written) = observation else {
            panic!("expected file written, got {observation:?}");
        };
        assert_eq!(
            fs::read_to_string(detached.join("value.txt")).unwrap(),
            "after\n"
        );
        assert_eq!(
            fs::read_to_string(outside.join("value.txt")).unwrap(),
            "before\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn edit_stays_with_the_retained_directory_after_path_replacement() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let outside = sandbox.path().join("outside");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(nested.join("value.txt"), "before\n").unwrap();
        fs::write(outside.join("value.txt"), "before\n").unwrap();
        let mut world = FilesystemWorld::new(&root).unwrap();
        let (file, revision) = file(&mut world, "nested/value.txt");
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), detached_for_hook).unwrap();
            symlink(outside_for_hook, root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Edit(Edit {
                file,
                base_revision: revision,
                replacements: vec![Replacement {
                    search: "before".to_owned(),
                    replacement: "after".to_owned(),
                }],
                replace_all: false,
            }),
        );

        let Observation::EditApplied(_edit) = observation else {
            panic!("expected edit applied, got {observation:?}");
        };
        assert_eq!(
            fs::read_to_string(detached.join("value.txt")).unwrap(),
            "after\n"
        );
        assert_eq!(
            fs::read_to_string(outside.join("value.txt")).unwrap(),
            "before\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_remains_no_clobber_in_the_retained_replaced_directory() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("workspace");
        let nested = root.join("nested");
        let detached = sandbox.path().join("detached");
        fs::create_dir_all(&nested).unwrap();
        let mut world = FilesystemWorld::new(&root).unwrap();
        world.observe().unwrap();
        let root_for_hook = root.clone();
        let detached_for_hook = detached.clone();
        world.workspace.replace_before_final_access(move || {
            fs::rename(root_for_hook.join("nested"), &detached_for_hook).unwrap();
            fs::write(detached_for_hook.join("created.txt"), "adversary\n").unwrap();
            fs::create_dir(root_for_hook.join("nested")).unwrap();
        });

        let observation = execute(
            &mut world,
            Action::Write(Write {
                target: WriteTarget::Create {
                    path: PathBuf::from("nested/created.txt"),
                },
                content: "created\n".to_owned(),
            }),
        );

        let Observation::ActionRejected(rejected) = observation else {
            panic!("expected stale rejection, got {observation:?}");
        };
        assert_eq!(rejected.reason, RejectionReason::StaleRevision);
        assert_eq!(
            fs::read_to_string(detached.join("created.txt")).unwrap(),
            "adversary\n"
        );
        assert!(!nested.join("created.txt").exists());
    }
}
