//! The stable request, result, and failure types a plugin call crosses.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::command::OutputSpec;
use crate::permission::Permission;

/// Classifies why a plugin call did not produce a result.
///
/// Every code has one exit status so a shell can branch on it, and a
/// snake_case name so a model can read it.
///
/// # Examples
///
/// ```
/// use ansi_plugin::ErrorCode;
///
/// assert_eq!(ErrorCode::ApprovalRequired.name(), "approval_required");
/// assert_ne!(ErrorCode::ApprovalRequired.exit_code(), 0);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The command line did not match the plugin's commands or schema.
    InvalidArguments,
    /// The command exists, but the caller's grants do not cover it.
    PermissionDenied,
    /// The command needs a human to run it.
    ApprovalRequired,
    /// No account is connected for the plugin.
    AuthenticationRequired,
    /// The connected account lacks a scope the command needs.
    AuthorizationScopeRequired,
    /// Several accounts are connected and none was named.
    AccountAmbiguous,
    /// The backend has no such resource.
    NotFound,
    /// The backend refused the call for now.
    RateLimited,
    /// The backend rejected the query text.
    InvalidQuery,
    /// The backend could not be reached or did not answer.
    ConnectorUnavailable,
    /// The manifest names a tool the connected server does not list.
    ToolUnavailable,
    /// The result was cut to fit the output bound.
    OutputTruncated,
}

impl ErrorCode {
    /// Returns the stable snake_case name.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ansi_plugin::ErrorCode::NotFound.name(), "not_found");
    /// ```
    pub fn name(self) -> &'static str {
        match self {
            ErrorCode::InvalidArguments => "invalid_arguments",
            ErrorCode::PermissionDenied => "permission_denied",
            ErrorCode::ApprovalRequired => "approval_required",
            ErrorCode::AuthenticationRequired => "authentication_required",
            ErrorCode::AuthorizationScopeRequired => "authorization_scope_required",
            ErrorCode::AccountAmbiguous => "account_ambiguous",
            ErrorCode::NotFound => "not_found",
            ErrorCode::RateLimited => "rate_limited",
            ErrorCode::InvalidQuery => "invalid_query",
            ErrorCode::ConnectorUnavailable => "connector_unavailable",
            ErrorCode::ToolUnavailable => "tool_unavailable",
            ErrorCode::OutputTruncated => "output_truncated",
        }
    }

    /// Returns the process exit status for the code.
    ///
    /// # Examples
    ///
    /// ```
    /// assert_eq!(ansi_plugin::ErrorCode::InvalidArguments.exit_code(), 2);
    /// ```
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorCode::InvalidArguments => 2,
            ErrorCode::PermissionDenied => 3,
            ErrorCode::ApprovalRequired => 4,
            ErrorCode::AuthenticationRequired => 5,
            ErrorCode::AuthorizationScopeRequired => 6,
            ErrorCode::AccountAmbiguous => 7,
            ErrorCode::NotFound => 8,
            ErrorCode::RateLimited => 9,
            ErrorCode::InvalidQuery => 10,
            ErrorCode::ConnectorUnavailable => 11,
            ErrorCode::ToolUnavailable => 12,
            ErrorCode::OutputTruncated => 13,
        }
    }
}

/// One plugin failure: a stable code and a message for the reader.
///
/// # Examples
///
/// ```
/// use ansi_plugin::{ErrorCode, PluginError};
///
/// let error = PluginError::new(ErrorCode::NotFound, "no thread 18c4");
/// assert_eq!(error.to_string(), "not_found: no thread 18c4");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginError {
    /// The stable classification.
    pub code: ErrorCode,
    /// The message shown to the caller.
    pub message: String,
}

impl PluginError {
    /// Creates an error from a code and a message.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        PluginError {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for PluginError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.name(), self.message)
    }
}

impl std::error::Error for PluginError {}

/// How a result is rendered for the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// The manifest's declared renderer.
    Rendered,
    /// The structured result, pretty-printed.
    Json,
}

/// The backend request a command projects onto.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendCall {
    /// A call to one catalogued tool.
    Tool {
        /// The tool name as the server lists it.
        name: String,
        /// The validated input object.
        input: Value,
    },
    /// One authenticated HTTP request against the account.
    Http {
        /// The HTTP method.
        method: String,
        /// The fully substituted URL.
        url: String,
    },
}

/// A parsed command line ready to be checked and executed.
///
/// The broker checks `permission`, resolves `account`, performs `call`, and
/// hands the result back to [`render`].
///
/// [`render`]: crate::render
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The dotted command name, such as `thread.get`.
    pub command: String,
    /// The command's declared permission class.
    pub permission: Permission,
    /// The account named on the command line, if any.
    pub account: Option<String>,
    /// How the result is rendered.
    pub format: Format,
    /// The backend request.
    pub call: BackendCall,
    /// The declared renderer.
    pub output: OutputSpec,
    /// Where a file result is written, when the command produces one.
    pub output_path: Option<PathBuf>,
}

/// What a command line resolves to before anything is executed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Planned {
    /// A request to execute.
    Call(Box<Plan>),
    /// Help text the caller asked for; nothing to execute.
    Help(String),
}

/// A rendered result: text for stdout and, optionally, bytes for a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rendered {
    /// The text written to stdout.
    pub stdout: String,
    /// A file the caller writes, when the command produces one.
    pub file: Option<RenderedFile>,
}

/// Bytes a command produced for a caller-chosen path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedFile {
    /// The path the caller asked for.
    pub path: PathBuf,
    /// The decoded content.
    pub bytes: Vec<u8>,
}
