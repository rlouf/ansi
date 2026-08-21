//! Implements the local coding tools exposed by the packaged profiles.
//!
//! The executor supports Pi's lowercase four-tool surface and a six-tool
//! Claude Code compatibility surface. Runtime path checks and read-before-write
//! stamps provide authority that must not be delegated to model-authored JSON.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata, Permissions};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use globset::{Glob as CompiledGlob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use tempfile::NamedTempFile;
use wait_timeout::ChildExt;

use crate::capability::{
    CapabilityContract, CapabilityProvider, CapabilitySetupError, SessionContext,
};
use crate::semantic::action::{Action, SearchOutput, WriteTarget};
use crate::semantic::observation::{
    ActionRejected, CommandFinished, EditApplied, FileRead, FileWritten, FilesFound, Observation,
    ObservedFile, RejectionReason, SearchCompleted, SearchMatch, WorkspaceObserved,
};
use crate::semantic::refs::{FileId, FileRef, Revision, WorkspaceRevision};
use crate::world::{World, WorldError};

const DEFAULT_READ_LINES: usize = 2_000;
const MAX_READ_LINES: usize = 10_000;
const MAX_FILE_BYTES: u64 = 16 * 1_024 * 1_024;
const MAX_WRITE_BYTES: usize = 8 * 1_024 * 1_024;
const MAX_GLOB_RESULTS: usize = 100;
const DEFAULT_GREP_RESULTS: usize = 250;
const DEFAULT_BASH_TIMEOUT_MILLIS: u64 = 120_000;
const MAX_BASH_TIMEOUT_MILLIS: u64 = 600_000;
const MAX_BASH_CAPTURE_BYTES: usize = 1_048_576;

#[derive(Debug)]
struct ActionFailure {
    code: RejectionReason,
    message: String,
}

#[derive(Debug)]
struct OperationResult {
    observation: Observation,
}

impl OperationResult {
    fn new(observation: Observation) -> Self {
        Self { observation }
    }
}

impl ActionFailure {
    fn new(code: RejectionReason, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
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
}

/// Executes the packaged profile tools inside one canonical workspace root.
///
/// File mutations require a current full-file digest established by `Read`.
/// `Bash` is intentionally a general shell capability and therefore clears all
/// such stamps after it starts.
#[derive(Debug)]
pub struct FilesystemWorld {
    root: PathBuf,
    root_identity: RootIdentity,
    read_stamps: BTreeMap<PathBuf, blake3::Hash>,
    observed_revisions: BTreeMap<PathBuf, ObservedRevision>,
    file_references: BTreeMap<PathBuf, FileRef>,
    next_file_id: u64,
    revision_reads: usize,
    workspace_epoch: u64,
}

/// Workspace-independent provider of the canonical filesystem/process tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilesystemProvider;

impl FilesystemProvider {
    /// Creates the stateless filesystem-world provider.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Returns the canonical capabilities implemented by its semantic world.
    #[must_use]
    pub fn contracts() -> Vec<CapabilityContract> {
        crate::capability::builtin::contracts()
    }
}

impl CapabilityProvider for FilesystemProvider {
    fn contracts(&self) -> Vec<CapabilityContract> {
        Self::contracts()
    }

