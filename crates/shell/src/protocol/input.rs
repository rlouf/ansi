//! Line framing and the opening handshake: requests arrive as bounded
//! newline-delimited lines, and the first must be a `hello` naming a version
//! this guest speaks, so an oversized or foreign stream is refused early.

use std::io;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt},
    sync::mpsc,
};

use super::wire::{
    CommandRequest, CommandResponse, ErrorCode, PROTOCOL_VERSION, ProtocolLimits, Responses,
    send_response,
};

pub(super) enum InputLine {
    Text(String),
    Invalid(String),
}

pub(super) enum Negotiation {
    Accepted { llm_proxy: bool },
    Rejected,
}

pub(super) async fn next_line<R>(input: &mut R, max_bytes: usize) -> io::Result<Option<InputLine>>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() && !oversized {
                return Ok(None);
            }
            break;
        }
        let mut newline = None;
        for (index, byte) in available.iter().enumerate() {
            if *byte == b'\n' {
                newline = Some(index);
                break;
            }
        }
        let content_bytes = match newline {
            Some(index) => index,
            None => available.len(),
        };
        if !oversized {
            let length = line.len().saturating_add(content_bytes);
            if length > max_bytes {
                line.clear();
                oversized = true;
            } else {
                line.extend_from_slice(&available[..content_bytes]);
            }
        }
        let consumed = match newline {
            Some(index) => index + 1,
            None => content_bytes,
        };
        input.consume(consumed);
        if newline.is_some() {
            break;
        }
    }
    if oversized {
        return Ok(Some(InputLine::Invalid(format!(
            "request line exceeds {max_bytes} bytes"
        ))));
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    match String::from_utf8(line) {
        Ok(line) => Ok(Some(InputLine::Text(line))),
        Err(error) => Ok(Some(InputLine::Invalid(format!(
            "request is not UTF-8: {error}"
        )))),
    }
}

pub(super) async fn negotiate<R>(
    input: &mut R,
    limits: ProtocolLimits,
    responses: &mpsc::Sender<CommandResponse>,
) -> io::Result<Negotiation>
where
    R: AsyncBufRead + Unpin,
{
    let line = match next_line(input, limits.max_line_bytes).await? {
        Some(line) => line,
        None => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    "hello must be the first request",
                ),
            )
            .await?;
            return Ok(Negotiation::Rejected);
        }
    };
    let line = match line {
        InputLine::Text(line) => line,
        InputLine::Invalid(error) => {
            send_response(
                responses,
                CommandResponse::request_error(None, None, ErrorCode::InvalidRequest, error),
            )
            .await?;
            return Ok(Negotiation::Rejected);
        }
    };
    let request = match serde_json::from_str::<CommandRequest>(&line) {
        Ok(request) => request,
        Err(error) => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    format!("invalid hello request: {error}"),
                ),
            )
            .await?;
            return Ok(Negotiation::Rejected);
        }
    };
    match request {
        CommandRequest::Hello { version, llm_proxy } if version == PROTOCOL_VERSION => {
            send_response(responses, CommandResponse::ready(limits)).await?;
            Ok(Negotiation::Accepted { llm_proxy })
        }
        CommandRequest::Hello { version, .. } => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::UnsupportedVersion,
                    format!("unsupported protocol version {version}"),
                ),
            )
            .await?;
            Ok(Negotiation::Rejected)
        }
        CommandRequest::Open {
            id: _,
            session: _,
            actor: _,
            workspace: _,
            command: _,
            env: _,
        }
        | CommandRequest::Exec {
            id: _,
            session: _,
            command: _,
            timeout_ms: _,
            generation: _,
        }
        | CommandRequest::Terminal {
            id: _,
            session: _,
            action: _,
            data: _,
            rows: _,
            columns: _,
            generation: _,
        }
        | CommandRequest::Close { id: _, session: _ }
        | CommandRequest::Abort { id: _, session: _ }
        | CommandRequest::Shutdown => {
            send_response(
                responses,
                CommandResponse::request_error(
                    None,
                    None,
                    ErrorCode::InvalidRequest,
                    "hello must be the first request",
                ),
            )
            .await?;
            Ok(Negotiation::Rejected)
        }
    }
}
