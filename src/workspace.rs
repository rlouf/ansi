//! Defines the narrow world boundary and bootstrap workspace implementations.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::actions::Edit;
use crate::observations::{
    EditRejected, EditRejectionReason, EditResult, ObservedFile, ReadResult, SearchMatch,
    SearchResult, StaleRevision, TestOutcome, TestRunResult, TestStatus, WorkspaceObserved,
};
use crate::types::{
    FileId, FileRef, FileSnapshot, KnownFile, KnownTest, RelativePath, Revision, TestId, TestRef,
    WorkspaceId, WorkspaceRevision,
};

/// Represents the exhaustive result of attempting one edit side effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditExecutionResult {
    /// Reports a successfully applied replacement.
    Applied(EditResult),
    /// Reports a semantic rejection that did not change the world.
    Rejected(EditRejected),
    /// Reports a revision race that did not change the world.
    Stale(StaleRevision),
}

/// Reports failures at the workspace integration boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    /// Reports a file reference not minted by this workspace.
    UnknownFile(FileRef),
    /// Reports a test reference not minted by this workspace.
    UnknownTest(TestRef),
    /// Reports a human-facing file path not present in the workspace.
    UnknownPath(String),
    /// Reports a human-facing test name not present in the workspace.
    UnknownTestName(String),
    /// Reports a path that is not canonical and workspace-relative.
    InvalidRelativePath(String),
    /// Reports a root that is not an existing directory.
    InvalidRoot(String),
    /// Reports a file that disappeared or became unsafe to access.
    FileUnavailable(FileRef),
    /// Reports a known file whose current bytes are not valid UTF-8.
    InvalidUtf8(FileRef),
    /// Reports an operating-system failure without erasing its meaning.
    Io(String),
    /// Reports an adapter boundary deliberately left unimplemented.
    Unsupported(&'static str),
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFile(file) => write!(formatter, "unknown file reference {file}"),
            Self::UnknownTest(test) => write!(formatter, "unknown test reference {test}"),
            Self::UnknownPath(path) => write!(formatter, "unknown workspace path {path}"),
            Self::UnknownTestName(name) => write!(formatter, "unknown test name {name}"),
            Self::InvalidRelativePath(path) => {
                write!(
                    formatter,
                    "path is not canonical and workspace-relative: {path}"
                )
            }
            Self::InvalidRoot(root) => {
                write!(formatter, "workspace root is not a directory: {root}")
            }
            Self::FileUnavailable(file) => write!(formatter, "file is unavailable: {file}"),
            Self::InvalidUtf8(file) => write!(formatter, "file is not valid UTF-8: {file}"),
            Self::Io(message) => message.fmt(formatter),
            Self::Unsupported(message) => message.fmt(formatter),
        }
    }
}

impl Error for WorkspaceError {}

impl From<std::io::Error> for WorkspaceError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Separates harness semantics from a concrete repository or editor world.
pub trait Workspace {
    /// Observes cheap ambient inventory and revision state.
    ///
    /// # Errors
    ///
    /// Returns an adapter error when the current world cannot be observed.
    fn observe(&mut self) -> Result<WorkspaceObserved, WorkspaceError>;

    /// Returns the current revision, or absence when a known file disappeared.
    ///
    /// # Errors
    ///
    /// Returns [`WorkspaceError::UnknownFile`] for a reference not owned by this workspace.
    fn current_revision(&self, file: FileRef) -> Result<Option<Revision>, WorkspaceError>;

    /// Reads one known file lazily.
    ///
    /// # Errors
    ///
    /// Returns an adapter error when the reference is unknown or the file cannot be read safely.
    fn read(&self, file: FileRef) -> Result<ReadResult, WorkspaceError>;

    /// Searches current file content lazily.
    ///
    /// # Errors
    ///
    /// Returns an adapter error when current workspace files cannot be searched.
    fn search(&mut self, query: &str) -> Result<SearchResult, WorkspaceError>;

    /// Applies one edit after rechecking its state-sensitive preconditions.
    ///
    /// # Errors
    ///
    /// Returns an adapter error when the selected reference is unknown or world access fails.
    fn apply_edit(&mut self, edit: Edit) -> Result<EditExecutionResult, WorkspaceError>;

