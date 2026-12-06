//! The Linux guest executor binary (`ansi-shell-guest` / `ansi-shell`) running
//! inside the ANSI micro-VM.
//!
//! Inside the Linux guest, a mode flag selects whether it runs as the vsock
//! executor (`--guest`), the virtio-serial stdio executor (`--guest-stdio`),
//! the 9P vsock adapter (`--guest-9p-adapter`), the per-sandbox loopback LLM
//! proxy bridge (`--sandbox-llm-proxy`), or the mounted 9P action helper
//! (`--invoke` / `ansi-invoke`).

#[cfg(any(test, target_os = "linux"))]
mod llm_bridge;
#[cfg(any(test, target_os = "linux"))]
mod protocol;
#[cfg(any(test, target_os = "linux"))]
mod pty;
#[cfg(any(test, target_os = "linux"))]
mod shell;

use std::error::Error;
#[cfg(not(target_os = "linux"))]
use std::io;

#[cfg(target_os = "linux")]
const EXECUTOR_PORT: u32 = 1024;
#[cfg(target_os = "linux")]
const NINE_P_PORT: u32 = 1025;
#[cfg(target_os = "linux")]
const LLM_PROXY_PORT: u32 = 1026;
#[cfg(any(test, target_os = "linux"))]
const GUEST_BWRAP: &str = "/usr/bin/bwrap";
#[cfg(any(test, target_os = "linux"))]
const GUEST_OCI_ROOTFS: &str = "/opt/ansi-oci-rootfs";
#[cfg(any(test, target_os = "linux"))]
const GUEST_EXECUTOR_BIN: &str = "/run/agent-runtime/executor";
#[cfg(any(test, target_os = "linux"))]
const GUEST_LLM_PROXY_SOCKET: &str = "/run/agent-9p/llm.sock";
#[cfg(target_os = "linux")]
const GUEST_LLM_VIRTIO_PORT: &str = "/dev/virtio-ports/ansi-llm";
#[cfg(any(test, target_os = "linux"))]
const GUEST_WORKSPACE_ROOT: &str = "/run/agent-workspaces";
#[cfg(any(test, target_os = "linux"))]
const GUEST_ACTOR_ROOT: &str = "/run/agent-9p-mount";

#[cfg(any(test, target_os = "linux"))]
async fn bridge_streams<A, B>(left: &mut A, right: &mut B) -> std::io::Result<()>
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (_left_to_right, _right_to_left) = tokio::io::copy_bidirectional(left, right).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_mounted_invoke(arguments: impl Iterator<Item = std::ffi::OsString>) -> ! {
    let argv: Vec<String> = arguments
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let root = std::env::var_os("ANSI_INVOKE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/agent"));
    let transport = ansi_transport::invoke::InvokeTransport::Mounted { root };
    let code = ansi_transport::invoke::run_invoke_process(&transport, &argv);
    std::process::exit(i32::from(code));
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsStr;

    let mut arguments = std::env::args_os();
    let program = arguments.next();
    if program
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        == Some(OsStr::new("ansi-invoke"))
    {
        run_mounted_invoke(arguments);
    }
    let mode = arguments.next();
    if mode.as_deref() == Some(OsStr::new("--invoke")) {
        run_mounted_invoke(arguments);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_linux(mode, arguments))
}

#[cfg(target_os = "linux")]
async fn run_linux(
    mode: Option<std::ffi::OsString>,
    mut arguments: std::env::ArgsOs,
) -> Result<(), Box<dyn Error>> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::{ffi::OsStr, io, path::PathBuf};
    use tokio::net::UnixListener;
    use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

    let Some(mode) = mode else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: ansi-shell [--guest | --guest-stdio | --guest-9p-adapter PATH | --sandbox-llm-proxy SOCKET -- CMD... | --invoke ...]",
        )
        .into());
    };
    if mode == OsStr::new("--guest-stdio") {
        if arguments.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--guest-stdio does not accept arguments",
            )
            .into());
        }
        let mut llm_adapter: Option<tokio::task::JoinHandle<()>> = None;
        let result = protocol::run_with_negotiated_hook(
            tokio::io::stdin(),
            tokio::io::stdout(),
            PathBuf::from(GUEST_WORKSPACE_ROOT),
            PathBuf::from(GUEST_ACTOR_ROOT),
            shell::sandboxed_shell_command_with_options,
            |llm_proxy| {
                if llm_proxy {
                    llm_adapter = start_guest_llm_virtio_adapter(
                        PathBuf::from(GUEST_LLM_VIRTIO_PORT),
                        PathBuf::from(GUEST_LLM_PROXY_SOCKET),
                    )?;
                }
                Ok(())
            },
        )
        .await;
        if let Some(handle) = llm_adapter {
            handle.abort();
        }
        let _removed = std::fs::remove_file(GUEST_LLM_PROXY_SOCKET);
        result?;
        return Ok(());
    }

    if mode == OsStr::new("--guest") {
        if arguments.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--guest does not accept arguments",
            )
            .into());
        }
        let address = VsockAddr::new(VMADDR_CID_HOST, EXECUTOR_PORT);
        let stream = VsockStream::connect(address).await?;
        fcntl(&stream, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        let (input, output) = tokio::io::split(stream);
        let workspace_root = PathBuf::from(GUEST_WORKSPACE_ROOT);
        let actor_root = PathBuf::from(GUEST_ACTOR_ROOT);
        let mut llm_adapter: Option<tokio::task::JoinHandle<()>> = None;
        let result = protocol::run_with_negotiated_hook(
            input,
            output,
            workspace_root,
            actor_root,
            shell::sandboxed_shell_command_with_options,
            |llm_proxy| {
                if llm_proxy {
                    llm_adapter =
                        start_guest_llm_vsock_adapter(PathBuf::from(GUEST_LLM_PROXY_SOCKET))?;
                }
                Ok(())
            },
        )
        .await;
        if let Some(handle) = llm_adapter {
            handle.abort();
        }
        let _removed = std::fs::remove_file(GUEST_LLM_PROXY_SOCKET);
        result?;
        return Ok(());
    }

    if mode == OsStr::new("--sandbox-llm-proxy") {
        let Some(socket) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--sandbox-llm-proxy requires a Unix socket path",
            )
            .into());
        };
        let mut command: Vec<String> = Vec::new();
        for arg in arguments {
            let text = arg.into_string().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--sandbox-llm-proxy arguments must be UTF-8",
                )
            })?;
            if command.is_empty() && text == "--" {
                continue;
            }
            command.push(text);
        }
        let code =
            llm_bridge::run_sandbox_llm_proxy(std::path::Path::new(&socket), &command).await?;
        std::process::exit(code);
    }

    if mode == OsStr::new("--guest-9p-adapter") {
        let Some(socket) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--guest-9p-adapter requires a Unix socket path",
            )
            .into());
        };
        if arguments.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--guest-9p-adapter accepts one Unix socket path",
            )
            .into());
        }
        let listener = UnixListener::bind(socket)?;
        let (mut unix, _address) = listener.accept().await?;
        drop(listener);
        let address = VsockAddr::new(VMADDR_CID_HOST, NINE_P_PORT);
        let mut vsock = VsockStream::connect(address).await?;
        fcntl(&unix, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&vsock, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        bridge_streams(&mut unix, &mut vsock).await?;
        return Ok(());
    }

    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: ansi-shell [--guest | --guest-stdio | --guest-9p-adapter PATH | --sandbox-llm-proxy SOCKET -- CMD... | --invoke ...]",
    )
    .into())
}