    fn start_world(
        &self,
        context: &SessionContext,
    ) -> Result<Option<Box<dyn World>>, CapabilitySetupError> {
        Ok(Some(Box::new(FilesystemWorld::new(
            context.workspace_root(),
        )?)))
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
        Ok(Self {
            root,
            root_identity: RootIdentity::capture(&metadata),
            read_stamps: BTreeMap::new(),
            observed_revisions: BTreeMap::new(),
            file_references: BTreeMap::new(),
            next_file_id: 1,
            revision_reads: 0,
            workspace_epoch: 0,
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
        self.verify_root()?;
        let mut paths = self.walk_files(Path::new(""))?;
        paths.sort();
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.workspace_epoch.to_le_bytes());
        let mut files = Vec::with_capacity(paths.len());
        let mut present = BTreeSet::new();
        for relative in paths {
            let absolute = self.root.join(&relative);
            let metadata =
                fs::metadata(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
            let fingerprint = FileFingerprint {
                length: metadata.len(),
                modified: metadata.modified().ok(),
            };
            let observed = self.observed_revisions.get(&relative).cloned();
            let revision = match observed {
                Some(observed) => {
                    if observed.fingerprint == fingerprint {
                        observed.revision
                    } else {
                        self.read_revision(&absolute)?
                    }
                }
                None => self.read_revision(&absolute)?,
            };
            self.observed_revisions.insert(
                relative.clone(),
                ObservedRevision {
                    fingerprint,
                    revision: revision.clone(),
                },
            );
            present.insert(relative.clone());
            let path_bytes = relative.as_os_str().as_encoded_bytes();
            hasher.update(&(path_bytes.len() as u64).to_le_bytes());
            hasher.update(path_bytes);
            hasher.update(revision.as_str().as_bytes());
            files.push(ObservedFile {
                file: self.file_reference(&relative),
                path: relative,
                revision,
            });
        }
        self.observed_revisions
            .retain(|path, _revision| present.contains(path));
        Ok(WorkspaceObserved {
            files,
            workspace_revision: WorkspaceRevision::new(hasher.finalize().to_hex().to_string()),
        })
    }

    fn workspace_revision(&mut self) -> Result<WorkspaceRevision, ActionFailure> {
        Ok(self.observe_workspace()?.workspace_revision)
    }

    fn read_revision(&mut self, path: &Path) -> Result<Revision, ActionFailure> {
        self.revision_reads = self.revision_reads.saturating_add(1);
        let bytes = fs::read(path).map_err(|error| self.io_failure(path, error))?;
        Ok(Revision::new(blake3::hash(&bytes).to_hex().to_string()))
    }

    fn invalidate_observations(&mut self) {
        self.read_stamps.clear();
        self.observed_revisions.clear();
        self.workspace_epoch = self.workspace_epoch.saturating_add(1);
    }

    fn read(&mut self, arguments: ReadArgs) -> Result<OperationResult, ActionFailure> {
        let relative = self.file_path(&arguments.file_path, false)?;
        let absolute = self.root.join(&relative);
        let metadata = self.file_metadata(&relative)?;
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
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ActionFailure::new(
                RejectionReason::InvalidUtf8,
                format!("{} is not a UTF-8 text file", absolute.display()),
            )
        })?;

        let offset = arguments.offset.unwrap_or(1);
        let limit = arguments.limit.unwrap_or(DEFAULT_READ_LINES);
        if offset == 0 || limit == 0 || limit > MAX_READ_LINES {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                format!(
                    "offset must be at least 1 and limit must be between 1 and {MAX_READ_LINES}"
                ),
            ));
        }

        let revision = blake3::hash(&bytes);
        self.read_stamps.insert(relative.clone(), revision);
        self.observed_revisions.insert(
            relative.clone(),
            ObservedRevision {
                fingerprint: FileFingerprint {
                    length: metadata.len(),
                    modified: metadata.modified().ok(),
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
            contents: content.to_owned(),
        });
        Ok(OperationResult::new(observation))
    }