    /// Runs discovered tests against the current workspace revision.
    ///
    /// # Errors
    ///
    /// Returns an adapter error for unknown tests or unsupported test integration.
    fn run_tests(&mut self, tests: &[TestRef]) -> Result<TestRunResult, WorkspaceError>;
}

/// Provides a deterministic fake world for semantic and loop tests.
#[derive(Debug, Clone)]
pub struct InMemoryWorkspace {
    root: String,
    workspace_id: WorkspaceId,
    contents: BTreeMap<FileRef, String>,
    files_by_path: BTreeMap<String, KnownFile>,
    paths_by_file: BTreeMap<FileRef, String>,
    tests_by_name: BTreeMap<String, KnownTest>,
    test_results: BTreeMap<TestRef, bool>,
}

impl InMemoryWorkspace {
    /// Creates a fake workspace whose complete inventory is ambiently observable.
    #[must_use]
    pub fn new(files: BTreeMap<String, String>, tests: BTreeMap<String, bool>) -> Self {
        let mut contents = BTreeMap::new();
        let mut files_by_path = BTreeMap::new();
        let mut paths_by_file = BTreeMap::new();
        for (index, (path, content)) in files.into_iter().enumerate() {
            let reference = FileRef::new(FileId::new(index as u64 + 1));
            let file = KnownFile::new(reference, RelativePath::new(path.clone()));
            contents.insert(reference, content);
            paths_by_file.insert(reference, path.clone());
            files_by_path.insert(path, file);
        }

        let mut tests_by_name = BTreeMap::new();
        let mut test_results = BTreeMap::new();
        for (index, (name, passed)) in tests.into_iter().enumerate() {
            let reference = TestRef::new(TestId::new(index as u64 + 1));
            let test = KnownTest::new(reference, name.clone());
            test_results.insert(reference, passed);
            tests_by_name.insert(name, test);
        }

        Self {
            root: "/workspace".to_owned(),
            workspace_id: WorkspaceId::new("memory:/workspace"),
            contents,
            files_by_path,
            paths_by_file,
            tests_by_name,
            test_results,
        }
    }

    /// Returns the stable reference assigned to one seeded path.
    ///
    /// # Errors
    ///
    /// Returns [`WorkspaceError::UnknownPath`] when the path was not seeded.
    pub fn file_ref(&self, path: &str) -> Result<FileRef, WorkspaceError> {
        let Some(file) = self.files_by_path.get(path) else {
            return Err(WorkspaceError::UnknownPath(path.to_owned()));
        };
        Ok(file.reference)
    }

    /// Returns the stable reference assigned to one seeded test name.
    ///
    /// # Errors
    ///
    /// Returns [`WorkspaceError::UnknownTestName`] when the test was not seeded.
    pub fn test_ref(&self, name: &str) -> Result<TestRef, WorkspaceError> {
        let Some(test) = self.tests_by_name.get(name) else {
            return Err(WorkspaceError::UnknownTestName(name.to_owned()));
        };
        Ok(test.reference)
    }

    /// Simulates an external actor changing a known file between harness steps.
    ///
    /// # Errors
    ///
    /// Returns [`WorkspaceError::UnknownFile`] when the reference was not minted here.
    pub fn external_mutate(
        &mut self,
        file: FileRef,
        content: impl Into<String>,
    ) -> Result<(), WorkspaceError> {
        let Some(current) = self.contents.get_mut(&file) else {
            return Err(WorkspaceError::UnknownFile(file));
        };
        *current = content.into();
        Ok(())
    }

    fn workspace_revision(&self) -> WorkspaceRevision {
        let mut entries = Vec::new();
        for (path, known_file) in &self.files_by_path {
            let Some(content) = self.contents.get(&known_file.reference) else {
                continue;
            };
            entries.push((path.as_str(), content_revision(content.as_bytes())));
        }
        aggregate_revision(&entries)
    }
}

