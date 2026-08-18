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
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use globset::{Glob as CompiledGlob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;
use wait_timeout::ChildExt;

use crate::conversation::ToolCall;
use crate::model::ModelToolDefinition;

/// Executes the tools selected for one coding-agent session.
pub trait CodingToolExecutor {
    /// Returns the canonical workspace root used for prompt context.
    fn root(&self) -> &Path;

    /// Executes one already-authorized provider call.
    fn execute(&mut self, call: &ToolCall) -> ToolExecution;
}

/// Contributes named function definitions and their implementation to a harness.
///
/// A provider may own multiple functions so related tools can share state.
pub trait ToolProvider {
    /// Returns every provider-visible function implemented by this provider.
    fn definitions(&self) -> Vec<ModelToolDefinition>;

    /// Executes a call whose name belongs to one of the returned definitions.
    fn execute(&mut self, call: &ToolCall) -> ToolExecution;
}

/// The Claude Code compatibility tool set, in stable display order.
pub const CODING_TOOL_NAMES: [&str; 6] = ["Read", "Write", "Edit", "Glob", "Grep", "Bash"];

/// The default Pi coding tool set, in stable display order.
pub const PI_CODING_TOOL_NAMES: [&str; 4] = ["read", "bash", "edit", "write"];

const DEFAULT_READ_LINES: usize = 2_000;
const MAX_READ_LINES: usize = 10_000;
const MAX_FILE_BYTES: u64 = 16 * 1_024 * 1_024;
const MAX_WRITE_BYTES: usize = 8 * 1_024 * 1_024;
const MAX_READ_OUTPUT_CHARS: usize = 100_000;
const MAX_GLOB_RESULTS: usize = 100;
const DEFAULT_GREP_RESULTS: usize = 250;
const MAX_GREP_OUTPUT_CHARS: usize = 20_000;
const DEFAULT_BASH_TIMEOUT_MILLIS: u64 = 120_000;
const MAX_BASH_TIMEOUT_MILLIS: u64 = 600_000;
const MAX_BASH_CAPTURE_BYTES: usize = 1_048_576;
const MAX_BASH_INLINE_CHARS: usize = 30_000;

/// Classifies a recoverable coding-tool failure with a stable model-facing code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorCode {
    /// The function name is outside the executor's supported surfaces.
    UnknownTool,
    /// The provider arguments do not match the tool schema.
    InvalidArguments,
    /// A valid action used a presentation excluded by the selected profile.
    PresentationMismatch,
    /// A path is empty, escapes the root, or traverses a symbolic link.
    InvalidPath,
    /// The requested path does not exist.
    NotFound,
    /// A file operation targeted something other than an ordinary file.
    NotAFile,
    /// A directory operation targeted something other than a directory.
    NotADirectory,
    /// The operating system denied the requested operation.
    PermissionDenied,
    /// A text tool encountered content that is not UTF-8.
    InvalidUtf8,
    /// A glob expression is invalid.
    InvalidGlob,
    /// A regular expression is invalid.
    InvalidRegex,
    /// An existing file must be read before `Write` may overwrite it.
    MustReadBeforeWrite,
    /// A file must be read before `Edit` may modify it.
    MustReadBeforeEdit,
    /// A file changed after the read that authorized a mutation.
    StaleRevision,
    /// An edit target string was not found.
    EditTargetNotFound,
    /// A single edit target matched more than one span.
    AmbiguousEditTarget,
    /// A requested mutation would not change the file.
    NoChange,
    /// Model input or filesystem content exceeded a configured bound.
    InputTooLarge,
    /// A filesystem operation failed for another reason.
    Io,
    /// A shell process could not be started.
    SpawnFailed,
    /// A shell process exceeded its deadline and was terminated.
    Timeout,
    /// One assistant turn requested more calls than the execution safety bound.
    CallLimit,
}

impl ToolErrorCode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::InvalidArguments => "invalid_arguments",
            Self::PresentationMismatch => "presentation_mismatch",
            Self::InvalidPath => "invalid_path",
            Self::NotFound => "not_found",
            Self::NotAFile => "not_a_file",
            Self::NotADirectory => "not_a_directory",
            Self::PermissionDenied => "permission_denied",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::InvalidGlob => "invalid_glob",
            Self::InvalidRegex => "invalid_regex",
            Self::MustReadBeforeWrite => "must_read_before_write",
            Self::MustReadBeforeEdit => "must_read_before_edit",
            Self::StaleRevision => "stale_revision",
            Self::EditTargetNotFound => "edit_target_not_found",
            Self::AmbiguousEditTarget => "ambiguous_edit_target",
            Self::NoChange => "no_change",
            Self::InputTooLarge => "input_too_large",
            Self::Io => "io",
            Self::SpawnFailed => "spawn_failed",
            Self::Timeout => "timeout",
            Self::CallLimit => "call_limit",
        }
    }
}