#[cfg(target_os = "linux")]
fn start_guest_llm_vsock_adapter(
    socket_path: std::path::PathBuf,
) -> std::io::Result<Option<tokio::task::JoinHandle<()>>> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use tokio::net::UnixListener;
    use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

    let _removed = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut unix, _addr)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let address = VsockAddr::new(VMADDR_CID_HOST, LLM_PROXY_PORT);
                let Ok(mut vsock) = VsockStream::connect(address).await else {
                    return;
                };
                let _ = fcntl(&unix, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
                let _ = fcntl(&vsock, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
                let _ = bridge_streams(&mut unix, &mut vsock).await;
            });
        }
    });
    Ok(Some(handle))
}

/// Bridges the local Unix socket (`/run/agent-9p/llm.sock`) over the single
/// Linux/QEMU `ansi-llm` virtio-serial port using `ansi_shell_protocol::llm_mux`.
#[cfg(target_os = "linux")]
fn start_guest_llm_virtio_adapter(
    port_path: std::path::PathBuf,
    socket_path: std::path::PathBuf,
) -> std::io::Result<Option<tokio::task::JoinHandle<()>>> {
    use std::io::{Read, Write};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    if !port_path.exists() {
        return Ok(None);
    }
    let port = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&port_path)?;
    let mut port_read = port.try_clone()?;
    let mut port_write = port;

    let _removed = std::fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;
    let (mux_end, port_end) = tokio::io::duplex(64 * 1024);
    let (mut duplex_read, mut duplex_write) = tokio::io::split(port_end);

    let (read_tx, mut read_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::Builder::new()
        .name("ansi-llm-virtio-read".into())
        .spawn(move || {
            let mut buf = [0_u8; 32 * 1024];
            loop {
                match port_read.read(&mut buf) {
                    Ok(0) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                    Ok(n) => {
                        if read_tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        })?;

    let (write_tx, mut write_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    std::thread::Builder::new()
        .name("ansi-llm-virtio-write".into())
        .spawn(move || {
            while let Some(chunk) = write_rx.blocking_recv() {
                if port_write.write_all(&chunk).is_err() || port_write.flush().is_err() {
                    break;
                }
            }
        })?;

    let handle = tokio::spawn(async move {
        let pump_in = async {
            while let Some(chunk) = read_rx.recv().await {
                if duplex_write.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        };
        let pump_out = async {
            let mut buf = [0_u8; 32 * 1024];
            loop {
                match duplex_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if write_tx.send(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };
        tokio::select! {
            _ = ansi_shell_protocol::llm_mux::serve_guest(mux_end, listener) => {}
            _ = pump_in => {}
            _ = pump_out => {}
        }
    });
    Ok(Some(handle))
}

#[cfg(not(target_os = "linux"))]
fn main() -> Result<(), Box<dyn Error>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "ansi-shell is the Linux guest executor binary; the host VM launcher is built into ansi",
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn bridge_streams_copies_bytes_in_both_directions() {
        let (mut guest, mut guest_bridge) = tokio::io::duplex(4096);
        let (mut host_bridge, mut host) = tokio::io::duplex(4096);
        let bridge = bridge_streams(&mut guest_bridge, &mut host_bridge);
        let exchange = async {
            guest.write_all(b"request").await.unwrap();
            guest.shutdown().await.unwrap();

            let mut request = Vec::new();
            host.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"request");

            host.write_all(b"response").await.unwrap();
            host.shutdown().await.unwrap();

            let mut response = Vec::new();
            guest.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"response");
        };

        let (bridge, ()) = tokio::join!(bridge, exchange);
        bridge.unwrap();
    }
}