impl Workspace for InMemoryWorkspace {
    fn observe(&mut self) -> Result<WorkspaceObserved, WorkspaceError> {
        let mut files = Vec::new();
        let mut editable_files = Vec::new();
        for file in self.files_by_path.values() {
            let Some(content) = self.contents.get(&file.reference) else {
                continue;
            };
            files.push(ObservedFile::new(
                file.clone(),
                content_revision(content.as_bytes()),
            ));
            editable_files.push(file.reference);
        }
        let mut tests = Vec::new();
        for test in self.tests_by_name.values() {
            tests.push(test.clone());
        }
        Ok(WorkspaceObserved::new(
            self.workspace_id.clone(),
            self.root.clone(),
            self.workspace_revision(),
            files,
            editable_files,
            tests,
        ))
    }

    fn current_revision(&self, file: FileRef) -> Result<Option<Revision>, WorkspaceError> {
        if !self.paths_by_file.contains_key(&file) {
            return Err(WorkspaceError::UnknownFile(file));
        }
        Ok(self
            .contents
            .get(&file)
            .map(|content| content_revision(content.as_bytes())))
    }

    fn read(&self, file: FileRef) -> Result<ReadResult, WorkspaceError> {
        if !self.paths_by_file.contains_key(&file) {
            return Err(WorkspaceError::UnknownFile(file));
        }
        let Some(content) = self.contents.get(&file) else {
            return Err(WorkspaceError::FileUnavailable(file));
        };
        Ok(ReadResult::new(FileSnapshot::new(
            file,
            content_revision(content.as_bytes()),
            content.clone(),
        )))
    }

    fn search(&mut self, query: &str) -> Result<SearchResult, WorkspaceError> {
        let mut matches = Vec::new();
        for known_file in self.files_by_path.values() {
            let Some(content) = self.contents.get(&known_file.reference) else {
                continue;
            };
            let revision = content_revision(content.as_bytes());
            append_matches(
                &mut matches,
                known_file.reference,
                &revision,
                query,
                content,
            );
        }
        Ok(SearchResult {
            query: query.to_owned(),
            matches,
        })
    }

    fn apply_edit(&mut self, edit: Edit) -> Result<EditExecutionResult, WorkspaceError> {
        let current_revision = self.current_revision(edit.file)?;
        if current_revision.as_ref() != Some(&edit.base_revision) {
            return Ok(EditExecutionResult::Stale(StaleRevision {
                file: edit.file,
                expected_revision: edit.base_revision.clone(),
                actual_revision: current_revision,
                workspace_revision: self.workspace_revision(),
            }));
        }
        let Some(content) = self.contents.get_mut(&edit.file) else {
            return Err(WorkspaceError::FileUnavailable(edit.file));
        };
        let Some(reason) = edit_rejection_reason(content, &edit.search) else {
            let previous_revision = edit.base_revision.clone();
            *content = content.replacen(&edit.search, &edit.replacement, 1);
            let new_revision = content_revision(content.as_bytes());
            return Ok(EditExecutionResult::Applied(EditResult {
                file: edit.file,
                previous_revision,
                new_revision,
                workspace_revision: self.workspace_revision(),
            }));
        };
        Ok(EditExecutionResult::Rejected(EditRejected {
            file: edit.file,
            revision: edit.base_revision.clone(),
            reason,
        }))
    }

    fn run_tests(&mut self, tests: &[TestRef]) -> Result<TestRunResult, WorkspaceError> {
        let mut outcomes = Vec::new();
        for test in tests {
            let Some(passed) = self.test_results.get(test) else {
                return Err(WorkspaceError::UnknownTest(*test));
            };
            outcomes.push(TestOutcome {
                test: *test,
                status: if *passed {
                    TestStatus::Passed
                } else {
                    TestStatus::Failed
                },
                detail: String::new(),
            });
        }
        Ok(TestRunResult {
            outcomes,
            workspace_revision: self.workspace_revision(),
        })
    }
}

/// Adapts a real UTF-8 repository while keeping test execution explicit and unfinished.
#[derive(Debug)]
pub struct FilesystemWorkspace {
    root: PathBuf,
    edit_mode: FilesystemEditMode,
    files_by_path: BTreeMap<String, FileRef>,
    paths_by_file: BTreeMap<FileRef, RelativePath>,
    next_file_id: u64,
}

