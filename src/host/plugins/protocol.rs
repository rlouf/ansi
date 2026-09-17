//! Carries leased filesystem requests and bounded result chunks between
//! a person's shell shim and the host's broker, one JSON line each way.

use std::io::{BufRead, BufReader, Read, Write};

use base64::Engine;
use serde::{Deserialize, Serialize};

/// The longest line the shim and the broker exchange.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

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
    /// A bounded binary chunk from the service filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<ReplyData>,
}

/// Encodes a filesystem response without altering its bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyData {
    /// The content, standard base64.
    pub bytes_base64: String,
}

impl ReplyData {
    /// Encodes bytes for the wire.
    pub fn new(bytes: &[u8]) -> Self {
        ReplyData {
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

/// One line from the broker: the reply, or why there is none.
#[derive(Deserialize, Serialize)]
enum BrokerLine {
    #[serde(rename = "ok")]
    Reply(InvokeReply),
    #[serde(rename = "error")]
    Failure(String),
}

fn write_line<W: Write>(mut writer: W, value: &impl Serialize) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

fn read_line<R: Read>(reader: R) -> std::io::Result<Vec<u8>> {
    let mut reader = BufReader::new(reader.take(MAX_LINE_BYTES as u64 + 1));
    let mut line = Vec::new();
    let count = reader.read_until(b'\n', &mut line)?;
    if count == 0 {
        return Err(std::io::Error::other("the peer closed without a line"));
    }
    if line.len() > MAX_LINE_BYTES {
        return Err(std::io::Error::other("the line exceeds the limit"));
    }
    Ok(line)
}

/// Writes one invoke request as a JSON line.
///
/// # Errors
///
/// Returns the write error.
pub fn write_request<W: Write>(writer: W, request: &InvokeRequest) -> std::io::Result<()> {
    write_line(writer, request)
}

/// Reads one invoke request from a JSON line.
///
/// # Errors
///
/// Returns an error when the line is not an invoke request.
pub fn read_request<R: Read>(reader: R) -> std::io::Result<InvokeRequest> {
    serde_json::from_slice(&read_line(reader)?).map_err(std::io::Error::other)
}

/// Writes one reply.
///
/// # Errors
///
/// Returns the write error.
pub fn write_reply<W: Write>(writer: W, reply: &InvokeReply) -> std::io::Result<()> {
    write_line(writer, &BrokerLine::Reply(reply.clone()))
}

/// Writes one protocol-level failure.
///
/// # Errors
///
/// Returns the write error.
pub fn write_failure<W: Write>(writer: W, message: &str) -> std::io::Result<()> {
    write_line(writer, &BrokerLine::Failure(message.to_owned()))
}

/// Reads one reply.
///
/// # Errors
///
/// Returns an error when the broker answered with a failure or closed early.
pub fn read_reply<R: Read>(reader: R) -> std::io::Result<InvokeReply> {
    let line: BrokerLine =
        serde_json::from_slice(&read_line(reader)?).map_err(std::io::Error::other)?;
    match line {
        BrokerLine::Reply(reply) => Ok(reply),
        BrokerLine::Failure(message) => Err(std::io::Error::other(message)),
    }
}
