//! The boundary where an agent's workspace effects happen.
//!
//! An agent decides which tool to call; an [`Executor`] performs the call
//! against one target. [`LocalExecutor`] performs it on the local filesystem
//! and shell. A sandboxed executor is a second implementation of the same
//! trait, which is why the trait exists at all: the agent never touches a
//! filesystem itself.
//!
//! Requests and results are the JSON objects the tools declare to the model,
//! so an executor can be swapped without changing what the model sees.

#![warn(missing_docs)]

mod bash;
mod declarations;
mod edit;
mod files;
mod search;

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ansi_substrate::hash_bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub use declarations::{declarations, ModelPresentation, RetryContract, ToolDeclaration};
pub use search::{CommandOutput, CommandRunner, SystemCommandRunner};

static NEXT_ARTIFACT_ID: AtomicU64 = AtomicU64::new(0);

/// Names a cooperative reason to stop work.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AbortReason {
    /// Stops because the caller cancelled the run.
    Cancelled,
    /// Stops because the caller-defined deadline passed.
    DeadlineExceeded,
}

impl fmt::Display for AbortReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AbortReason::Cancelled => write!(formatter, "cancelled"),
            AbortReason::DeadlineExceeded => write!(formatter, "deadline_exceeded"),
        }
    }
}

/// Supplies cooperative cancellation independently of a runtime framework.
pub trait AbortSignal {
    /// Returns the current stop reason when the run should abort.
    fn reason(&self) -> Option<AbortReason>;
}

/// Reports that a tool could not run to completion.
///
/// Tool-level failures such as a missing file are reported inside the result
/// object so the model can react to them; this error is for the cases where
/// no result exists, such as an abort or a subprocess that cannot start.
///
/// # Examples
///
/// ```
/// let error = ansi_executor::ExecutionError::new("shell cannot start");
/// assert_eq!(error.to_string(), "shell cannot start");
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionError {
    message: String,
}

