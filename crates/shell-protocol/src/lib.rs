//! The line protocol between the host and the shell controller in the VM:
//! one JSON request per line in, one JSON response per line out. Both sides
//! compile against these types, so a field cannot be spelled one way by the
//! host and another by the guest.

#[cfg(feature = "llm-mux")]
pub mod llm_mux;

use std::collections::BTreeMap;

use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The version a `hello` must name and a `ready` announces.
pub const PROTOCOL_VERSION: u32 = 1;

/// Encodes raw terminal bytes into compact standard base64 for wire transport.
#[must_use]
pub fn encode_bytes(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Decodes wire-encoded terminal bytes, accepting standard base64 or a legacy
/// JSON byte array string.
///
/// # Errors
///
/// Returns an error message when the payload is neither valid base64 nor a
/// JSON array of bytes.
pub fn decode_bytes(encoded: &str) -> Result<Vec<u8>, String> {
    if encoded.is_empty() {
        return Ok(Vec::new());
    }
    let trimmed = encoded.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let inner = inner.trim();
        if inner.is_empty() {
            return Ok(Vec::new());
        }
        return inner
            .split(',')
            .map(|part| {
                part.trim()
                    .parse::<u8>()
                    .map_err(|error| format!("invalid legacy byte array terminal payload: {error}"))
            })
            .collect();
    }
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| format!("invalid base64 terminal payload: {error}"))
}

mod base64_bytes {
    use super::*;
    use serde::de;

    pub(super) fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&encode_bytes(bytes))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BytesVisitor;

        impl<'de> de::Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a base64 string or array of byte values")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                decode_bytes(value).map_err(E::custom)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: de::SeqAccess<'de>,
            {
                let mut bytes = Vec::new();
                while let Some(byte) = seq.next_element::<u8>()? {
                    bytes.push(byte);
                }
                Ok(bytes)
            }
        }

        deserializer.deserialize_any(BytesVisitor)
    }
}

/// One request from the host.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Opens the connection at a protocol version.
    Hello {
        /// The version the host speaks.
        version: u32,
        /// Whether the host has an active LLM reverse-proxy relay attached for
        /// this VM session. When `false`, the guest does not expose an LLM
        /// proxy socket or wrap sandboxes with `--sandbox-llm-proxy`.
        #[serde(default, skip_serializing_if = "is_false")]
        llm_proxy: bool,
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
        /// Paths relative to the workspace that the sandbox mounts read-only,
        /// such as `agents` or `ansi.toml`. A path that does not exist is not
        /// mounted.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        read_only: Vec<String>,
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
        /// Keystrokes to deliver (base64 on the wire).
        #[serde(default, with = "base64_bytes", skip_serializing_if = "Vec::is_empty")]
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

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// One typed response from the controller.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// The controller accepted `hello`.
    Ready {
        /// The negotiated protocol version.
        version: u32,
        /// The controller's announced limits.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limits: Option<WireLimits>,
    },
    /// A session's shell started.
    Opened {
        /// The paired request id.
        id: String,
        /// The session incarnation.
        session: String,
    },
    /// A command or terminal request finished.
    Result {
        /// The paired request id.
        id: String,
        /// The session incarnation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        /// The command's exit status.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// The command's output (UTF-8 for exec, base64 for terminal frames).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        output: String,
        /// Why the command ended abnormally.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Structured failure classification.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<ErrorCode>,
        /// The shell was lost; its state is gone.
        #[serde(default, skip_serializing_if = "is_false")]
        terminal: bool,
    },
    /// A session's shell ended cleanly.
    Closed {
        /// The paired request id.
        id: String,
        /// The session incarnation.
        session: String,
    },
    /// A session's shell was killed.
    Aborted {
        /// The paired request id.
        id: String,
        /// The session incarnation.
        session: String,
    },
    /// The request was refused.
    Error {
        /// The paired request id, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        /// The session incarnation, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        /// Why the request was refused.
        error: String,
        /// Structured error classification.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<ErrorCode>,
    },
    /// The controller stopped.
    ShutdownComplete,
}

impl Response {
    /// Returns the paired request id, when this response answers a request.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Opened { id, .. }
            | Self::Result { id, .. }
            | Self::Closed { id, .. }
            | Self::Aborted { id, .. } => Some(id.as_str()),
            Self::Error { id, .. } => id.as_deref(),
            Self::Ready { .. } | Self::ShutdownComplete => None,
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
                "data": "Aw==", "rows": 24, "columns": 80, "generation": 2})
        );
        // Legacy byte-array terminal frames still deserialize cleanly.
        let legacy: Request = serde_json::from_value(serde_json::json!({
            "type": "terminal", "id": "r", "session": "s", "action": "attach",
            "data": [3], "rows": 24, "columns": 80, "generation": 2
        }))
        .unwrap();
        assert_eq!(legacy, request);

        let hello_no_proxy = Request::Hello {
            version: 1,
            llm_proxy: false,
        };
        assert_eq!(
            serde_json::to_value(&hello_no_proxy).unwrap(),
            serde_json::json!({"type": "hello", "version": 1})
        );
        let hello_with_proxy = Request::Hello {
            version: 1,
            llm_proxy: true,
        };
        assert_eq!(
            serde_json::to_value(&hello_with_proxy).unwrap(),
            serde_json::json!({"type": "hello", "version": 1, "llm_proxy": true})
        );

        let response: Response = serde_json::from_value(serde_json::json!(
            {"type": "result", "id": "r", "terminal": true, "error": "gone", "code": "timed_out"}
        ))
        .unwrap();
        assert_eq!(
            response,
            Response::Result {
                id: "r".into(),
                session: None,
                exit_code: None,
                output: String::new(),
                error: Some("gone".into()),
                code: Some(ErrorCode::TimedOut),
                terminal: true,
            }
        );

        let default_open = Request::Open {
            id: "1".into(),
            session: "s".into(),
            actor: "p-1".into(),
            workspace: "alpha".into(),
            command: Vec::new(),
            env: BTreeMap::new(),
            read_only: Vec::new(),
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
            read_only: vec!["agents".into(), "ansi.toml".into()],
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
            encoded["read_only"],
            serde_json::json!(["agents", "ansi.toml"])
        );
        assert_eq!(
            serde_json::from_value::<Request>(encoded).unwrap(),
            direct_open
        );
    }
}
