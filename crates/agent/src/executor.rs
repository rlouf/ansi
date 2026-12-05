//! The one place an agent's actions happen: a shell.
//!
//! A model's only tool is a command line. [`bash_with_limits`] runs one in a
//! directory and an environment through a [`CommandRunner`], bounds what it
//! captures, and renders the result object the model reads.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

const DEFAULT_TIMEOUT_SECONDS: f64 = 120.0;
const MAX_TIMEOUT_SECONDS: f64 = 86_400.0;
const MAX_OUTPUT_CHARS: usize = 12_000;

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

/// Carries one completed subprocess result without exposing process handles.
pub struct CommandOutput {
    /// Carries the process exit status or `-1` when no code was available.
    pub status: i32,
    /// Carries standard output decoded with replacement characters.
    pub stdout: String,
    /// Carries standard error decoded with replacement characters.
    pub stderr: String,
    /// Reports whether the process group exceeded its deadline.
    pub timed_out: bool,
    /// Reports elapsed monotonic time in whole milliseconds.
    pub duration_ms: u64,
}

/// What a shell call carries besides its command.
///
/// The host records a shell's own facts, such as a plugin call made from
/// inside it, under `event_id`, and adds to the child's environment the
/// variables that make those calls possible.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellContext {
    /// The journal event that recorded the call, if the caller journals.
    pub event_id: Option<String>,
    /// Variables set in the child's environment, overriding inherited ones.
    pub environment: BTreeMap<String, String>,
}

/// Runs shells behind one testable boundary.
pub trait CommandRunner {
    /// Runs one shell command with a process-group deadline.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] when the shell cannot start, the process cannot be
    /// observed or terminated, or captured output cannot be read.
    fn run_shell(
        &mut self,
        command: &str,
        base_directory: &Path,
        context: &ShellContext,
        timeout: Duration,
        abort: &dyn AbortSignal,
    ) -> io::Result<CommandOutput>;
}

/// Selects how oversized Bash output is truncated before returning to the model.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BashTruncation {
    /// Preserves equal head and tail portions (default).
    #[default]
    HeadTail,
    /// Preserves leading characters.
    Head,
    /// Preserves trailing characters.
    Tail,
}

/// Configurable per-agent bounds for Bash command execution and output capture.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct BashLimits {
    /// Default timeout in seconds when the tool call omits `timeout`.
    pub default_timeout_seconds: f64,
    /// Maximum characters retained per stream (stdout / stderr).
    pub max_output_chars: usize,
    /// Truncation mode applied when a stream exceeds `max_output_chars`.
    pub truncation: BashTruncation,
}

impl Default for BashLimits {
    fn default() -> Self {
        Self {
            default_timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            max_output_chars: MAX_OUTPUT_CHARS,
            truncation: BashTruncation::HeadTail,
        }
    }
}

/// Bounds text by preserving equal head and tail portions.
///
/// # Examples
///
/// ```
/// assert_eq!(
///     ansi_agent::bounded_output("012345", 4),
///     ("01\n... 2 characters truncated ...\n45".to_owned(), true),
/// );
/// ```
pub fn bounded_output(text: &str, limit: usize) -> (String, bool) {
    bounded_output_with_mode(text, limit, BashTruncation::HeadTail)
}

/// Bounds text according to the selected [`BashTruncation`] policy.
pub fn bounded_output_with_mode(text: &str, limit: usize, mode: BashTruncation) -> (String, bool) {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= limit {
        return (text.to_owned(), false);
    }
    match mode {
        BashTruncation::HeadTail => {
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
        BashTruncation::Head => {
            let head: String = characters[..limit].iter().collect();
            let omitted = characters.len() - limit;
            (
                format!("{head}\n... {omitted} characters truncated ..."),
                true,
            )
        }
        BashTruncation::Tail => {
            let tail_start = characters.len().saturating_sub(limit);
            let tail: String = characters[tail_start..].iter().collect();
            let omitted = tail_start;
            (
                format!("... {omitted} characters truncated ...\n{tail}"),
                true,
            )
        }
    }
}

/// Builds the failed tool result every tool reports the same way.
pub fn error_result(code: &str, message: impl Into<String>) -> Map<String, Value> {
    object(json!({
        "ok": false,
        "error": {"code": code, "message": message.into()},
    }))
}

/// Runs the `bash` tool with explicit [`BashLimits`].
///
/// # Errors
///
/// Returns [`ExecutionError`] when the run was aborted.
pub fn bash_with_limits<C: CommandRunner + ?Sized>(
    params: &Map<String, Value>,
    base_directory: &Path,
    context: &ShellContext,
    commands: &mut C,
    abort: &dyn AbortSignal,
    limits: &BashLimits,
) -> Result<Map<String, Value>, ExecutionError> {
    let command = string_param(params, "command");
    if command.trim().is_empty() {
        return Ok(error_result("missing-command", "missing command"));
    }
    let timeout = timeout_seconds(params.get("timeout"), limits.default_timeout_seconds);
    let output = match commands.run_shell(
        &command,
        base_directory,
        context,
        Duration::from_secs_f64(timeout),
        abort,
    ) {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            return Err(ExecutionError::new(error.to_string()));
        }
        Err(error) => return Ok(error_result("bash-failed", error.to_string())),
    };
    Ok(render_output(&command, timeout, output, limits))
}