impl ExecutionError {
    /// Creates an error carrying one message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExecutionError {}

/// What a shell call carries besides its command.
///
/// The host records a shell's own facts, such as a plugin call made from
/// inside it, under `event_id`, and adds to the child's environment the
/// variables that make those calls possible.
///
/// # Examples
///
/// ```
/// let context = ansi_executor::ShellContext::default();
/// assert!(context.event_id.is_none());
/// assert!(context.environment.is_empty());
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellContext {
    /// The journal event that recorded the call, if the caller journals.
    pub event_id: Option<String>,
    /// Variables set in the child's environment, overriding inherited ones.
    pub environment: BTreeMap<String, String>,
    /// Keeps explicit deadlines active while agent jobs wait for input or children.
    pub explicit_timeout: bool,
}

/// Performs workspace tool calls against one target.
///
/// Every method takes the tool's declared parameters and the directory the
/// call is relative to, and returns the tool's declared result object. The
/// search and shell tools also take an abort signal because they run
/// subprocesses that must be interruptible.
pub trait Executor {
    /// Reads a bounded slice of one file.
    fn read(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value>;
    /// Creates or overwrites one file.
    fn write(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value>;
    /// Lists one directory.
    fn list(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value>;
    /// Replaces one unique text span in one file.
    fn edit(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value>;
    /// Applies one multi-file patch.
    fn patch(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value>;
    /// Searches file contents.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError`] when the run aborts or the search process
    /// cannot start.
    fn grep(
        &mut self,
        params: &Map<String, Value>,
        base_directory: &Path,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, ExecutionError>;
    /// Searches code structurally.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError`] when the run aborts or the search process
    /// cannot start.
    fn ast_grep(
        &mut self,
        params: &Map<String, Value>,
        base_directory: &Path,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, ExecutionError>;
    /// Runs one shell command.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError`] when the run aborts or the shell cannot be
    /// started, observed, or stopped.
    fn bash(
        &mut self,
        params: &Map<String, Value>,
        base_directory: &Path,
        context: &ShellContext,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, ExecutionError>;
}

/// Performs tool calls on the local filesystem and shell.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use ansi_executor::{Executor, LocalExecutor};
///
/// let directory = tempfile::tempdir()?;
/// let mut executor = LocalExecutor::default();
/// let params = serde_json::json!({"path": "note.txt", "content": "hello\n"});
/// let result = executor.write(params.as_object().unwrap(), directory.path());
/// assert_eq!(result["ok"], true);
/// assert!(Path::new(directory.path()).join("note.txt").exists());
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct LocalExecutor<C = SystemCommandRunner> {
    commands: C,
}

impl Default for LocalExecutor<SystemCommandRunner> {
    fn default() -> Self {
        LocalExecutor::new(SystemCommandRunner)
    }
}

impl<C> LocalExecutor<C> {
    /// Creates an executor with one explicit subprocess boundary.
    ///
    /// # Examples
    ///
    /// ```
    /// let executor = ansi_executor::LocalExecutor::new(ansi_executor::SystemCommandRunner);
    /// drop(executor);
    /// ```
    pub fn new(commands: C) -> Self {
        LocalExecutor { commands }
    }
}

impl<C> Executor for LocalExecutor<C>
where
    C: CommandRunner,
{
    fn read(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value> {
        files::read(params, base_directory)
    }

    fn write(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value> {
        files::write(params, base_directory)
    }

    fn list(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value> {
        files::list(params, base_directory)
    }

    fn edit(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value> {
        edit::edit(params, base_directory)
    }

    fn patch(&mut self, params: &Map<String, Value>, base_directory: &Path) -> Map<String, Value> {
        edit::patch(params, base_directory)
    }

    fn grep(
        &mut self,
        params: &Map<String, Value>,
        base_directory: &Path,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, ExecutionError> {
        search::grep(params, base_directory, &mut self.commands, abort)
    }

    fn ast_grep(
        &mut self,
        params: &Map<String, Value>,
        base_directory: &Path,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, ExecutionError> {
        search::ast_grep(params, base_directory, &mut self.commands, abort)
    }

    fn bash(
        &mut self,
        params: &Map<String, Value>,
        base_directory: &Path,
        context: &ShellContext,
        abort: &dyn AbortSignal,
    ) -> Result<Map<String, Value>, ExecutionError> {
        bash::bash(params, base_directory, context, &mut self.commands, abort)
    }
}

/// Bounds text by preserving equal head and tail portions.
///
/// # Examples
///
/// ```
/// assert_eq!(
///     ansi_executor::bounded_output("012345", 4),
///     ("01\n... 2 characters truncated ...\n45".to_owned(), true),
/// );
/// ```
pub fn bounded_output(text: &str, limit: usize) -> (String, bool) {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= limit {
        return (text.to_owned(), false);
    }
    let half = limit / 2;
    let head: String = characters[..half].iter().collect();
    let tail_start = characters.len().saturating_sub(half);
    let tail: String = characters[tail_start..].iter().collect();
    let omitted = characters.len() - head.chars().count() - tail.chars().count();
    (
        format!("{head}\n... {omitted} characters truncated ...\n{tail}"),
        true,
    )
}

/// Builds the failed tool result every tool reports the same way.
///
/// # Examples
///
/// ```
/// let result = ansi_executor::error_result("missing-path", "missing path");
/// assert_eq!(result["ok"], false);
/// assert_eq!(result["error"]["code"], "missing-path");
/// ```
pub fn error_result(code: &str, message: impl Into<String>) -> Map<String, Value> {
    object(json!({
        "ok": false,
        "error": {"code": code, "message": message.into()},
    }))
}

fn resolve_path(path: &str, base_directory: &Path) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        base_directory.join(path)
    }
}

fn content_hash(bytes: &[u8]) -> String {
    hash_bytes(bytes).to_string()
}

fn short_tag(hash: &str) -> &str {
    hash.strip_prefix("b3:")
        .and_then(|digest| digest.get(..8))
        .unwrap_or("")
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(value) = value else {
        unreachable!("tool result must be a JSON object")
    };
    value
}

fn string_param(params: &Map<String, Value>, name: &str) -> String {
    params
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn integer_param(params: &Map<String, Value>, name: &str, default: usize) -> usize {
    params
        .get(name)
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(default)
}

fn write_artifact(prefix: &str, content: &str) -> Result<PathBuf, std::io::Error> {
    loop {
        let id = NEXT_ARTIFACT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{id}.patch", std::process::id()));
        let opened = OpenOptions::new().write(true).create_new(true).open(&path);
        match opened {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

fn change_hashes(path: &Path, content: &str) -> Map<String, Value> {
    let mut hashes = Map::new();
    if let Ok(bytes) = fs::read(path) {
        hashes.insert(
            "before_hash".to_owned(),
            Value::String(content_hash(&bytes)),
        );
    }
    hashes.insert(
        "after_hash".to_owned(),
        Value::String(content_hash(content.as_bytes())),
    );
    hashes
}
