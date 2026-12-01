//! The one place an agent's actions happen: a shell.
//!
//! A model's only tool is a command line. [`bash`] runs one in a directory
//! and an environment through a [`CommandRunner`], bounds what it captures,
//! and renders the result object the model reads. A sandbox is a wrapper
//! command the runner prefixes, not a second implementation.

#![warn(missing_docs)]

mod bash;
mod process;

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use bash::{BashLimits, BashTruncation, bash, bash_with_limits};
pub use process::{CommandOutput, CommandRunner, SystemCommandRunner};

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
    bounded_output_with_mode(text, limit, BashTruncation::HeadTail)
}

/// Bounds text according to the selected [`BashTruncation`] policy.
///
/// # Examples
///
/// ```
/// use ansi_executor::{BashTruncation, bounded_output_with_mode};
///
/// assert_eq!(
///     bounded_output_with_mode("012345", 4, BashTruncation::Head),
///     ("0123\n... 2 characters truncated ...".to_owned(), true),
/// );
/// assert_eq!(
///     bounded_output_with_mode("012345", 4, BashTruncation::Tail),
///     ("... 2 characters truncated ...\n2345".to_owned(), true),
/// );
/// ```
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
