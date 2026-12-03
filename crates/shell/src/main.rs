//! One binary for both sides of the VM boundary: on the host it is the VM
//! controller, and inside the Linux guest a mode argument makes it the executor
//! or the 9P adapter, so host and guest never run mismatched protocol code.

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod controller;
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
#[cfg(any(test, target_os = "linux"))]
const GUEST_BWRAP: &str = "/usr/bin/bwrap";
#[cfg(any(test, target_os = "linux"))]
const GUEST_OCI_ROOTFS: &str = "/opt/ansi-oci-rootfs";
#[cfg(any(test, target_os = "linux"))]
const GUEST_ANSI_BIN: &str = "/opt/ansi-bin";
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
#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    use nix::fcntl::{FcntlArg, FdFlag, fcntl};
    use std::{ffi::OsStr, io, path::PathBuf};
    use tokio::net::UnixListener;
    use tokio_vsock::{VMADDR_CID_HOST, VsockAddr, VsockStream};

    let mut arguments = std::env::args_os();
    let program = arguments.next();
    let mode = arguments.next();
    drop(program);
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
        let address = VsockAddr::new(VMADDR_CID_HOST, EXECUTOR_PORT);
        let stream = VsockStream::connect(address).await?;
        fcntl(&stream, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        let (input, output) = tokio::io::split(stream);
        let workspace_root = PathBuf::from(GUEST_WORKSPACE_ROOT);
        let actor_root = PathBuf::from(GUEST_ACTOR_ROOT);
        protocol::run(
            input,
            output,
            workspace_root,
            actor_root,
            shell::sandboxed_shell_command_with_options,
        )
        .await?;
        return Ok(());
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
        "usage: ansi-shell [prepare-oci KERNEL INITRD OCI_DIR ROOTFS.raw | --guest | --guest-stdio | --guest-9p-adapter PATH]",
    )
    .into())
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