/// One bounded model-visible result from a coding tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecution {
    content: String,
    is_error: bool,
    error_code: Option<ToolErrorCode>,
}

impl ToolExecution {
    /// Creates a successful tool result.
    #[must_use]
    pub fn success(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: false,
            error_code: None,
        }
    }

    /// Creates a recoverable result with a stable error code.
    #[must_use]
    pub fn error(code: ToolErrorCode, message: impl AsRef<str>) -> Self {
        Self {
            content: format!("Error [{}]: {}", code.as_str(), message.as_ref()),
            is_error: true,
            error_code: Some(code),
        }
    }

    /// Returns the exact text to append to the conversation.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// Returns whether the model should treat this observation as a tool error.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.is_error
    }

    /// Returns the stable failure category when execution failed.
    #[must_use]
    pub const fn error_code(&self) -> Option<ToolErrorCode> {
        self.error_code
    }

    /// Consumes the result and returns its model-visible content without cloning it.
    #[must_use]
    pub fn into_content(self) -> String {
        self.content
    }
}

#[derive(Debug)]
struct ToolFailure {
    code: ToolErrorCode,
    message: String,
}

impl ToolFailure {
    fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn into_execution(self) -> ToolExecution {
        ToolExecution::error(self.code, self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RootIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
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
pub struct FilesystemCodingTools {
    root: PathBuf,
    root_identity: RootIdentity,
    read_stamps: BTreeMap<PathBuf, blake3::Hash>,
}

impl FilesystemCodingTools {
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
        })
    }