#[derive(Debug)]
enum FilesystemEditMode {
    ExactPaths(BTreeSet<String>),
    AllObservedFiles,
}

impl FilesystemWorkspace {
    /// Creates a filesystem adapter rooted at one existing directory.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid root or noncanonical editable path.
    pub fn new(
        root: impl AsRef<Path>,
        editable_paths: Vec<RelativePath>,
    ) -> Result<Self, WorkspaceError> {
        let mut editable = BTreeSet::new();
        for path in editable_paths {
            validate_relative_path(path.as_str())?;
            editable.insert(path.as_str().to_owned());
        }
        Self::with_edit_mode(root, FilesystemEditMode::ExactPaths(editable))
    }

    /// Creates a filesystem adapter that may edit every observed ordinary file.
    ///
    /// Revision, exact-search, workspace-root, and symlink checks remain active.
    /// This constructor only removes the per-path allow-list used by [`Self::new`].
    ///
    /// # Errors
    ///
    /// Returns an error when the root does not identify an existing directory.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use harness::workspace::FilesystemWorkspace;
    ///
    /// let _workspace = FilesystemWorkspace::new_editable(".").unwrap();
    /// ```
    pub fn new_editable(root: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        Self::with_edit_mode(root, FilesystemEditMode::AllObservedFiles)
    }

    fn with_edit_mode(
        root: impl AsRef<Path>,
        edit_mode: FilesystemEditMode,
    ) -> Result<Self, WorkspaceError> {
        let root = root.as_ref();
        let canonical_root = match fs::canonicalize(root) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(WorkspaceError::InvalidRoot(root.display().to_string()));
            }
            Err(error) => return Err(error.into()),
        };
        if !canonical_root.is_dir() {
            return Err(WorkspaceError::InvalidRoot(root.display().to_string()));
        }
        Ok(Self {
            root: canonical_root,
            edit_mode,
            files_by_path: BTreeMap::new(),
            paths_by_file: BTreeMap::new(),
            next_file_id: 1,
        })
    }

    fn is_editable(&self, path: &RelativePath) -> bool {
        match &self.edit_mode {
            FilesystemEditMode::ExactPaths(paths) => paths.contains(path.as_str()),
            FilesystemEditMode::AllObservedFiles => true,
        }
    }

    fn inventory(&mut self) -> Result<Vec<(KnownFile, Revision)>, WorkspaceError> {
        let mut files = Vec::new();
        collect_utf8_files(&self.root, &self.root, &mut files)?;
        files.sort_by(|left, right| left.0.cmp(&right.0));
        let mut inventory = Vec::new();
        for (path, content) in files {
            let reference = match self.files_by_path.get(&path) {
                Some(reference) => *reference,
                None => {
                    let reference = FileRef::new(FileId::new(self.next_file_id));
                    self.next_file_id += 1;
                    self.files_by_path.insert(path.clone(), reference);
                    self.paths_by_file
                        .insert(reference, RelativePath::new(path.clone()));
                    reference
                }
            };
            inventory.push((
                KnownFile::new(reference, RelativePath::new(path)),
                content_revision(&content),
            ));
        }
        Ok(inventory)
    }

    fn read_bytes(&self, file: FileRef) -> Result<Option<Vec<u8>>, WorkspaceError> {
        let path = self.safe_path(file)?;
        let Some(path) = path else {
            return Ok(None);
        };
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Ok(None);
        }
        match fs::read(path) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn safe_path(&self, file: FileRef) -> Result<Option<PathBuf>, WorkspaceError> {
        let Some(relative_path) = self.paths_by_file.get(&file) else {
            return Err(WorkspaceError::UnknownFile(file));
        };
        let mut current = self.root.clone();
        for component in Path::new(relative_path.as_str()).components() {
            let Component::Normal(component) = component else {
                return Err(WorkspaceError::InvalidRelativePath(
                    relative_path.as_str().to_owned(),
                ));
            };
            current.push(component);
            let metadata = match fs::symlink_metadata(&current) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            if metadata.file_type().is_symlink() {
                return Ok(None);
            }
        }
        Ok(Some(current))
    }

    fn workspace_revision_from_inventory(inventory: &[(KnownFile, Revision)]) -> WorkspaceRevision {
        let mut entries = Vec::new();
        for (file, revision) in inventory {
            entries.push((file.path.as_str(), revision.clone()));
        }
        aggregate_revision(&entries)
    }

    fn stale_revision(
        &mut self,
        edit: &Edit,
        actual_revision: Option<Revision>,
    ) -> Result<EditExecutionResult, WorkspaceError> {
        Ok(EditExecutionResult::Stale(StaleRevision {
            file: edit.file,
            expected_revision: edit.base_revision.clone(),
            actual_revision,
            workspace_revision: self.observe()?.workspace_revision,
        }))
    }
}

