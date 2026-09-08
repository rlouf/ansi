//! What a plugin shim and the broker say to each other.
//!
//! One connection carries one request and one reply, framed as ipc-v0
//! JSON-RPC lines. The shim sends `ansi.plugin.invoke`; the broker answers
//! with the text to print, the exit status, and at most one file to write.

use std::io::{Read, Write};

use ansi_ipc::{
    ErrorObject, Frame, FrameReader, FrameWriter, Message, Request, RequestId, SuccessResponse,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The method a shim invokes.
pub const INVOKE_METHOD: &str = "ansi.plugin.invoke";

/// The environment variable naming the broker socket.
pub const SOCKET_VARIABLE: &str = "ANSI_PLUGIN_SOCKET";

/// The environment variable carrying the shell's lease token.
pub const TOKEN_VARIABLE: &str = "ANSI_PLUGIN_TOKEN";

/// One plugin command line as the shim received it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvokeRequest {
    /// The lease token from the shell's environment.
    pub token: String,
    /// The program name the shim was run as.
    pub plugin: String,
    /// The arguments after the program name.
    pub argv: Vec<String>,
    /// The shell's working directory, where a file result is written.
    pub cwd: String,
}

/// What the shim prints, writes, and exits with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvokeReply {
    /// The process exit status.
    pub exit_code: i32,
    /// Text for stdout.
    pub stdout: String,
    /// Text for stderr.
    pub stderr: String,
    /// A file to write, relative to the request's working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<ReplyFile>,
}

/// Bytes the shim writes to a path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyFile {
    /// The path as the caller gave it.
    pub path: String,
    /// The content, standard base64.
    pub bytes_base64: String,
}

impl ReplyFile {
    /// Encodes bytes for the wire.
    pub fn new(path: impl Into<String>, bytes: &[u8]) -> Self {
        ReplyFile {
            path: path.into(),
            bytes_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    /// Decodes the content.
    ///
    /// # Errors
    ///
    /// Returns the decoder's message when the content is not base64.
    pub fn bytes(&self) -> Result<Vec<u8>, String> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.bytes_base64)
            .map_err(|error| error.to_string())
    }
}

/// Writes one invoke request as a JSON-RPC line.
///
/// # Errors
///
/// Returns the write error.
pub fn write_request<W: Write>(writer: W, request: &InvokeRequest) -> std::io::Result<()> {
    let params = serde_json::to_value(request).map_err(std::io::Error::other)?;
    let Value::Object(params) = params else {
        return Err(std::io::Error::other("a request serializes to an object"));
    };
    let message = Message::Request(Request::new(RequestId::Unsigned(1), INVOKE_METHOD, params));
    let mut writer = FrameWriter::new(writer);
    writer.write_message(&message)
}

/// Reads one invoke request from a JSON-RPC line.
///
/// # Errors
///
/// Returns an error when the line is not an `ansi.plugin.invoke` request.
pub fn read_request<R: Read>(reader: R) -> std::io::Result<(RequestId, InvokeRequest)> {
    let mut reader = FrameReader::new(reader);
    let Some(frame) = reader.read_frame()? else {
        return Err(std::io::Error::other("the shim closed without a request"));
    };
    let message = match frame {
        Frame::Message(message) => message,
        Frame::Violation(violation) => {
            return Err(std::io::Error::other(format!(
                "framing violation: {}",
                violation.detail
            )));
        }
    };
    let Message::Request(request) = message else {
        return Err(std::io::Error::other("expected a request"));
    };
    if request.method != INVOKE_METHOD {
        return Err(std::io::Error::other(format!(
            "unexpected method {}",
            request.method
        )));
    }
    let params = Value::Object(request.params);
    let invoke: InvokeRequest = serde_json::from_value(params).map_err(std::io::Error::other)?;
    Ok((request.id, invoke))
}

/// Writes one reply.
///
/// # Errors
///
/// Returns the write error.
pub fn write_reply<W: Write>(writer: W, id: RequestId, reply: &InvokeReply) -> std::io::Result<()> {
    let result = serde_json::to_value(reply).map_err(std::io::Error::other)?;
    let message = Message::Success(SuccessResponse::new(id, result));
    let mut writer = FrameWriter::new(writer);
    writer.write_message(&message)
}

/// Writes one protocol-level failure.
///
/// # Errors
///
/// Returns the write error.
pub fn write_failure<W: Write>(
    writer: W,
    id: Option<RequestId>,
    message: &str,
) -> std::io::Result<()> {
    let error = ErrorObject {
        code: -32000,
        message: message.to_owned(),
        data: None,
    };
    let message = Message::Error(ansi_ipc::ErrorResponse::new(id, error));
    let mut writer = FrameWriter::new(writer);
    writer.write_message(&message)
}

/// Reads one reply.
///
/// # Errors
///
/// Returns an error when the broker answered with a failure or closed early.
pub fn read_reply<R: Read>(reader: R) -> std::io::Result<InvokeReply> {
    let mut reader = FrameReader::new(reader);
    let Some(frame) = reader.read_frame()? else {
        return Err(std::io::Error::other("the broker closed without a reply"));
    };
    let message = match frame {
        Frame::Message(message) => message,
        Frame::Violation(violation) => {
            return Err(std::io::Error::other(format!(
                "framing violation: {}",
                violation.detail
            )));
        }
    };
    match message {
        Message::Success(response) => {
            serde_json::from_value(response.result).map_err(std::io::Error::other)
        }
        Message::Error(response) => Err(std::io::Error::other(response.error.message)),
        Message::Request(_) | Message::Notification(_) => {
            Err(std::io::Error::other("expected a reply"))
        }
    }
}