    /// Returns the canonical workspace directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the six provider definitions used by the Claude Code profile.
    #[must_use]
    pub fn definitions() -> Vec<ModelToolDefinition> {
        vec![
            ModelToolDefinition::new(
                "Read",
                "Read a UTF-8 file with line numbers. Read a file before overwriting or editing it.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file_path": {"type": "string"},
                        "offset": {"type": "integer", "minimum": 1},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LINES}
                    },
                    "required": ["file_path"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "Write",
                "Create a file or overwrite a file previously read in this conversation.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file_path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["file_path", "content"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "Edit",
                "Replace an exact string in a file previously read. The search must be unique unless replace_all is true.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "file_path": {"type": "string"},
                        "old_string": {"type": "string", "minLength": 1},
                        "new_string": {"type": "string"},
                        "replace_all": {"type": "boolean", "default": false}
                    },
                    "required": ["file_path", "old_string", "new_string"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "Glob",
                "Find files by glob pattern, returning at most 100 paths. Narrow the pattern when results are truncated.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string"}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "Grep",
                "Find regular-expression matches in UTF-8 files. Supports content, files_with_matches, and count output.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string"},
                        "glob": {"type": "string"},
                        "output_mode": {"type": "string", "enum": ["content", "files_with_matches", "count"], "default": "files_with_matches"},
                        "-B": {"type": "integer", "minimum": 0},
                        "-A": {"type": "integer", "minimum": 0},
                        "-C": {"type": "integer", "minimum": 0},
                        "context": {"type": "integer", "minimum": 0},
                        "-n": {"type": "boolean"},
                        "-i": {"type": "boolean"},
                        "type": {"type": "string"},
                        "head_limit": {"type": "integer", "minimum": 0},
                        "offset": {"type": "integer", "minimum": 0},
                        "multiline": {"type": "boolean"}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "Bash",
                "Run a Bash command in the workspace and return bounded stdout, stderr, and exit status.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "minLength": 1},
                        "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_MILLIS},
                        "description": {"type": "string"}
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }),
            ),
        ]
    }

    /// Returns the four lowercase provider definitions used by the Pi profile.
    #[must_use]
    pub fn pi_definitions() -> Vec<ModelToolDefinition> {
        vec![
            ModelToolDefinition::new(
                "read",
                "Read a UTF-8 file with line numbers. Read a file before overwriting or editing it.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Path to the file to read (relative or absolute)"},
                        "offset": {"type": "integer", "minimum": 1, "description": "Line number to start reading from (1-indexed)"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LINES, "description": "Maximum number of lines to read"}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "bash",
                "Execute a Bash command in the workspace and return bounded stdout, stderr, and exit status.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "minLength": 1, "description": "Bash command to execute"},
                        "timeout": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_BASH_TIMEOUT_MILLIS / 1_000, "description": "Timeout in seconds"}
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "edit",
                "Edit one file with one or more exact, unique, non-overlapping text replacements.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Path to the file to edit (relative or absolute)"},
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "oldText": {"type": "string", "minLength": 1},
                                    "newText": {"type": "string"}
                                },
                                "required": ["oldText", "newText"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["path", "edits"],
                    "additionalProperties": false
                }),
            ),
            ModelToolDefinition::new(
                "write",
                "Create a file or overwrite a file previously read in this conversation.",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Path to the file to write (relative or absolute)"},
                        "content": {"type": "string", "description": "Content to write to the file"}
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
            ),
        ]
    }

    /// Parses and executes one provider call, always returning a correlated-safe result.
    #[must_use]
    pub fn execute(&mut self, call: &ToolCall) -> ToolExecution {
        let result = match call.name() {
            "Read" => self
                .parse::<ReadArgs>(call)
                .and_then(|arguments| self.read(arguments)),
            "Write" => self
                .parse::<WriteArgs>(call)
                .and_then(|arguments| self.write(arguments)),
            "Edit" => self
                .parse::<EditArgs>(call)
                .and_then(|arguments| self.edit(arguments)),
            "Glob" => self
                .parse::<GlobArgs>(call)
                .and_then(|arguments| self.glob(arguments)),
            "Grep" => self
                .parse::<GrepArgs>(call)
                .and_then(|arguments| self.grep(arguments)),
            "Bash" => self
                .parse::<BashArgs>(call)
                .and_then(|arguments| self.bash(arguments)),
            "read" => self.parse::<PiReadArgs>(call).and_then(|arguments| {
                self.read(ReadArgs {
                    file_path: arguments.path,
                    offset: arguments.offset,
                    limit: arguments.limit,
                })
            }),
            "write" => self.parse::<PiWriteArgs>(call).and_then(|arguments| {
                self.write(WriteArgs {
                    file_path: arguments.path,
                    content: arguments.content,
                })
            }),
            "edit" => self
                .parse::<PiEditArgs>(call)
                .and_then(|arguments| self.edit_exact(arguments.path, arguments.edits, false)),
            "bash" => self
                .parse::<PiBashArgs>(call)
                .and_then(|arguments| self.pi_bash(arguments)),
            name => Err(ToolFailure::new(
                ToolErrorCode::UnknownTool,
                format!(
                    "unsupported tool {name}; available tools are {}",
                    CODING_TOOL_NAMES
                        .iter()
                        .chain(PI_CODING_TOOL_NAMES.iter())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        };
        result.unwrap_or_else(ToolFailure::into_execution)
    }

    fn parse<T: DeserializeOwned>(&self, call: &ToolCall) -> Result<T, ToolFailure> {
        serde_json::from_str(call.arguments_json()).map_err(|error| {
            ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                format!("{} arguments are invalid: {error}", call.name()),
            )
        })
    }

    fn read(&mut self, arguments: ReadArgs) -> Result<ToolExecution, ToolFailure> {
        let relative = self.file_path(&arguments.file_path, false)?;
        let absolute = self.root.join(&relative);
        let metadata = self.file_metadata(&relative)?;
        if metadata.len() > MAX_FILE_BYTES {
            return Err(ToolFailure::new(
                ToolErrorCode::InputTooLarge,
                format!(
                    "{} is {} bytes; Read accepts at most {MAX_FILE_BYTES} bytes",
                    absolute.display(),
                    metadata.len()
                ),
            ));
        }
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ToolFailure::new(
                ToolErrorCode::InvalidUtf8,
                format!("{} is not a UTF-8 text file", absolute.display()),
            )
        })?;

        let offset = arguments.offset.unwrap_or(1);
        let limit = arguments.limit.unwrap_or(DEFAULT_READ_LINES);
        if offset == 0 || limit == 0 || limit > MAX_READ_LINES {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                format!(
                    "offset must be at least 1 and limit must be between 1 and {MAX_READ_LINES}"
                ),
            ));
        }

        let lines = content.lines().collect::<Vec<_>>();
        let start = offset.saturating_sub(1).min(lines.len());
        let end = start.saturating_add(limit).min(lines.len());
        let mut rendered = String::new();
        if lines.is_empty() {
            rendered.push_str("(empty file)");
        } else if start == lines.len() {
            rendered.push_str(&format!(
                "Offset {offset} is beyond the end of the file ({} lines).",
                lines.len()
            ));
        } else {
            for (index, line) in lines[start..end].iter().enumerate() {
                rendered.push_str(&format!("{:>6}\t{}\n", start + index + 1, line));
            }
            if end < lines.len() {
                rendered.push_str(&format!(
                    "\n[Showing lines {}-{} of {}. Continue with offset={}].",
                    start + 1,
                    end,
                    lines.len(),
                    end + 1
                ));
            }
        }
        let (rendered, output_truncated) = bound_chars(&rendered, MAX_READ_OUTPUT_CHARS);
        let rendered = if output_truncated {
            format!("{rendered}\n[Output truncated; use a smaller limit or later offset].")
        } else {
            rendered
        };
        self.read_stamps.insert(relative, blake3::hash(&bytes));
        Ok(ToolExecution::success(rendered))
    }

    fn write(&mut self, arguments: WriteArgs) -> Result<ToolExecution, ToolFailure> {
        if arguments.content.len() > MAX_WRITE_BYTES {
            return Err(ToolFailure::new(
                ToolErrorCode::InputTooLarge,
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
                return Err(ToolFailure::new(
                    ToolErrorCode::NotAFile,
                    format!("{} is not an ordinary file", absolute.display()),
                ));
            }
            let Some(expected) = self.read_stamps.get(&relative).copied() else {
                return Err(ToolFailure::new(
                    ToolErrorCode::MustReadBeforeWrite,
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
        self.read_stamps
            .insert(relative, blake3::hash(arguments.content.as_bytes()));
        let verb = if existing.is_some() {
            "overwritten"
        } else {
            "created"
        };
        Ok(ToolExecution::success(format!(
            "File {verb} successfully at: {}",
            absolute.display()
        )))
    }

    fn edit(&mut self, arguments: EditArgs) -> Result<ToolExecution, ToolFailure> {
        self.edit_exact(
            arguments.file_path,
            vec![ExactEdit {
                old_text: arguments.old_string,
                new_text: arguments.new_string,
            }],
            arguments.replace_all,
        )
    }

    fn edit_exact(
        &mut self,
        file_path: String,
        edits: Vec<ExactEdit>,
        replace_all: bool,
    ) -> Result<ToolExecution, ToolFailure> {
        if edits.is_empty() {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                "edits must contain at least one replacement",
            ));
        }
        for edit in &edits {
            if edit.old_text.is_empty() {
                return Err(ToolFailure::new(
                    ToolErrorCode::InvalidArguments,
                    "edit target cannot be empty",
                ));
            }
            if edit.old_text == edit.new_text {
                return Err(ToolFailure::new(
                    ToolErrorCode::NoChange,
                    "edit target and replacement are identical",
                ));
            }
        }
        let relative = self.file_path(&file_path, false)?;
        let absolute = self.root.join(&relative);
        let Some(expected) = self.read_stamps.get(&relative).copied() else {
            return Err(ToolFailure::new(
                ToolErrorCode::MustReadBeforeEdit,
                format!("read {} before editing it", absolute.display()),
            ));
        };
        let metadata = self.file_metadata(&relative)?;
        if metadata.len() > MAX_FILE_BYTES {
            return Err(ToolFailure::new(
                ToolErrorCode::InputTooLarge,
                format!("{} is too large to edit", absolute.display()),
            ));
        }
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if blake3::hash(&bytes) != expected {
            self.read_stamps.remove(&relative);
            return Err(ToolFailure::new(
                ToolErrorCode::StaleRevision,
                format!(
                    "{} changed after it was read; read it again",
                    absolute.display()
                ),
            ));
        }
        let content = std::str::from_utf8(&bytes).map_err(|_error| {
            ToolFailure::new(
                ToolErrorCode::InvalidUtf8,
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
                return Err(ToolFailure::new(
                    ToolErrorCode::EditTargetNotFound,
                    "edit target was not found in the file",
                ));
            }
            if matches.len() > 1 && !replace_all {
                return Err(ToolFailure::new(
                    ToolErrorCode::AmbiguousEditTarget,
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
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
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
            return Err(ToolFailure::new(
                ToolErrorCode::InputTooLarge,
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
        self.read_stamps
            .insert(relative, blake3::hash(replacement.as_bytes()));
        let replacements = spans.len();
        Ok(ToolExecution::success(format!(
            "Updated {} ({replacements} replacement{}).",
            absolute.display(),
            if replacements == 1 { "" } else { "s" }
        )))
    }

    fn pi_bash(&mut self, arguments: PiBashArgs) -> Result<ToolExecution, ToolFailure> {
        let timeout = arguments
            .timeout
            .map(|seconds| {
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err(ToolFailure::new(
                        ToolErrorCode::InvalidArguments,
                        "timeout must be a positive finite number of seconds",
                    ));
                }
                let millis = seconds * 1_000.0;
                if millis > MAX_BASH_TIMEOUT_MILLIS as f64 {
                    return Err(ToolFailure::new(
                        ToolErrorCode::InvalidArguments,
                        format!(
                            "timeout must not exceed {} seconds",
                            MAX_BASH_TIMEOUT_MILLIS / 1_000
                        ),
                    ));
                }
                Ok(millis.ceil() as u64)
            })
            .transpose()?;
        self.bash(BashArgs {
            command: arguments.command,
            timeout,
            _description: None,
        })
    }

    fn glob(&self, arguments: GlobArgs) -> Result<ToolExecution, ToolFailure> {
        if arguments.pattern.is_empty() {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let scope = self.scope_path(arguments.path.as_deref(), true)?;
        let metadata = fs::metadata(self.root.join(&scope))
            .map_err(|error| self.io_failure(&self.root.join(&scope), error))?;
        if !metadata.is_dir() {
            return Err(ToolFailure::new(
                ToolErrorCode::NotADirectory,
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
        let truncated = matches.len() > MAX_GLOB_RESULTS;
        matches.truncate(MAX_GLOB_RESULTS);
        if matches.is_empty() {
            return Ok(ToolExecution::success("No files found."));
        }
        let mut output = matches
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        if truncated {
            output.push_str("\n[Results truncated at 100 paths. Narrow pattern or path].");
        }
        Ok(ToolExecution::success(output))
    }

    fn grep(&self, arguments: GrepArgs) -> Result<ToolExecution, ToolFailure> {
        if arguments.pattern.is_empty() {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                "pattern cannot be empty",
            ));
        }
        let regex = compile_regex(&arguments)?;
        let scope = self.scope_path(arguments.path.as_deref(), true)?;
        let filter = arguments.glob.as_deref().map(compile_glob).transpose()?;
        let files = self.search_files(&scope)?;
        let mode = arguments.output_mode.unwrap_or_default();
        let mut entries = Vec::new();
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
            match mode {
                GrepOutputMode::FilesWithMatches => {
                    entries.push(absolute.display().to_string());
                }
                GrepOutputMode::Count => {
                    entries.push(format!("{}:{}", absolute.display(), matching_lines.len()));
                }
                GrepOutputMode::Content => {
                    let context = arguments.context.or(arguments.context_alias);
                    let before = context.or(arguments.before_context).unwrap_or(0);
                    let after = context.or(arguments.after_context).unwrap_or(0);
                    let matching = matching_lines.iter().copied().collect::<BTreeSet<_>>();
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
                        let separator = if matching.contains(&index) { ':' } else { '-' };
                        if arguments.line_numbers.unwrap_or(true) {
                            entries.push(format!(
                                "{}{}{}{}{}",
                                absolute.display(),
                                separator,
                                index + 1,
                                separator,
                                lines[index]
                            ));
                        } else {
                            entries.push(format!(
                                "{}{}{}",
                                absolute.display(),
                                separator,
                                lines[index]
                            ));
                        }
                    }
                }
            }
        }

        if entries.is_empty() {
            return Ok(ToolExecution::success("No matches found."));
        }
        let offset = arguments.offset.unwrap_or(0).min(entries.len());
        let requested = arguments.head_limit.unwrap_or(DEFAULT_GREP_RESULTS);
        let end = if requested == 0 {
            entries.len()
        } else {
            offset.saturating_add(requested).min(entries.len())
        };
        let has_more_entries = end < entries.len();
        let joined = entries[offset..end].join("\n");
        let (mut output, char_truncated) = bound_chars(&joined, MAX_GREP_OUTPUT_CHARS);
        if has_more_entries || char_truncated {
            output.push_str(&format!(
                "\n[Results truncated. Continue with offset={} or narrow the search].",
                end
            ));
        }
        Ok(ToolExecution::success(output))
    }

    fn bash(&mut self, arguments: BashArgs) -> Result<ToolExecution, ToolFailure> {
        if arguments.command.trim().is_empty() {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                "command cannot be empty",
            ));
        }
        let timeout = arguments.timeout.unwrap_or(DEFAULT_BASH_TIMEOUT_MILLIS);
        if timeout == 0 || timeout > MAX_BASH_TIMEOUT_MILLIS {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidArguments,
                format!("timeout must be between 1 and {MAX_BASH_TIMEOUT_MILLIS} milliseconds"),
            ));
        }
        self.verify_root()?;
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
        let started = Instant::now();
        let mut child = command.spawn().map_err(|error| {
            ToolFailure::new(
                ToolErrorCode::SpawnFailed,
                format!("could not start bash: {error}"),
            )
        })?;
        self.read_stamps.clear();
        let child_id = child.id();
        let stdout = child.stdout.take().map(capture_pipe);
        let stderr = child.stderr.take().map(capture_pipe);
        let status = child
            .wait_timeout(Duration::from_millis(timeout))
            .map_err(|error| {
                ToolFailure::new(
                    ToolErrorCode::Io,
                    format!("waiting for bash failed: {error}"),
                )
            })?;
        let timed_out = status.is_none();
        let status = if let Some(status) = status {
            status
        } else {
            terminate_process_group(child_id, &mut child);
            child.wait().map_err(|error| {
                ToolFailure::new(
                    ToolErrorCode::Io,
                    format!("reaping timed-out bash failed: {error}"),
                )
            })?
        };
        let stdout = join_capture(stdout)?;
        let stderr = join_capture(stderr)?;
        let duration = started.elapsed();
        let rendered = render_bash_result(&stdout, &stderr, status, duration, timed_out);
        if timed_out {
            return Err(ToolFailure::new(ToolErrorCode::Timeout, rendered));
        }
        Ok(ToolExecution::success(rendered))
    }

    fn verify_root(&self) -> Result<(), ToolFailure> {
        let current =
            fs::canonicalize(&self.root).map_err(|error| self.io_failure(&self.root, error))?;
        let metadata = fs::metadata(&current).map_err(|error| self.io_failure(&current, error))?;
        if current != self.root
            || !metadata.is_dir()
            || RootIdentity::capture(&metadata) != self.root_identity
        {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidPath,
                "workspace root changed after the tool session started",
            ));
        }
        Ok(())
    }

    fn file_path(&self, value: &str, allow_missing: bool) -> Result<PathBuf, ToolFailure> {
        let relative = self.normalized_relative(value, false)?;
        self.ensure_no_symlinks(&relative, allow_missing)?;
        Ok(relative)
    }

    fn scope_path(&self, value: Option<&str>, allow_file: bool) -> Result<PathBuf, ToolFailure> {
        let Some(value) = value else {
            self.verify_root()?;
            return Ok(PathBuf::new());
        };
        let relative = self.normalized_relative(value, true)?;
        self.ensure_no_symlinks(&relative, false)?;
        let metadata = fs::metadata(self.root.join(&relative))
            .map_err(|error| self.io_failure(&self.root.join(&relative), error))?;
        if !(metadata.is_dir() || allow_file && metadata.is_file()) {
            return Err(ToolFailure::new(
                ToolErrorCode::NotADirectory,
                format!(
                    "{} is not a searchable path",
                    self.root.join(&relative).display()
                ),
            ));
        }
        Ok(relative)
    }

    fn normalized_relative(&self, value: &str, allow_root: bool) -> Result<PathBuf, ToolFailure> {
        self.verify_root()?;
        if value.contains('\0') || value.trim().is_empty() {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidPath,
                "path cannot be empty or contain NUL",
            ));
        }
        let supplied = Path::new(value);
        let candidate = if supplied.is_absolute() {
            supplied.strip_prefix(&self.root).map_err(|_error| {
                ToolFailure::new(
                    ToolErrorCode::InvalidPath,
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
                    return Err(ToolFailure::new(
                        ToolErrorCode::InvalidPath,
                        format!("path traversal is not allowed: {value}"),
                    ));
                }
            }
        }
        if relative.as_os_str().is_empty() && !allow_root {
            return Err(ToolFailure::new(
                ToolErrorCode::InvalidPath,
                "file path must name a path below the workspace root",
            ));
        }
        Ok(relative)
    }

    fn ensure_no_symlinks(&self, relative: &Path, allow_missing: bool) -> Result<(), ToolFailure> {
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

    fn file_metadata(&self, relative: &Path) -> Result<Metadata, ToolFailure> {
        let absolute = self.root.join(relative);
        let metadata =
            fs::metadata(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if !metadata.is_file() {
            return Err(ToolFailure::new(
                ToolErrorCode::NotAFile,
                format!("{} is not an ordinary file", absolute.display()),
            ));
        }
        Ok(metadata)
    }

    fn ensure_current_revision(
        &mut self,
        relative: &Path,
        expected: blake3::Hash,
    ) -> Result<(), ToolFailure> {
        let absolute = self.root.join(relative);
        let bytes = fs::read(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if blake3::hash(&bytes) != expected {
            self.read_stamps.remove(relative);
            return Err(ToolFailure::new(
                ToolErrorCode::StaleRevision,
                format!(
                    "{} changed after it was read; read it again",
                    absolute.display()
                ),
            ));
        }
        Ok(())
    }

    fn ensure_parent_directories(&self, relative: &Path) -> Result<(), ToolFailure> {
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
                    return Err(ToolFailure::new(
                        ToolErrorCode::NotADirectory,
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
    ) -> Result<(), ToolFailure> {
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
                    return Err(ToolFailure::new(
                        ToolErrorCode::StaleRevision,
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
                return Err(ToolFailure::new(
                    ToolErrorCode::StaleRevision,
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
                ToolErrorCode::MustReadBeforeWrite
            } else {
                io_error_code(&error.error)
            };
            ToolFailure::new(
                code,
                format!("could not replace {}: {}", absolute.display(), error.error),
            )
        })?;
        Ok(())
    }

    fn walk_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ToolFailure> {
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

    fn search_files(&self, scope: &Path) -> Result<Vec<PathBuf>, ToolFailure> {
        let absolute = self.root.join(scope);
        let metadata =
            fs::metadata(&absolute).map_err(|error| self.io_failure(&absolute, error))?;
        if metadata.is_file() {
            return Ok(vec![scope.to_path_buf()]);
        }
        if !metadata.is_dir() {
            return Err(ToolFailure::new(
                ToolErrorCode::NotADirectory,
                format!("{} is not searchable", absolute.display()),
            ));
        }
        self.walk_files(scope)
    }

    fn invalid_symlink(&self, path: &Path) -> ToolFailure {
        ToolFailure::new(
            ToolErrorCode::InvalidPath,
            format!(
                "symbolic links are not allowed in tool paths: {}",
                path.display()
            ),
        )
    }

    fn io_failure(&self, path: &Path, error: io::Error) -> ToolFailure {
        let code = match error.kind() {
            io::ErrorKind::NotFound => ToolErrorCode::NotFound,
            io::ErrorKind::PermissionDenied => ToolErrorCode::PermissionDenied,
            _ => ToolErrorCode::Io,
        };
        ToolFailure::new(code, format!("{}: {error}", path.display()))
    }
}

impl CodingToolExecutor for FilesystemCodingTools {
    fn root(&self) -> &Path {
        self.root()
    }

    fn execute(&mut self, call: &ToolCall) -> ToolExecution {
        Self::execute(self, call)
    }
}

impl ToolProvider for FilesystemCodingTools {
    fn definitions(&self) -> Vec<ModelToolDefinition> {
        let mut definitions = Self::pi_definitions();
        definitions.extend(Self::definitions());
        definitions
    }

    fn execute(&mut self, call: &ToolCall) -> ToolExecution {
        Self::execute(self, call)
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
#[serde(deny_unknown_fields)]
struct EditArgs {
    file_path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PiReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PiWriteArgs {
    path: String,
    content: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PiEditArgs {
    path: String,
    edits: Vec<ExactEdit>,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PiBashArgs {
    command: String,
    timeout: Option<f64>,
}

fn compile_glob(pattern: &str) -> Result<GlobSet, ToolFailure> {
    let compiled = CompiledGlob::new(pattern).map_err(|error| {
        ToolFailure::new(
            ToolErrorCode::InvalidGlob,
            format!("invalid glob pattern {pattern:?}: {error}"),
        )
    })?;
    let mut builder = GlobSetBuilder::new();
    builder.add(compiled);
    builder.build().map_err(|error| {
        ToolFailure::new(
            ToolErrorCode::InvalidGlob,
            format!("could not compile glob pattern {pattern:?}: {error}"),
        )
    })
}

fn compile_regex(arguments: &GrepArgs) -> Result<Regex, ToolFailure> {
    RegexBuilder::new(&arguments.pattern)
        .case_insensitive(arguments.case_insensitive)
        .multi_line(true)
        .dot_matches_new_line(arguments.multiline)
        .build()
        .map_err(|error| {
            ToolFailure::new(
                ToolErrorCode::InvalidRegex,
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
    total_bytes: usize,
}

fn capture_pipe<R>(mut pipe: R) -> thread::JoinHandle<io::Result<CapturedPipe>>
where
    R: io::Read + Send + 'static,
{
    thread::spawn(move || {
        let mut capture = CapturedPipe {
            bytes: Vec::new(),
            total_bytes: 0,
        };
        let mut buffer = [0_u8; 8_192];
        loop {
            let count = pipe.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            capture.total_bytes = capture.total_bytes.saturating_add(count);
            let remaining = MAX_BASH_CAPTURE_BYTES.saturating_sub(capture.bytes.len());
            capture
                .bytes
                .extend_from_slice(&buffer[..count.min(remaining)]);
        }
        Ok(capture)
    })
}

fn join_capture(
    handle: Option<thread::JoinHandle<io::Result<CapturedPipe>>>,
) -> Result<CapturedPipe, ToolFailure> {
    let Some(handle) = handle else {
        return Ok(CapturedPipe {
            bytes: Vec::new(),
            total_bytes: 0,
        });
    };
    handle
        .join()
        .map_err(|_panic| ToolFailure::new(ToolErrorCode::Io, "bash output reader panicked"))?
        .map_err(|error| {
            ToolFailure::new(
                ToolErrorCode::Io,
                format!("reading bash output failed: {error}"),
            )
        })
}

fn render_bash_result(
    stdout: &CapturedPipe,
    stderr: &CapturedPipe,
    status: ExitStatus,
    duration: Duration,
    timed_out: bool,
) -> String {
    let mut rendered = String::new();
    if !stdout.bytes.is_empty() {
        rendered.push_str(&String::from_utf8_lossy(&stdout.bytes));
    }
    if !stderr.bytes.is_empty() {
        if !rendered.is_empty() && !rendered.ends_with('\n') {
            rendered.push('\n');
        }
        rendered.push_str("[stderr]\n");
        rendered.push_str(&String::from_utf8_lossy(&stderr.bytes));
    }
    if !rendered.is_empty() && !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    let code = status
        .code()
        .map_or_else(|| String::from("signal"), |code| code.to_string());
    rendered.push_str(&format!(
        "[exit {code}; {} ms{}]",
        duration.as_millis(),
        if timed_out { "; timed out" } else { "" }
    ));
    if stdout.total_bytes > stdout.bytes.len() || stderr.total_bytes > stderr.bytes.len() {
        rendered.push_str(&format!(
            "\n[Captured output truncated; stdout={} bytes, stderr={} bytes].",
            stdout.total_bytes, stderr.total_bytes
        ));
    }
    let (mut rendered, truncated) = bound_chars(&rendered, MAX_BASH_INLINE_CHARS);
    if truncated {
        rendered.push_str("\n[Inline output truncated].");
    }
    rendered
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

fn bound_chars(value: &str, maximum_chars: usize) -> (String, bool) {
    let mut bounded = String::new();
    let mut characters = value.chars();
    for character in characters.by_ref().take(maximum_chars) {
        bounded.push(character);
    }
    (bounded, characters.next().is_some())
}

fn io_error_code(error: &io::Error) -> ToolErrorCode {
    match error.kind() {
        io::ErrorKind::NotFound => ToolErrorCode::NotFound,
        io::ErrorKind::PermissionDenied => ToolErrorCode::PermissionDenied,
        _ => ToolErrorCode::Io,
    }
}
