//! Multiplexes concurrent Unix-socket connections over a single byte stream.
//!
//! Linux/QEMU exposes the guest LLM-proxy channel as a single `virtserialport`
//! (`/dev/virtio-ports/ansi-llm`), which is one continuous byte stream rather
//! than accept-per-connection vsock. This module frames multiple concurrent
//! client connections over that channel so unmodified HTTP clients inside guest
//! sandboxes can open parallel requests to the host reverse proxy.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc};

const FRAME_OPEN: u8 = 1;
const FRAME_DATA: u8 = 2;
const FRAME_EOF: u8 = 3;
const FRAME_RESET: u8 = 4;

const HEADER_LEN: usize = 9;
const MAX_CHUNK_BYTES: usize = 32 * 1024;
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const STREAM_QUEUE_CAPACITY: usize = 32;
const CHANNEL_QUEUE_CAPACITY: usize = 128;

#[derive(Debug)]
struct Frame {
    kind: u8,
    stream_id: u32,
    payload: Vec<u8>,
}

enum StreamCommand {
    Data(Vec<u8>),
    Eof,
    Reset,
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> io::Result<()> {
    let len = u32::try_from(frame.payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "multiplexed frame too large"))?;
    let mut header = [0_u8; HEADER_LEN];
    header[0] = frame.kind;
    header[1..5].copy_from_slice(&frame.stream_id.to_be_bytes());
    header[5..9].copy_from_slice(&len.to_be_bytes());
    writer.write_all(&header).await?;
    if !frame.payload.is_empty() {
        writer.write_all(&frame.payload).await?;
    }
    writer.flush().await
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Frame>> {
    let mut header = [0_u8; HEADER_LEN];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let kind = header[0];
    let stream_id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    let len = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("multiplexed frame exceeds {MAX_FRAME_BYTES} bytes"),
        ));
    }
    let mut payload = vec![0_u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await?;
    }
    Ok(Some(Frame {
        kind,
        stream_id,
        payload,
    }))
}

type StreamTable = Arc<Mutex<HashMap<u32, mpsc::Sender<StreamCommand>>>>;

fn spawn_local_stream(
    stream_id: u32,
    local: UnixStream,
    out_tx: mpsc::Sender<Frame>,
    streams: StreamTable,
) -> mpsc::Sender<StreamCommand> {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<StreamCommand>(STREAM_QUEUE_CAPACITY);
    let (mut local_read, mut local_write) = local.into_split();

    let writer_streams = Arc::clone(&streams);
    let writer_out = out_tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                StreamCommand::Data(data) => {
                    if local_write.write_all(&data).await.is_err() {
                        let _ = writer_out
                            .send(Frame {
                                kind: FRAME_RESET,
                                stream_id,
                                payload: Vec::new(),
                            })
                            .await;
                        break;
                    }
                }
                StreamCommand::Eof => {
                    let _ = local_write.shutdown().await;
                    break;
                }
                StreamCommand::Reset => {
                    drop(local_write);
                    break;
                }
            }
        }
        writer_streams.lock().await.remove(&stream_id);
    });

    tokio::spawn(async move {
        let mut buf = vec![0_u8; MAX_CHUNK_BYTES];
        loop {
            match local_read.read(&mut buf).await {
                Ok(0) => {
                    let _ = out_tx
                        .send(Frame {
                            kind: FRAME_EOF,
                            stream_id,
                            payload: Vec::new(),
                        })
                        .await;
                    break;
                }
                Ok(n) => {
                    if out_tx
                        .send(Frame {
                            kind: FRAME_DATA,
                            stream_id,
                            payload: buf[..n].to_vec(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => {
                    let _ = out_tx
                        .send(Frame {
                            kind: FRAME_RESET,
                            stream_id,
                            payload: Vec::new(),
                        })
                        .await;
                    break;
                }
            }
        }
    });

    cmd_tx
}

async fn dispatch_incoming(streams: &StreamTable, frame: Frame) {
    let sender = streams.lock().await.get(&frame.stream_id).cloned();
    let Some(sender) = sender else {
        return;
    };
    let command = match frame.kind {
        FRAME_DATA => StreamCommand::Data(frame.payload),
        FRAME_EOF => StreamCommand::Eof,
        FRAME_RESET => StreamCommand::Reset,
        _ => return,
    };
    if sender.send(command).await.is_err() {
        streams.lock().await.remove(&frame.stream_id);
    }
}

/// Host side of the multiplexed LLM proxy channel: reads framed streams from
/// `channel` and opens a fresh connection to `host_proxy_socket` per stream.
///
/// # Errors
///
/// Returns an I/O error if the underlying byte channel fails unexpectedly.
pub async fn serve_host<S>(channel: S, host_proxy_socket: PathBuf) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut chan_read, mut chan_write) = tokio::io::split(channel);
    let (out_tx, mut out_rx) = mpsc::channel::<Frame>(CHANNEL_QUEUE_CAPACITY);
    let streams: StreamTable = Arc::new(Mutex::new(HashMap::new()));

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if write_frame(&mut chan_write, &frame).await.is_err() {
                break;
            }
        }
    });

    let read_result = loop {
        match read_frame(&mut chan_read).await {
            Ok(Some(frame)) => match frame.kind {
                FRAME_OPEN => {
                    let stream_id = frame.stream_id;
                    match UnixStream::connect(&host_proxy_socket).await {
                        Ok(local) => {
                            let tx = spawn_local_stream(
                                stream_id,
                                local,
                                out_tx.clone(),
                                Arc::clone(&streams),
                            );
                            streams.lock().await.insert(stream_id, tx);
                        }
                        Err(_) => {
                            let _ = out_tx
                                .send(Frame {
                                    kind: FRAME_RESET,
                                    stream_id,
                                    payload: Vec::new(),
                                })
                                .await;
                        }
                    }
                }
                FRAME_DATA | FRAME_EOF | FRAME_RESET => {
                    dispatch_incoming(&streams, frame).await;
                }
                _ => {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown multiplexed frame kind {}", frame.kind),
                    ));
                }
            },
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };

    streams.lock().await.clear();
    drop(out_tx);
    let _ = writer_task.await;
    read_result
}

