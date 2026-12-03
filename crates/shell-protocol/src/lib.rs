//! The line protocol between the host and the shell controller in the VM:
//! one JSON request per line in, one JSON response per line out. Both sides
//! compile against these types, so a field cannot be spelled one way by the
//! host and another by the guest.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The version a `hello` must name and a `ready` announces.
pub const PROTOCOL_VERSION: u32 = 1;

/// One request from the host.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Opens the connection at a protocol version.
    Hello {
        /// The version the host speaks.
        version: u32,
    },
    /// Starts a persistent shell (or direct interactive command) for a session.
    Open {
        /// Pairs the response with this request.
        id: String,
        /// The session incarnation.
        session: String,
        /// Who the shell runs for.
        actor: String,
        /// The directory the shell starts in.
        workspace: String,
        /// Optional command and arguments to run directly in the session PTY
        /// instead of the default persistent Bash.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        command: Vec<String>,
        /// Optional environment variables injected into the session sandbox.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Runs one command in a session's shell.
    Exec {
        /// Pairs the response with this request.
        id: String,
        /// The session incarnation.
        session: String,
        /// The command line.
        command: String,
        /// The deadline; the controller's default when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        /// The shell-ownership generation the host holds.
        #[serde(default)]
        generation: u64,
    },
    /// Drives a person's terminal attached to a session's shell.
    Terminal {
        /// Pairs the response with this request.
        id: String,
        /// The session incarnation.
        session: String,
        /// What the terminal asks.
        action: TerminalAction,
        /// Keystrokes to deliver.
        #[serde(default)]
        data: Vec<u8>,
        /// The terminal's height.
        rows: u16,
        /// The terminal's width.
        columns: u16,
        /// The shell-ownership generation the host holds.
        #[serde(default)]
        generation: u64,
    },
    /// Ends a session's shell.
    Close {
        /// Pairs the response with this request.
        id: String,
        /// The session incarnation.
        session: String,
    },
    /// Kills a session's shell mid-command.
    Abort {
        /// Pairs the response with this request.
        id: String,
        /// The session incarnation.
        session: String,
    },
    /// Stops the controller.
    Shutdown,
}

impl Request {
    /// Sets the id that pairs the response with this request; `hello` and
    /// `shutdown` carry none.
    pub fn set_id(&mut self, value: String) {
        match self {
            Self::Open { id, .. }
            | Self::Exec { id, .. }
            | Self::Terminal { id, .. }
            | Self::Close { id, .. }
            | Self::Abort { id, .. } => *id = value,
            Self::Hello { .. } | Self::Shutdown => {}
        }
    }
}

/// What a terminal frame asks of a session's shell.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalAction {
    /// Hands the shell to the terminal.
    Attach,
    /// Delivers input and collects output.
    Poll,
    /// Hands the shell back.
    Detach,
}

impl TerminalAction {
    /// The action's wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attach => "attach",
            Self::Poll => "poll",
            Self::Detach => "detach",
        }
    }
}

/// What a response reports.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseKind {
    /// The controller accepted `hello`.
    Ready,
    /// A session's shell started.
    Opened,
    /// A command or terminal request finished.
    Result,
    /// A session's shell ended.
    Closed,
    /// A session's shell was killed.
    Aborted,
    /// The request was refused.
    Error,
    /// The controller stopped.
    ShutdownComplete,
}

/// Why a request failed, for the host to act on without reading the message.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum ErrorCode {
    InvalidRequest,
    UnsupportedVersion,
    SessionNotOpen,
    SessionAlreadyOpen,
    SessionClosing,
    ActorUnavailable,
    WorkspaceUnavailable,
    WorkspaceInUse,
    CapacityExceeded,
    SandboxStartFailed,
    /// A command outlived its deadline and the shell was terminated.
    TimedOut,
    Internal,
}

/// The limits a `ready` announces.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[allow(missing_docs)]
pub struct WireLimits {
    pub max_sessions: usize,
    pub max_queued_commands_per_session: usize,
    pub max_request_bytes: usize,
    pub max_output_bytes: usize,
    pub default_timeout_ms: u64,
    pub max_timeout_ms: u64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// One response from the controller.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Response {
    /// What the response reports.
    #[serde(rename = "type")]
    pub kind: ResponseKind,
    /// The request this answers, when it answers one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// The session incarnation, when one is concerned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// A command's exit status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// A command's output.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    /// Why the request failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The failure's classification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    /// The shell was lost; its state is gone.
    #[serde(default, skip_serializing_if = "is_false")]
    pub terminal: bool,
    /// The protocol version, on `ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// The controller's limits, on `ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<WireLimits>,
}

impl Response {
    /// A response of `kind` with nothing else set.
    #[must_use]
    pub const fn new(kind: ResponseKind) -> Self {
        Self {
            kind,
            id: None,
            session: None,
            exit_code: None,
            output: String::new(),
            error: None,
            code: None,
            terminal: false,
            version: None,
            limits: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_keep_their_wire_spelling() {
        let mut request = Request::Terminal {
            id: String::new(),
            session: "s".into(),
            action: TerminalAction::Attach,
            data: vec![3],
            rows: 24,
            columns: 80,
            generation: 2,
        };
        request.set_id("r".into());
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({"type": "terminal", "id": "r", "session": "s", "action": "attach",
                "data": [3], "rows": 24, "columns": 80, "generation": 2})
        );
        let response: Response = serde_json::from_value(serde_json::json!(
            {"type": "result", "id": "r", "terminal": true, "error": "gone", "code": "timed_out"}
        ))
        .unwrap();
        assert_eq!(response.code, Some(ErrorCode::TimedOut));
        assert!(response.terminal);

        let default_open = Request::Open {
            id: "1".into(),
            session: "s".into(),
            actor: "p-1".into(),
            workspace: "alpha".into(),
            command: Vec::new(),
            env: BTreeMap::new(),
        };
        assert_eq!(
            serde_json::to_value(&default_open).unwrap(),
            serde_json::json!({
                "type": "open",
                "id": "1",
                "session": "s",
                "actor": "p-1",
                "workspace": "alpha"
            })
        );
        let direct_open = Request::Open {
            id: "2".into(),
            session: "s".into(),
            actor: "p-1".into(),
            workspace: "alpha".into(),
            command: vec!["claude".into(), "--dangerously-skip-permissions".into()],
            env: BTreeMap::from([(
                "ANTHROPIC_BASE_URL".into(),
                "http://127.0.0.1:4242/anthropic".into(),
            )]),
        };
        let encoded = serde_json::to_value(&direct_open).unwrap();
        assert_eq!(
            encoded["command"],
            serde_json::json!(["claude", "--dangerously-skip-permissions"])
        );
        assert_eq!(
            encoded["env"]["ANTHROPIC_BASE_URL"],
            "http://127.0.0.1:4242/anthropic"
        );
        assert_eq!(
            serde_json::from_value::<Request>(encoded).unwrap(),
            direct_open
        );
    }
}
