//! Server-Sent Events (SSE) bridge over the runtime's 9P `journal/stream`.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use ansi_journal::Event;
use ansi_ninep::{Client, Interrupter};
use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use http::{Response, StatusCode};
use http_body_util::BodyExt as _;
use hyper::body::Frame;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::http_util::{ChannelBody, ResponseBody, json_response};

const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

struct InterruptOnDrop(Interrupter);

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        self.0.interrupt();
    }
}

pub(super) async fn serve_sse(
    ninep_socket: PathBuf,
    after: u64,
    type_patterns: Vec<ansi_dispatch::EventPattern>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Response<ResponseBody> {
    let opened = tokio::task::spawn_blocking(move || {
        let mut client = Client::attach(&ninep_socket, "")?;
        let interrupter = client.interrupter()?;
        let fid = client.open_for_reading("journal/stream")?;
        Ok::<_, io::Error>((client, interrupter, fid))
    })
    .await;

    let (mut client, interrupter, fid) = match opened {
        Ok(Ok(parts)) => parts,
        Ok(Err(error)) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"error": error.to_string()}),
            );
        }
        Err(error) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({"error": error.to_string()}),
            );
        }
    };

    let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
    tokio::task::spawn_blocking(move || {
        let mut offset = after;
        let mut pending = Vec::new();
        loop {
            let chunk = match client.read_fid_at(&fid, offset) {
                Ok(chunk) if !chunk.is_empty() => chunk,
                _ => break,
            };
            offset = offset.saturating_add(chunk.len() as u64);
            pending.extend_from_slice(&chunk);
            while let Some(newline) = pending.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = pending.drain(..=newline).collect();
                let Ok(line) = String::from_utf8(line_bytes) else {
                    continue;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if line_tx.blocking_send(trimmed.to_owned()).is_err() {
                    let _ = client.close(fid);
                    return;
                }
            }
        }
        let _ = client.close(fid);
    });

    let (frame_tx, frame_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(64);
    tokio::spawn(async move {
        let _guard = InterruptOnDrop(interrupter);
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                _ = frame_tx.closed() => break,
                item = line_rx.recv() => {
                    let Some(line) = item else {
                        break;
                    };
                    let Ok(event) = serde_json::from_str::<Event>(&line) else {
                        continue;
                    };
                    if !type_patterns.is_empty()
                        && !type_patterns.iter().any(|pattern| pattern.matches(&event))
                    {
                        continue;
                    }
                    let id = event.cursor.unwrap_or(after);
                    let frame = format!("id: {id}\nevent: {}\ndata: {line}\n\n", event.event_type);
                    if frame_tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep(SSE_KEEPALIVE_INTERVAL) => {
                    if frame_tx
                        .send(Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let mut response = Response::new(ChannelBody(frame_rx).boxed());
    *response.status_mut() = StatusCode::OK;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}