fn timeout_seconds(value: Option<&Value>, default_seconds: f64) -> f64 {
    let default = if default_seconds.is_finite() {
        default_seconds.clamp(1.0, MAX_TIMEOUT_SECONDS)
    } else {
        DEFAULT_TIMEOUT_SECONDS
    };
    let Some(value) = value.and_then(Value::as_f64).filter(|v| v.is_finite()) else {
        return default;
    };
    value.clamp(1.0, MAX_TIMEOUT_SECONDS)
}

fn render_output(
    command: &str,
    timeout: f64,
    output: CommandOutput,
    limits: &BashLimits,
) -> Map<String, Value> {
    let (stdout, stdout_truncated) =
        bounded_output_with_mode(&output.stdout, limits.max_output_chars, limits.truncation);
    let (stderr, stderr_truncated) =
        bounded_output_with_mode(&output.stderr, limits.max_output_chars, limits.truncation);
    let text = direct_output_text(
        command,
        output.status,
        &stdout,
        &stderr,
        output.timed_out,
        timeout,
    );
    let ok = output.status == 0 && !output.timed_out;
    let mut result = object(json!({
        "ok": ok,
        "content": [{"type": "text", "text": text}],
        "metadata": {
            "command": command,
            "status": output.status,
            "duration_ms": output.duration_ms,
            "timed_out": output.timed_out,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
        },
    }));
    if output.timed_out {
        result.insert(
            "error".to_owned(),
            json!({
                "code": "bash-timeout",
                "message": format!(
                    "command timed out after {}s and was killed",
                    display_seconds(timeout),
                ),
            }),
        );
    } else if !ok {
        result.insert(
            "error".to_owned(),
            json!({
                "code": "bash-failed",
                "message": failure_message(&text, output.status),
            }),
        );
    }
    result
}

fn direct_output_text(
    command: &str,
    status: i32,
    stdout: &str,
    stderr: &str,
    timed_out: bool,
    timeout: f64,
) -> String {
    let mut sections = vec![format!("$ {command}"), format!("exit {status}")];
    if timed_out {
        sections.push(format!("timed out after {}s", display_seconds(timeout)));
    }
    if !stdout.is_empty() {
        sections.push("stdout:".to_owned());
        sections.push(stdout.to_owned());
    }
    if !stderr.is_empty() {
        sections.push("stderr:".to_owned());
        sections.push(stderr.to_owned());
    }
    sections.join("\n")
}

fn failure_message(text: &str, status: i32) -> String {
    let summary = failure_summary(text);
    if !summary.is_empty() {
        return summary;
    }
    let flattened = flatten_text(text);
    if !flattened.is_empty() {
        return flattened;
    }
    format!("exit status {status}")
}

fn failure_summary(text: &str) -> String {
    let markers = [
        "error:",
        "Error:",
        "Exception:",
        "exceptions.",
        "TimeoutError:",
        "Unexpected",
        "No such file",
        "not found",
        "bash:",
    ];
    for line in text.lines().rev() {
        let line = line.trim();
        if line.starts_with("raise ") {
            continue;
        }
        for marker in markers {
            if line.contains(marker) {
                return line.to_owned();
            }
        }
    }
    String::new()
}

fn flatten_text(text: &str) -> String {
    let mut words = Vec::new();
    for word in text.split_whitespace() {
        words.push(word);
    }
    words.join(" ")
}

fn display_seconds(seconds: f64) -> String {
    if seconds.fract() == 0.0 {
        return format!("{seconds:.0}");
    }
    seconds.to_string()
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
