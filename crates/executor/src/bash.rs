//! Implements bounded shell execution with process-group deadlines.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    CommandOutput, CommandRunner, bounded_output_with_mode, error_result, object, string_param,
};
use crate::{AbortSignal, ExecutionError, ShellContext};

const DEFAULT_TIMEOUT_SECONDS: f64 = 120.0;
const MAX_TIMEOUT_SECONDS: f64 = 86_400.0;
const MAX_OUTPUT_CHARS: usize = 12_000;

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

/// Runs the `bash` tool with default [`BashLimits`]: one command line with an
/// optional timeout in seconds, returning the result object the model reads.
///
/// Tool-level failures, a missing command, a non-zero exit, or a timeout,
/// are reported inside the result so the model can react.
///
/// # Errors
///
/// Returns [`ExecutionError`] when the run was aborted.
pub fn bash<C: CommandRunner + ?Sized>(
    params: &Map<String, Value>,
    base_directory: &Path,
    context: &ShellContext,
    commands: &mut C,
    abort: &dyn AbortSignal,
) -> Result<Map<String, Value>, ExecutionError> {
    bash_with_limits(
        params,
        base_directory,
        context,
        commands,
        abort,
        &BashLimits::default(),
    )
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
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
            return Err(ExecutionError::new(error.to_string()));
        }
        Err(error) => return Ok(error_result("bash-failed", error.to_string())),
    };
    Ok(render_output(&command, timeout, output, limits))
}

fn timeout_seconds(value: Option<&Value>, default_seconds: f64) -> f64 {
    let default = default_seconds.clamp(1.0, MAX_TIMEOUT_SECONDS);
    let Some(value) = value.and_then(Value::as_f64) else {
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