    fn write(&mut self, arguments: WriteArgs) -> Result<OperationResult, ActionFailure> {
        if arguments.content.len() > MAX_WRITE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("Write accepts at most {MAX_WRITE_BYTES} bytes"),
            ));
        }
        let relative = self.file_path(&arguments.file_path, true)?;
        let absolute = self.root.join(&relative);
        let existing = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(self.io_failure(&absolute, error)),
        };

        let (permissions, expected_revision) = if let Some(metadata) = &existing {
            if metadata.file_type().is_symlink() {
                return Err(self.invalid_symlink(&absolute));
            }
            if !metadata.is_file() {
                return Err(ActionFailure::new(
                    RejectionReason::NotAFile,
                    format!("{} is not an ordinary file", absolute.display()),
                ));
            }
            let Some(expected) = self.read_stamps.get(&relative).copied() else {
                return Err(ActionFailure::new(
                    RejectionReason::MissingSnapshot,
                    format!("read {} before overwriting it", absolute.display()),
                ));
            };
            self.ensure_current_revision(&relative, expected)?;
            (Some(metadata.permissions()), Some(expected))
        } else {
            (None, None)
        };

        self.ensure_parent_directories(&relative)?;
        self.atomic_write(
            &relative,
            arguments.content.as_bytes(),
            permissions,
            existing.is_none(),
            expected_revision,
        )?;
        let revision = blake3::hash(arguments.content.as_bytes());
        self.read_stamps.insert(relative.clone(), revision);
        self.observed_revisions.remove(&relative);
        let file = self.file_reference(&relative);
        let workspace = self.observe_workspace()?;
        let observation = Observation::FileWritten(FileWritten {
            file,
            previous_revision: expected_revision
                .map(|revision| Revision::new(revision.to_hex().to_string())),
            revision: Revision::new(revision.to_hex().to_string()),
            contents: arguments.content,
            workspace_revision: workspace.workspace_revision.clone(),
        });
        Ok(OperationResult::new(observation))
    }

    fn edit_exact(
        &mut self,
        file_path: String,
        edits: Vec<ExactEdit>,
        replace_all: bool,
    ) -> Result<OperationResult, ActionFailure> {
        if edits.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "edits must contain at least one replacement",
            ));
        }
        for edit in &edits {
            if edit.old_text.is_empty() {
                return Err(ActionFailure::new(
                    RejectionReason::InvalidArguments,
                    "edit target cannot be empty",
                ));
            }
            if edit.old_text == edit.new_text {
                return Err(ActionFailure::new(
                    RejectionReason::NoChange,
                    "edit target and replacement are identical",
                ));
            }
        }
        let relative = self.file_path(&file_path, false)?;
        let absolute = self.root.join(&relative);
        let Some(expected) = self.read_stamps.get(&relative).copied() else {
            return Err(ActionFailure::new(
                RejectionReason::MissingSnapshot,
                format!("read {} before editing it", absolute.display()),
            ));
        };
        let metadata = self.file_metadata(&relative)?;
        if metadata.len() > MAX_FILE_BYTES {
            return Err(ActionFailure::new(
                RejectionReason::InputTooLarge,
                format!("{} is too large to edit", absolute.display()),
            ));
        }
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if blake3::hash(&bytes) != expected {
            self.read_stamps.remove(&relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after it was read; read it again",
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
                .match_indices(&edit.old_text)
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
                    end: start + edit.old_text.len(),
                    new_text: edit.new_text.as_str(),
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
        self.read_stamps.insert(relative.clone(), revision);
        self.observed_revisions.remove(&relative);
        let file = self.file_reference(&relative);
        let workspace = self.observe_workspace()?;
        let observation = Observation::EditApplied(EditApplied {
            file,
            previous_revision: Revision::new(expected.to_hex().to_string()),
            revision: Revision::new(revision.to_hex().to_string()),
            contents: replacement,
            workspace_revision: workspace.workspace_revision.clone(),
        });
        Ok(OperationResult::new(observation))
    }

    fn glob(&mut self, arguments: GlobArgs) -> Result<OperationResult, ActionFailure> {
        if arguments.pattern.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let scope = self.scope_path(arguments.path.as_deref(), true)?;
        let metadata = fs::metadata(self.root.join(&scope))
            .map_err(|error| self.io_failure(&self.root.join(&scope), error))?;
        if !metadata.is_dir() {
            return Err(ActionFailure::new(
                RejectionReason::NotADirectory,
                format!("{} is not a directory", self.root.join(&scope).display()),
            ));
        }
        let matcher = compile_glob(&arguments.pattern)?;
        let mut matches = Vec::new();
        for relative in self.walk_files(&scope)? {
            let scoped = relative.strip_prefix(&scope).unwrap_or(&relative);
            if matcher.is_match(&relative) || matcher.is_match(scoped) {
                matches.push(self.root.join(relative));
                if matches.len() > MAX_GLOB_RESULTS {
                    break;
                }
            }
        }
        matches.truncate(MAX_GLOB_RESULTS);
        let matched_files = matches
            .iter()
            .filter_map(|path| path.strip_prefix(&self.root).ok())
            .map(Path::to_path_buf)
            .collect::<Vec<_>>();
        let file_references = matched_files
            .iter()
            .map(|path| self.file_reference(path))
            .collect();
        let workspace_revision = self.workspace_revision()?;
        let observation = Observation::FilesFound(FilesFound {
            pattern: arguments.pattern.clone(),
            files: file_references,
            workspace_revision,
        });
        Ok(OperationResult::new(observation))
    }

    fn grep(&mut self, arguments: GrepArgs) -> Result<OperationResult, ActionFailure> {
        if arguments.pattern.is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let regex = compile_regex(&arguments)?;
        let scope = self.scope_path(arguments.path.as_deref(), true)?;
        let filter = arguments.glob.as_deref().map(compile_glob).transpose()?;
        let files = self.search_files(&scope)?;
        let mode = arguments.output_mode.unwrap_or_default();
        let mut semantic_matches = Vec::new();
        for relative in files {
            if !matches_file_filter(&relative, filter.as_ref(), arguments.file_type.as_deref()) {
                continue;
            }
            let absolute = self.root.join(&relative);
            let Ok(metadata) = fs::metadata(&absolute) else {
                continue;
            };
            if metadata.len() > MAX_FILE_BYTES {
                continue;
            }
            let Ok(bytes) = fs::read(&absolute) else {
                continue;
            };
            let Ok(content) = std::str::from_utf8(&bytes) else {
                continue;
            };
            let lines = content.lines().collect::<Vec<_>>();
            let matching_lines =
                matching_line_indices(&regex, content, &lines, arguments.multiline);
            if matching_lines.is_empty() {
                continue;
            }
            let file = self.file_reference(&relative);
            match mode {
                GrepOutputMode::FilesWithMatches => {
                    semantic_matches.push(SearchMatch {
                        file,
                        line: None,
                        excerpt: String::new(),
                    });
                }
                GrepOutputMode::Count => {
                    semantic_matches.push(SearchMatch {
                        file,
                        line: None,
                        excerpt: matching_lines.len().to_string(),
                    });
                }
                GrepOutputMode::Content => {
                    let context = arguments.context.or(arguments.context_alias);
                    let before = context.or(arguments.before_context).unwrap_or(0);
                    let after = context.or(arguments.after_context).unwrap_or(0);
                    let mut selected = BTreeSet::new();
                    for line in &matching_lines {
                        let start = line.saturating_sub(before);
                        let end = line
                            .saturating_add(after)
                            .min(lines.len().saturating_sub(1));
                        for index in start..=end {
                            selected.insert(index);
                        }
                    }
                    for index in selected {
                        semantic_matches.push(SearchMatch {
                            file,
                            line: arguments
                                .line_numbers
                                .unwrap_or(true)
                                .then(|| u64::try_from(index + 1).ok())
                                .flatten(),
                            excerpt: lines[index].to_owned(),
                        });
                    }
                }
            }
        }

        let offset = arguments.offset.unwrap_or(0).min(semantic_matches.len());
        let requested = arguments.head_limit.unwrap_or(DEFAULT_GREP_RESULTS);
        let end = if requested == 0 {
            semantic_matches.len()
        } else {
            offset.saturating_add(requested).min(semantic_matches.len())
        };
        let truncated = end < semantic_matches.len();
        let semantic_matches = semantic_matches[offset..end].to_vec();
        let workspace_revision = self.workspace_revision()?;
        let observation = Observation::SearchCompleted(SearchCompleted {
            query: arguments.pattern.clone(),
            output: match mode {
                GrepOutputMode::Content => SearchOutput::Content,
                GrepOutputMode::FilesWithMatches => SearchOutput::FilesWithMatches,
                GrepOutputMode::Count => SearchOutput::Count,
            },
            matches: semantic_matches,
            truncated,
            workspace_revision,
        });
        Ok(OperationResult::new(observation))
    }

    fn bash(&mut self, arguments: BashArgs) -> Result<OperationResult, ActionFailure> {
        if arguments.command.trim().is_empty() {
            return Err(ActionFailure::new(
                RejectionReason::InvalidArguments,
                "command cannot be empty",
            ));
        }
        let timeout = arguments.timeout.unwrap_or(DEFAULT_BASH_TIMEOUT_MILLIS);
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
            .arg(&arguments.command)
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
        let child_id = child.id();
        let stdout = child.stdout.take().map(capture_pipe);
        let stderr = child.stderr.take().map(capture_pipe);
        let status = child
            .wait_timeout(Duration::from_millis(timeout))
            .map_err(|error| {
                ActionFailure::new(
                    RejectionReason::Io,
                    format!("waiting for bash failed: {error}"),
                )
            })?;
        let timed_out = status.is_none();
        let status = if let Some(status) = status {
            status
        } else {
            terminate_process_group(child_id, &mut child);
            child.wait().map_err(|error| {
                ActionFailure::new(
                    RejectionReason::Io,
                    format!("reaping timed-out bash failed: {error}"),
                )
            })?
        };
        let stdout = join_capture(stdout)?;
        let stderr = join_capture(stderr)?;
        let duration_millis = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let workspace = self.observe_workspace()?;
        let observation = Observation::CommandFinished(CommandFinished {
            command: arguments.command,
            exit_code: status.code(),
            timed_out,
            duration_millis,
            stdout: String::from_utf8_lossy(&stdout.bytes).into_owned(),
            stdout_truncated: stdout.truncated,
            stderr: String::from_utf8_lossy(&stderr.bytes).into_owned(),
            stderr_truncated: stderr.truncated,
            workspace_revision: workspace.workspace_revision.clone(),
        });
        Ok(OperationResult::new(observation))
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
        self.ensure_no_symlinks(&relative, allow_missing)?;
        Ok(relative)
    }

    fn scope_path(&self, value: Option<&str>, allow_file: bool) -> Result<PathBuf, ActionFailure> {
        let Some(value) = value else {
            self.verify_root()?;
            return Ok(PathBuf::new());
        };
        let relative = self.normalized_relative(value, true)?;
        self.ensure_no_symlinks(&relative, false)?;
        let metadata = fs::metadata(self.root.join(&relative))
            .map_err(|error| self.io_failure(&self.root.join(&relative), error))?;
        if !(metadata.is_dir() || allow_file && metadata.is_file()) {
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

    fn ensure_no_symlinks(
        &self,
        relative: &Path,
        allow_missing: bool,
    ) -> Result<(), ActionFailure> {
        let mut current = self.root.clone();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(self.invalid_symlink(&current));
                }
                Ok(_metadata) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound && allow_missing => {
                    return Ok(());
                }
                Err(error) => return Err(self.io_failure(&current, error)),
            }
        }
        Ok(())
    }

    fn file_metadata(&self, relative: &Path) -> Result<Metadata, ActionFailure> {
        let absolute = self.root.join(relative);
        let metadata =
            fs::metadata(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if !metadata.is_file() {
            return Err(ActionFailure::new(
                RejectionReason::NotAFile,
                format!("{} is not an ordinary file", absolute.display()),
            ));
        }
        Ok(metadata)
    }

    fn ensure_current_revision(
        &mut self,
        relative: &Path,
        expected: blake3::Hash,
    ) -> Result<(), ActionFailure> {
        let absolute = self.root.join(relative);
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if blake3::hash(&bytes) != expected {
            self.read_stamps.remove(relative);
            self.observed_revisions.remove(relative);
            return Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after it was read; read it again",
                    absolute.display()
                ),
            ));
        }
        Ok(())
    }

    fn ensure_parent_directories(&self, relative: &Path) -> Result<(), ActionFailure> {
        let Some(parent) = relative.parent() else {
            return Ok(());
        };
        let mut current = self.root.clone();
        for component in parent.components() {
            let Component::Normal(part) = component else {
                continue;
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(self.invalid_symlink(&current));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(ActionFailure::new(
                        RejectionReason::NotADirectory,
                        format!("{} is not a directory", current.display()),
                    ));
                }
                Ok(_metadata) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&current).map_err(|error| self.io_failure(&current, error))?;
                }
                Err(error) => return Err(self.io_failure(&current, error)),
            }
        }
        Ok(())
    }

    fn atomic_write(
        &mut self,
        relative: &Path,
        content: &[u8],
        permissions: Option<Permissions>,
        create_new: bool,
        expected_revision: Option<blake3::Hash>,
    ) -> Result<(), ActionFailure> {
        self.verify_root()?;
        self.ensure_no_symlinks(relative, create_new)?;
        let absolute = self.root.join(relative);
        let parent = absolute.parent().unwrap_or(&self.root);
        let mut temporary =
            NamedTempFile::new_in(parent).map_err(|error| self.io_failure(parent, error))?;
        temporary
            .write_all(content)
            .and_then(|()| temporary.flush())
            .and_then(|()| temporary.as_file().sync_all())
            .map_err(|error| self.io_failure(&absolute, error))?;
        if let Some(permissions) = permissions {
            temporary
                .as_file()
                .set_permissions(permissions)
                .map_err(|error| self.io_failure(&absolute, error))?;
        }
        if let Some(expected) = expected_revision {
            let current = match fs::read(&absolute) {
                Ok(current) => current,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.read_stamps.remove(relative);
                    self.observed_revisions.remove(relative);
                    return Err(ActionFailure::new(
                        RejectionReason::StaleRevision,
                        format!(
                            "{} disappeared after it was read; read it again",
                            absolute.display()
                        ),
                    ));
                }
                Err(error) => return Err(self.io_failure(&absolute, error)),
            };
            if blake3::hash(&current) != expected {
                self.read_stamps.remove(relative);
                self.observed_revisions.remove(relative);
                return Err(ActionFailure::new(
                    RejectionReason::StaleRevision,
                    format!(
                        "{} changed while preparing the update; read it again",
                        absolute.display()
                    ),
                ));
            }
        }
        let persisted = if create_new {
            temporary.persist_noclobber(&absolute)
        } else {
            temporary.persist(&absolute)
        };
        persisted.map_err(|error| {
            let code = if create_new && error.error.kind() == io::ErrorKind::AlreadyExists {
                RejectionReason::MissingSnapshot
            } else {
                io_error_code(&error.error)
            };
            ActionFailure::new(
                code,
                format!("could not replace {}: {}", absolute.display(), error.error),
            )
        })?;
        Ok(())
    }

    fn walk_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ActionFailure> {
        let absolute_scope = self.root.join(scope);
        let root = self.root.clone();
        let mut builder = WalkBuilder::new(&absolute_scope);
        builder
            .standard_filters(true)
            .hidden(false)
            .follow_links(false)
            .sort_by_file_path(Ord::cmp)
            .filter_entry(move |entry| {
                entry
                    .path()
                    .strip_prefix(&root)
                    .ok()
                    .and_then(|path| path.components().next())
                    .is_none_or(|component| component.as_os_str() != OsStr::new(".git"))
            });
        let mut files = Vec::new();
        for entry in builder.build() {
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(&self.root) else {
                continue;
            };
            files.push(relative.to_path_buf());
        }
        Ok(files)
    }

    fn search_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ActionFailure> {
        let absolute = self.root.join(scope);
        let metadata =
            fs::metadata(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if metadata.is_file() {
            return Ok(vec![scope.to_path_buf()]);
        }
        if !metadata.is_dir() {
            return Err(ActionFailure::new(
                RejectionReason::NotADirectory,
                format!("{} is not searchable", absolute.display()),
            ));
        }
        self.walk_files(scope)
    }

    fn invalid_symlink(&self, path: &Path) -> ActionFailure {
        ActionFailure::new(
            RejectionReason::InvalidPath,
            format!(
                "symbolic links are not allowed in tool paths: {}",
                path.display()
            ),
        )
    }

    fn io_failure(&self, path: &Path, error: io::Error) -> ActionFailure {
        let code = match error.kind() {
            io::ErrorKind::NotFound => RejectionReason::NotFound,
            io::ErrorKind::PermissionDenied => RejectionReason::PermissionDenied,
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

    fn execute(&mut self, action: Action) -> Result<Observation, WorldError> {
        let attempted = action.clone();
        let result = match action {
            Action::Read(read) => self.path_for_reference(read.file).and_then(|path| {
                self.read(ReadArgs {
                    file_path: path,
                    offset: read.offset,
                    limit: read.limit,
                })
            }),
            Action::Write(write) => match write.target {
                WriteTarget::Create { path } => self.write(WriteArgs {
                    file_path: path.to_string_lossy().into_owned(),
                    content: write.content,
                }),
                WriteTarget::Overwrite {
                    file,
                    base_revision,
                } => self.path_for_reference(file).and_then(|path| {
                    self.ensure_supplied_revision(&path, &base_revision)?;
                    self.write(WriteArgs {
                        file_path: path,
                        content: write.content,
                    })
                }),
            },
            Action::Edit(edit) => self.path_for_reference(edit.file).and_then(|path| {
                self.ensure_supplied_revision(&path, &edit.base_revision)?;
                self.edit_exact(
                    path,
                    edit.replacements
                        .into_iter()
                        .map(|replacement| ExactEdit {
                            old_text: replacement.search,
                            new_text: replacement.replacement,
                        })
                        .collect(),
                    edit.replace_all,
                )
            }),
            Action::Glob(glob) => self.glob(GlobArgs {
                pattern: glob.pattern,
                path: glob.path.map(|path| path.to_string_lossy().into_owned()),
            }),
            Action::Search(search) => self.grep(GrepArgs {
                pattern: search.pattern,
                path: search.path.map(|path| path.to_string_lossy().into_owned()),
                glob: search.glob,
                output_mode: Some(match search.output {
                    SearchOutput::Content => GrepOutputMode::Content,
                    SearchOutput::FilesWithMatches => GrepOutputMode::FilesWithMatches,
                    SearchOutput::Count => GrepOutputMode::Count,
                }),
                before_context: Some(search.before),
                after_context: Some(search.after),
                context_alias: None,
                context: None,
                line_numbers: Some(true),
                case_insensitive: search.case_insensitive,
                file_type: search.file_type,
                head_limit: search.head_limit,
                offset: Some(search.offset),
                multiline: search.multiline,
            }),
            Action::Bash(bash) => self.bash(BashArgs {
                command: bash.command,
                timeout: bash.timeout_millis,
                _description: None,
            }),
        };

        match result {
            Ok(operation) => Ok(operation.observation),
            Err(failure) => {
                let current_revision = self.current_revision_for_action(&attempted);
                let workspace_revision = self
                    .observe_workspace()
                    .map_err(|ambient| WorldError::new(ambient.message))?
                    .workspace_revision;
                Ok(Observation::ActionRejected(ActionRejected {
                    action: attempted,
                    reason: failure.code,
                    message: failure.message,
                    current_revision,
                    workspace_revision,
                }))
            }
        }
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

    fn ensure_supplied_revision(
        &mut self,
        path: &str,
        supplied: &Revision,
    ) -> Result<(), ActionFailure> {
        let relative = self.file_path(path, false)?;
        let absolute = self.root.join(&relative);
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        let current = blake3::hash(&bytes).to_hex().to_string();
        if supplied.as_str() == current {
            Ok(())
        } else {
            self.read_stamps.remove(&relative);
            self.observed_revisions.remove(&relative);
            Err(ActionFailure::new(
                RejectionReason::StaleRevision,
                format!(
                    "{} changed after the action was generated",
                    absolute.display()
                ),
            ))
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
        let path = self
            .file_references
            .iter()
            .find_map(|(path, reference)| (*reference == file).then_some(path))?;
        let bytes = fs::read(self.root.join(path)).ok()?;
        Some(Revision::new(blake3::hash(&bytes).to_hex().to_string()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    file_path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    file_path: String,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ExactEdit {
    old_text: String,
    new_text: String,
}

#[derive(Debug)]
struct EditSpan<'a> {
    start: usize,
    end: usize,
    new_text: &'a str,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GrepOutputMode {
    Content,
    #[default]
    FilesWithMatches,
    Count,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    output_mode: Option<GrepOutputMode>,
    #[serde(rename = "-B")]
    before_context: Option<usize>,
    #[serde(rename = "-A")]
    after_context: Option<usize>,
    #[serde(rename = "-C")]
    context_alias: Option<usize>,
    context: Option<usize>,
    #[serde(rename = "-n")]
    line_numbers: Option<bool>,
    #[serde(rename = "-i", default)]
    case_insensitive: bool,
    #[serde(rename = "type")]
    file_type: Option<String>,
    head_limit: Option<usize>,
    offset: Option<usize>,
    #[serde(default)]
    multiline: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArgs {
    command: String,
    timeout: Option<u64>,
    #[serde(rename = "description")]
    _description: Option<String>,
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

fn compile_regex(arguments: &GrepArgs) -> Result<Regex, ActionFailure> {
    RegexBuilder::new(&arguments.pattern)
        .case_insensitive(arguments.case_insensitive)
        .multi_line(true)
        .dot_matches_new_line(arguments.multiline)
        .build()
        .map_err(|error| {
            ActionFailure::new(
                RejectionReason::InvalidRegex,
                format!(
                    "invalid regular expression {:?}: {error}",
                    arguments.pattern
                ),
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

fn matching_line_indices(
    regex: &Regex,
    content: &str,
    lines: &[&str],
    multiline: bool,
) -> Vec<usize> {
    if !multiline {
        return lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| regex.is_match(line).then_some(index))
            .collect();
    }
    regex
        .find_iter(content)
        .map(|matched| {
            content[..matched.start()]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[derive(Debug)]
struct CapturedPipe {
    bytes: Vec<u8>,
    truncated: bool,
}

fn capture_pipe<R>(mut pipe: R) -> thread::JoinHandle<io::Result<CapturedPipe>>
where
    R: io::Read + Send + 'static,
{
    thread::spawn(move || {
        let mut capture = CapturedPipe {
            bytes: Vec::new(),
            truncated: false,
        };
        let mut buffer = [0_u8; 8_192];
        loop {
            let count = pipe.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let remaining = MAX_BASH_CAPTURE_BYTES.saturating_sub(capture.bytes.len());
            if count > remaining {
                capture.truncated = true;
            }
            capture
                .bytes
                .extend_from_slice(&buffer[..count.min(remaining)]);
        }
        Ok(capture)
    })
}

fn join_capture(
    handle: Option<thread::JoinHandle<io::Result<CapturedPipe>>>,
) -> Result<CapturedPipe, ActionFailure> {
    let Some(handle) = handle else {
        return Ok(CapturedPipe {
            bytes: Vec::new(),
            truncated: false,
        });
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

    use super::FilesystemWorld;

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
}