/// Guest side of the multiplexed LLM proxy channel: accepts local Unix socket
/// connections on `listener` and multiplexes them across `channel`.
///
/// # Errors
///
/// Returns an I/O error if the underlying byte channel fails unexpectedly.
pub async fn serve_guest<S>(channel: S, listener: UnixListener) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut chan_read, mut chan_write) = tokio::io::split(channel);
    let (out_tx, mut out_rx) = mpsc::channel::<Frame>(CHANNEL_QUEUE_CAPACITY);
    let streams: StreamTable = Arc::new(Mutex::new(HashMap::new()));
    let next_id = Arc::new(AtomicU32::new(1));

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if write_frame(&mut chan_write, &frame).await.is_err() {
                break;
            }
        }
    });

    let accept_streams = Arc::clone(&streams);
    let accept_out = out_tx.clone();
    let accept_ids = Arc::clone(&next_id);
    let accept_task = tokio::spawn(async move {
        loop {
            let Ok((local, _addr)) = listener.accept().await else {
                break;
            };
            let stream_id = accept_ids.fetch_add(1, Ordering::Relaxed);
            if accept_out
                .send(Frame {
                    kind: FRAME_OPEN,
                    stream_id,
                    payload: Vec::new(),
                })
                .await
                .is_err()
            {
                break;
            }
            let tx = spawn_local_stream(
                stream_id,
                local,
                accept_out.clone(),
                Arc::clone(&accept_streams),
            );
            accept_streams.lock().await.insert(stream_id, tx);
        }
    });

    let read_result = loop {
        match read_frame(&mut chan_read).await {
            Ok(Some(frame)) => match frame.kind {
                FRAME_DATA | FRAME_EOF | FRAME_RESET => {
                    dispatch_incoming(&streams, frame).await;
                }
                _ => {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected host-to-guest frame kind {}", frame.kind),
                    ));
                }
            },
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
        }
    };

    accept_task.abort();
    let _ = accept_task.await;
    streams.lock().await.clear();
    drop(out_tx);
    let _ = writer_task.await;
    read_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn multiplexes_concurrent_streams_over_single_unix_socketpair() {
        let dir = std::env::temp_dir().join(format!("ansi-llm-mux-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let host_proxy_path = dir.join("host-proxy.sock");
        let guest_sock_path = dir.join("guest-llm.sock");

        let host_proxy = UnixListener::bind(&host_proxy_path).unwrap();
        let guest_listener = UnixListener::bind(&guest_sock_path).unwrap();

        // Echo server reversing payload after half-close to verify concurrent streams and EOF.
        let proxy_server = tokio::spawn(async move {
            let mut tasks = Vec::new();
            for _ in 0..3 {
                let (mut conn, _) = host_proxy.accept().await.unwrap();
                tasks.push(tokio::spawn(async move {
                    let mut req = Vec::new();
                    conn.read_to_end(&mut req).await.unwrap();
                    let mut resp = b"reply:".to_vec();
                    resp.extend_from_slice(&req);
                    conn.write_all(&resp).await.unwrap();
                    conn.shutdown().await.unwrap();
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }
        });

        let (host_channel, guest_channel) = UnixStream::pair().unwrap();
        let host_mux = tokio::spawn(serve_host(host_channel, host_proxy_path.clone()));
        let guest_mux = tokio::spawn(serve_guest(guest_channel, guest_listener));

        let mut clients = Vec::new();
        for index in 0..3 {
            let sock = guest_sock_path.clone();
            clients.push(tokio::spawn(async move {
                let mut stream = UnixStream::connect(&sock).await.unwrap();
                let payload = format!("stream-{index}-payload");
                stream.write_all(payload.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
                let mut response = Vec::new();
                stream.read_to_end(&mut response).await.unwrap();
                assert_eq!(
                    String::from_utf8(response).unwrap(),
                    format!("reply:{payload}")
                );
            }));
        }

        for client in clients {
            client.await.unwrap();
        }
        proxy_server.await.unwrap();

        guest_mux.abort();
        let _ = guest_mux.await;
        host_mux.abort();
        let _ = host_mux.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_upstream_socket_resets_guest_stream_cleanly() {
        let dir =
            std::env::temp_dir().join(format!("ansi-llm-mux-reset-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing_host = dir.join("missing.sock");
        let guest_sock = dir.join("guest.sock");
        let guest_listener = UnixListener::bind(&guest_sock).unwrap();

        let (host_channel, guest_channel) = UnixStream::pair().unwrap();
        let host_mux = tokio::spawn(serve_host(host_channel, missing_host));
        let guest_mux = tokio::spawn(serve_guest(guest_channel, guest_listener));

        let mut stream = UnixStream::connect(&guest_sock).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        assert!(buf.is_empty());

        guest_mux.abort();
        let _ = guest_mux.await;
        host_mux.abort();
        let _ = host_mux.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