impl Workspace for FilesystemWorkspace {
    fn observe(&mut self) -> Result<WorkspaceObserved, WorkspaceError> {
        let inventory = self.inventory()?;
        let mut files = Vec::new();
        let mut editable_files = Vec::new();
        for (file, revision) in &inventory {
            files.push(ObservedFile::new(file.clone(), revision.clone()));
            if self.is_editable(&file.path) {
                editable_files.push(file.reference);
            }
        }
        let workspace_revision = Self::workspace_revision_from_inventory(&inventory);
        Ok(WorkspaceObserved::new(
            WorkspaceId::new(format!("filesystem:{}", self.root.display())),
            self.root.display().to_string(),
            workspace_revision,
            files,
            editable_files,
            Vec::new(),
        ))
    }

    fn current_revision(&self, file: FileRef) -> Result<Option<Revision>, WorkspaceError> {
        Ok(self
            .read_bytes(file)?
            .map(|content| content_revision(&content)))
    }

    fn read(&self, file: FileRef) -> Result<ReadResult, WorkspaceError> {
        let Some(content) = self.read_bytes(file)? else {
            return Err(WorkspaceError::FileUnavailable(file));
        };
        let content =
            String::from_utf8(content).map_err(|_error| WorkspaceError::InvalidUtf8(file))?;
        Ok(ReadResult::new(FileSnapshot::new(
            file,
            content_revision(content.as_bytes()),
            content,
        )))
    }

    fn search(&mut self, query: &str) -> Result<SearchResult, WorkspaceError> {
        let inventory = self.inventory()?;
        let mut matches = Vec::new();
        for (file, _inventory_revision) in inventory {
            let Some(content) = self.read_bytes(file.reference)? else {
                continue;
            };
            let revision = content_revision(&content);
            let content = String::from_utf8(content)
                .map_err(|_error| WorkspaceError::InvalidUtf8(file.reference))?;
            append_matches(&mut matches, file.reference, &revision, query, &content);
        }
        Ok(SearchResult {
            query: query.to_owned(),
            matches,
        })
    }

    fn apply_edit(&mut self, edit: Edit) -> Result<EditExecutionResult, WorkspaceError> {
        let Some(path) = self.paths_by_file.get(&edit.file) else {
            return Err(WorkspaceError::UnknownFile(edit.file));
        };
        if !self.is_editable(path) {
            return Ok(EditExecutionResult::Rejected(EditRejected {
                file: edit.file,
                revision: edit.base_revision.clone(),
                reason: EditRejectionReason::NotEditable,
            }));
        }
        let Some(content) = self.read_bytes(edit.file)? else {
            return self.stale_revision(&edit, None);
        };
        let current_revision = content_revision(&content);
        if current_revision != edit.base_revision {
            return self.stale_revision(&edit, Some(current_revision));
        }
        let content =
            String::from_utf8(content).map_err(|_error| WorkspaceError::InvalidUtf8(edit.file))?;
        let Some(reason) = edit_rejection_reason(&content, &edit.search) else {
            let rechecked_revision = self.current_revision(edit.file)?;
            if rechecked_revision.as_ref() != Some(&edit.base_revision) {
                return self.stale_revision(&edit, rechecked_revision);
            }
            let updated = content.replacen(&edit.search, &edit.replacement, 1);
            let Some(path) = self.safe_path(edit.file)? else {
                return self.stale_revision(&edit, None);
            };
            fs::write(path, updated.as_bytes())?;
            let new_revision = content_revision(updated.as_bytes());
            return Ok(EditExecutionResult::Applied(EditResult {
                file: edit.file,
                previous_revision: edit.base_revision.clone(),
                new_revision,
                workspace_revision: self.observe()?.workspace_revision,
            }));
        };
        Ok(EditExecutionResult::Rejected(EditRejected {
            file: edit.file,
            revision: edit.base_revision.clone(),
            reason,
        }))
    }

