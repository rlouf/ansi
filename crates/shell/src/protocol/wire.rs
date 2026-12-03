//! The protocol's wire vocabulary: the JSON requests the host sends, the
//! responses the guest writes back, and the limits both sides agree on, so
//! that the framing never drifts from what the host's client parses.

use crate::shell::{MAX_OUTPUT_BYTES, ShellOutput};
use std::{io, time::Duration};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt, BufWriter},
    sync::mpsc,
};

use super::request::SessionId;

pub(super) const DEFAULT_TIMEOUT_MS: u64 = 300_000;
pub(super) const MAX_TIMEOUT_MS: u64 = 86_400_000;
pub(super) const SESSION_START_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const IDENTIFIER_MAX_BYTES: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct ProtocolLimits {
    pub(super) max_sessions: usize,
    pub(super) session_queue_capacity: usize,
    pub(super) response_queue_capacity: usize,
    pub(super) max_line_bytes: usize,
}

impl Default for ProtocolLimits {
    fn default() -> Self {
        Self {
            max_sessions: 16,
            session_queue_capacity: 4,
            response_queue_capacity: 16,
            max_line_bytes: 256 * 1024,
        }
    }
}

pub(super) use ansi_shell_protocol::{
    ErrorCode, PROTOCOL_VERSION, Request as CommandRequest, Response as CommandResponse,
    ResponseKind, TerminalAction, WireLimits,
};

fn wire_limits(limits: ProtocolLimits) -> WireLimits {
    WireLimits {
        max_sessions: limits.max_sessions,
        max_queued_commands_per_session: limits.session_queue_capacity,
        max_request_bytes: limits.max_line_bytes,
        max_output_bytes: MAX_OUTPUT_BYTES,
        default_timeout_ms: DEFAULT_TIMEOUT_MS,
        max_timeout_ms: MAX_TIMEOUT_MS,
    }
}

/// The responses the controller writes, built from the guest's own types.
pub(super) trait Responses: Sized {
    fn ready(limits: ProtocolLimits) -> Self;
    fn shutdown_complete() -> Self;
    fn success(kind: ResponseKind, id: String, session: &SessionId) -> Self;
    fn execution(id: String, session: &SessionId, output: ShellOutput) -> Self;
    fn request_error(
        id: Option<String>,
        session: Option<String>,
        code: ErrorCode,
        error: impl Into<String>,
    ) -> Self;
    fn execution_error(id: String, session: &SessionId, error: &io::Error) -> Self;
    fn execution_lost(id: String, session: &SessionId, error: impl Into<String>) -> Self;
}

impl Responses for CommandResponse {
    fn ready(limits: ProtocolLimits) -> Self {
        Self {
            kind: ResponseKind::Ready,
            id: None,
            session: None,
            exit_code: None,
            output: String::new(),
            error: None,
            code: None,
            terminal: false,
            version: Some(PROTOCOL_VERSION),
            limits: Some(wire_limits(limits)),
        }
    }

    fn shutdown_complete() -> Self {
        Self {
            kind: ResponseKind::ShutdownComplete,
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

    fn success(kind: ResponseKind, id: String, session: &SessionId) -> Self {
        Self {
            kind,
            id: Some(id),
            session: Some(session.0.clone()),
            exit_code: None,
            output: String::new(),
            error: None,
            code: None,
            terminal: false,
            version: None,
            limits: None,
        }
    }

    fn execution(id: String, session: &SessionId, output: ShellOutput) -> Self {
        let ShellOutput { exit_code, output } = output;
        Self {
            kind: ResponseKind::Result,
            id: Some(id),
            session: Some(session.0.clone()),
            exit_code: Some(exit_code),
            output: String::from_utf8_lossy(&output).into_owned(),
            error: None,
            code: None,
            terminal: false,
            version: None,
            limits: None,
        }
    }

    fn request_error(
        id: Option<String>,
        session: Option<String>,
        code: ErrorCode,
        error: impl Into<String>,
    ) -> Self {
        Self {
            kind: ResponseKind::Error,
            id,
            session,
            exit_code: None,
            output: String::new(),
            error: Some(error.into()),
            code: Some(code),
            terminal: false,
            version: None,
            limits: None,
        }
    }

    /// A result that ends the shell: its error, and `TimedOut` as the code
    /// when a deadline ended it, so the host need not read the message.
    fn execution_error(id: String, session: &SessionId, error: &io::Error) -> Self {
        let code = (error.kind() == io::ErrorKind::TimedOut).then_some(ErrorCode::TimedOut);
        Self {
            code,
            ..Self::execution_lost(id, session, error.to_string())
        }
    }

    fn execution_lost(id: String, session: &SessionId, error: impl Into<String>) -> Self {
        Self {
            kind: ResponseKind::Result,
            id: Some(id),
            session: Some(session.0.clone()),
            exit_code: None,
            output: String::new(),
            error: Some(error.into()),
            code: None,
            terminal: true,
            version: None,
            limits: None,
        }
    }
}

async fn write_response<W>(output: &mut W, response: &CommandResponse) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let response = serde_json::to_vec(response).map_err(io::Error::other)?;
    output.write_all(&response).await?;
    output.write_all(b"\n").await?;
    output.flush().await
}

pub(super) async fn write_responses<W>(
    output: W,
    mut responses: mpsc::Receiver<CommandResponse>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut output = BufWriter::new(output);
    while let Some(response) = responses.recv().await {
        write_response(&mut output, &response).await?;
    }
    Ok(())
}

pub(super) async fn send_response(
    responses: &mpsc::Sender<CommandResponse>,
    response: CommandResponse,
) -> io::Result<()> {
    responses
        .send(response)
        .await
        .map_err(|_error| io::Error::new(io::ErrorKind::BrokenPipe, "response writer closed"))
}
