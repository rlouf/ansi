//! One binary for both sides of the VM boundary: on the host it is the VM
//! controller, and inside the Linux guest a mode argument makes it the executor
//! or the 9P adapter, so host and guest never run mismatched protocol code.

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod controller;
#[cfg(any(test, target_os = "linux"))]
mod llm_bridge;
#[cfg(any(test, target_os = "linux"))]
mod protocol;
#[cfg(any(test, target_os = "linux"))]
mod pty;
#[cfg(any(test, target_os = "linux"))]
mod qemu;
#[cfg(any(test, target_os = "linux"))]
mod shell;
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
mod vm;

use std::error::Error;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use std::io;

const EXECUTOR_PORT: u32 = 1024;
const NINE_P_PORT: u32 = 1025;
const LLM_PROXY_PORT: u32 = 1026;
#[cfg(any(test, target_os = "linux"))]
const GUEST_BWRAP: &str = "/usr/bin/bwrap";
#[cfg(any(test, target_os = "linux"))]
const GUEST_OCI_ROOTFS: &str = "/opt/ansi-oci-rootfs";
#[cfg(any(test, target_os = "linux"))]
const GUEST_ANSI_BIN: &str = "/opt/ansi-bin";
#[cfg(any(test, target_os = "linux"))]
const GUEST_EXECUTOR_BIN: &str = "/run/agent-runtime/executor";
#[cfg(any(test, target_os = "linux"))]
const GUEST_LLM_PROXY_SOCKET: &str = "/run/agent-9p/llm.sock";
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

#[cfg(target_os = "macos")]
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    controller::run().await
}

#[cfg(target_os = "linux")]
fn run_mounted_invoke(is_call: bool, arguments: impl Iterator<Item = std::ffi::OsString>) -> ! {
    let argv: Vec<String> = arguments
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let root = std::env::var_os("ANSI_INVOKE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/agent"));
    let transport = ansi_ninep::invoke::InvokeTransport::Mounted { root };
    let code = if is_call {
        ansi_ninep::invoke::run_call_process(&transport, &argv)
    } else {
        ansi_ninep::invoke::run_invoke_process(&transport, &argv)
    };
    std::process::exit(i32::from(code));
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn Error>> {
    use std::ffi::OsStr;

    let mut arguments = std::env::args_os();
    let program = arguments.next();
    let program_name = program
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name());
    if program_name == Some(OsStr::new("ansi-invoke")) || program_name == Some(OsStr::new("call")) {
        run_mounted_invoke(program_name == Some(OsStr::new("call")), arguments);
    }
    let mode = arguments.next();
    if mode.as_deref() == Some(OsStr::new("--invoke"))
        || mode.as_deref() == Some(OsStr::new("--call"))
    {
        run_mounted_invoke(mode.as_deref() == Some(OsStr::new("--call")), arguments);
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
        return controller::run().await;
    };
    if mode == OsStr::new("prepare-oci") {
        return controller::run().await;
    }
    if mode == OsStr::new("--guest-stdio") {
        if arguments.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--guest-stdio does not accept arguments",
            )
            .into());
        }
        protocol::run(
            tokio::io::stdin(),
            tokio::io::stdout(),
            PathBuf::from(GUEST_WORKSPACE_ROOT),
            PathBuf::from(GUEST_ACTOR_ROOT),
            shell::sandboxed_shell_command_with_options,
        )
        .await?;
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
        let llm_adapter = start_guest_llm_vsock_adapter(PathBuf::from(GUEST_LLM_PROXY_SOCKET))?;
        let address = VsockAddr::new(VMADDR_CID_HOST, EXECUTOR_PORT);
        let stream = VsockStream::connect(address).await?;
        fcntl(&stream, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        let (input, output) = tokio::io::split(stream);
        let workspace_root = PathBuf::from(GUEST_WORKSPACE_ROOT);
        let actor_root = PathBuf::from(GUEST_ACTOR_ROOT);
        let result = protocol::run(
            input,
            output,
            workspace_root,
            actor_root,
            shell::sandboxed_shell_command_with_options,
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
        "usage: ansi-shell [prepare-oci KERNEL INITRD OCI_DIR ROOTFS.raw | --guest | --guest-stdio | --guest-9p-adapter PATH | --sandbox-llm-proxy SOCKET -- CMD...]",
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
    let listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(_) => return Ok(None),
    };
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

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> Result<(), Box<dyn Error>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the VM controller supports macOS and Linux",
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