    fn run_tests(&mut self, _tests: &[TestRef]) -> Result<TestRunResult, WorkspaceError> {
        Err(WorkspaceError::Unsupported(
            "FilesystemWorkspace does not implement test discovery or execution",
        ))
    }
}

fn validate_relative_path(path: &str) -> Result<(), WorkspaceError> {
    if path.is_empty()
        || path.contains('\0')
        || path.contains('\\')
        || path.starts_with('/')
        || path.contains("//")
    {
        return Err(WorkspaceError::InvalidRelativePath(path.to_owned()));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(WorkspaceError::InvalidRelativePath(path.to_owned()));
        }
    }
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_component) => {}
            Component::Prefix(_prefix) => {
                return Err(WorkspaceError::InvalidRelativePath(path.to_owned()));
            }
            Component::RootDir | Component::CurDir | Component::ParentDir => {
                return Err(WorkspaceError::InvalidRelativePath(path.to_owned()));
            }
        }
    }
    Ok(())
}

fn collect_utf8_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), WorkspaceError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        entries.push(entry?);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if ignored_directory(&name) {
                continue;
            }
            collect_utf8_files(root, &path, files)?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let content = fs::read(&path)?;
        if std::str::from_utf8(&content).is_err() {
            continue;
        }
        let path = path
            .strip_prefix(root)
            .map_err(|error| WorkspaceError::Io(error.to_string()))?;
        let Some(path) = path.to_str() else {
            continue;
        };
        files.push((path.replace(std::path::MAIN_SEPARATOR, "/"), content));
    }
    Ok(())
}

fn ignored_directory(name: &str) -> bool {
    name == ".git" || name == ".venv" || name == ".pytest_cache" || name == "__pycache__"
}

fn content_revision(content: &[u8]) -> Revision {
    Revision::new(format!("blake3:{}", blake3::hash(content).to_hex()))
}

fn aggregate_revision(entries: &[(&str, Revision)]) -> WorkspaceRevision {
    let mut hasher = blake3::Hasher::new();
    for (path, revision) in entries {
        let path = path.as_bytes();
        hasher.update(&(path.len() as u64).to_be_bytes());
        hasher.update(path);
        hasher.update(revision.as_str().as_bytes());
    }
    WorkspaceRevision::new(format!("blake3:{}", hasher.finalize().to_hex()))
}

fn append_matches(
    matches: &mut Vec<SearchMatch>,
    file: FileRef,
    revision: &Revision,
    query: &str,
    content: &str,
) {
    for (index, line) in content.lines().enumerate() {
        if line.contains(query) {
            matches.push(SearchMatch {
                file,
                revision: revision.clone(),
                line_number: index + 1,
                line: line.to_owned(),
            });
        }
    }
}

fn edit_rejection_reason(content: &str, search: &str) -> Option<EditRejectionReason> {
    if search.is_empty() {
        return Some(EditRejectionReason::EmptySearch);
    }
    let occurrences = count_occurrences(content, search);
    if occurrences == 0 {
        return Some(EditRejectionReason::SearchNotFound);
    }
    if occurrences > 1 {
        return Some(EditRejectionReason::AmbiguousSearch);
    }
    None
}

fn count_occurrences(content: &str, search: &str) -> usize {
    if search.is_empty() || search.len() > content.len() {
        return 0;
    }
    let mut occurrences = 0;
    for candidate in content.as_bytes().windows(search.len()) {
        if candidate == search.as_bytes() {
            occurrences += 1;
        }
    }
    occurrences
}
