//! The host-side VM controller: it boots the VM, relays the host's JSON lines
//! to the guest executor and 9P to the actor views, and always stops the VM,
//! so no guest outlives the runtime that started it.

use crate::vm::{
    self, AgentUid, OciPreparationInputs, OciPreparationPaths, SessionPaths, VmInputs,
};
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{error::Error, ffi::OsString, io, path::PathBuf, process::ExitStatus, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Child,
    task::JoinHandle,
    time::timeout,
};

const VM_START_TIMEOUT: Duration = Duration::from_secs(180);
const VM_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const IMAGE_PREPARATION_TIMEOUT: Duration = Duration::from_secs(180);
const SHUTDOWN_LINE: &str = r#"{"type":"shutdown"}"#;

#[derive(Debug, Eq, PartialEq)]
enum Invocation {
    Run,
    PrepareOci {
        kernel: PathBuf,
        initrd: PathBuf,
        oci_dir: PathBuf,
        destination: PathBuf,
    },
}

fn parse_invocation(arguments: impl IntoIterator<Item = OsString>) -> io::Result<Invocation> {
    let mut arguments = arguments.into_iter();
    let Some(command) = arguments.next() else {
        return Ok(Invocation::Run);
    };
    if command == "prepare-oci" {
        let Some(kernel) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepare-oci requires a VM kernel",
            ));
        };
        let Some(initrd) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepare-oci requires a VM initrd",
            ));
        };
        let Some(oci_dir) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepare-oci requires a staged OCI directory",
            ));
        };
        let Some(destination) = arguments.next() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepare-oci requires a destination rootfs image",
            ));
        };
        if arguments.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepare-oci accepts exactly four paths",
            ));
        }
        return Ok(Invocation::PrepareOci {
            kernel: kernel.into(),
            initrd: initrd.into(),
            oci_dir: oci_dir.into(),
            destination: destination.into(),
        });
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: ansi-shell [prepare-oci KERNEL INITRD OCI_DIR ROOTFS.raw]",
    ))
}

type NinePBridge = JoinHandle<io::Result<()>>;
type LlmProxyBridge = JoinHandle<()>;

async fn relay_nine_p(listener: UnixListener, service_socket: PathBuf) -> io::Result<()> {
    let (mut guest, _address) = listener.accept().await?;
    drop(listener);
    let mut service = UnixStream::connect(service_socket).await?;
    match tokio::io::copy_bidirectional(&mut guest, &mut service).await {
        Ok((_guest_to_service, _service_to_guest)) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
        Err(error) => Err(error),
    }
}

/// Relays concurrent guest LLM-proxy vsock connections to the host's
/// allowlisted LLM reverse proxy Unix socket.
async fn relay_llm_proxy(listener: UnixListener, host_proxy_socket: PathBuf) {
    loop {
        let Ok((mut guest, _address)) = listener.accept().await else {
            break;
        };
        let target = host_proxy_socket.clone();
        tokio::spawn(async move {
            let Ok(mut host) = UnixStream::connect(&target).await else {
                return;
            };
            let _relayed = tokio::io::copy_bidirectional(&mut guest, &mut host).await;
        });
    }
}

async fn stop_llm_proxy_bridge(bridge: Option<LlmProxyBridge>) {
    if let Some(bridge) = bridge {
        bridge.abort();
        let _joined = bridge.await;
    }
}

fn unexpected_nine_p_bridge_exit(
    result: Result<io::Result<()>, tokio::task::JoinError>,
) -> io::Error {
    match result {
        Ok(Ok(())) => io::Error::new(io::ErrorKind::BrokenPipe, "9P relay stopped unexpectedly"),
        Ok(Err(error)) => io::Error::other(format!("9P relay failed: {error}")),
        Err(error) => io::Error::other(format!("9P relay task failed: {error}")),
    }
}

async fn stop_nine_p_bridge(bridge: NinePBridge) -> io::Result<()> {
    bridge.abort();
    match bridge.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(io::Error::other(format!("9P relay failed: {error}"))),
        Err(error) if error.is_cancelled() => Ok(()),
        Err(error) => Err(io::Error::other(format!("9P relay task failed: {error}"))),
    }
}

struct ShutdownDetector {
    matched: Option<usize>,
    carriage_return: bool,
    line_started: bool,
}

impl ShutdownDetector {
    fn new() -> Self {
        Self {
            matched: Some(0),
            carriage_return: false,
            line_started: false,
        }
    }

    fn push(&mut self, byte: u8) -> bool {
        if byte == b'\n' {
            let shutdown = self.is_match();
            self.matched = Some(0);
            self.carriage_return = false;
            self.line_started = false;
            return shutdown;
        }
        self.line_started = true;
        if self.carriage_return {
            self.matched = None;
            self.carriage_return = false;
        }
        let marker = SHUTDOWN_LINE.as_bytes();
        let Some(index) = self.matched else {
            return false;
        };
        if index == marker.len() && byte == b'\r' {
            self.carriage_return = true;
        } else if index < marker.len() && byte == marker[index] {
            self.matched = Some(index + 1);
        } else {
            self.matched = None;
        }
        false
    }

    fn is_match(&self) -> bool {
        self.line_started && self.matched == Some(SHUTDOWN_LINE.len())
    }
}

#[derive(Debug)]
enum Startup {
    Connected(UnixStream, NinePBridge),
    Shutdown,
}

enum StartupEvent {
    Connected(UnixStream),
    Shutdown,
    Failed(io::Error),
    NinePBridgeExited(io::Error),
}

fn combine<T>(primary: io::Result<T>, cleanup: io::Result<()>) -> io::Result<T> {
    match (primary, cleanup) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_value), Err(error)) => Err(error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup_error)) => {
            eprintln!("VM cleanup also failed: {cleanup_error}");
            Err(error)
        }
    }
}

fn unexpected_exit(status: ExitStatus) -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        format!("VM process exited before the session ended: {status}"),
    )
}

async fn shutdown_signal() -> io::Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result,
        received = terminate.recv() => {
            let Some(()) = received else {
                return Err(io::Error::other("SIGTERM listener closed"));
            };
            Ok(())
        }
    }
}

async fn wait_for_executor(
    listener: UnixListener,
    child: &mut Child,
    mut nine_p_bridge: NinePBridge,
) -> io::Result<Startup> {
    let event = {
        let connection = timeout(VM_START_TIMEOUT, listener.accept());
        tokio::pin!(connection);
        let signal = shutdown_signal();
        tokio::pin!(signal);

        tokio::select! {
            result = &mut connection => {
                match result {
                    Ok(Ok((stream, _address))) => StartupEvent::Connected(stream),
                    Ok(Err(error)) => StartupEvent::Failed(error),
                    Err(elapsed) => StartupEvent::Failed(io::Error::new(io::ErrorKind::TimedOut, elapsed)),
                }
            }
            result = child.wait() => {
                match result {
                    Ok(status) => StartupEvent::Failed(unexpected_exit(status)),
                    Err(error) => StartupEvent::Failed(error),
                }
            }
            result = &mut signal => {
                match result {
                    Ok(()) => StartupEvent::Shutdown,
                    Err(error) => StartupEvent::Failed(error),
                }
            }
            result = &mut nine_p_bridge => {
                StartupEvent::NinePBridgeExited(unexpected_nine_p_bridge_exit(result))
            }
        }
    };
    drop(listener);

    match event {
        StartupEvent::Connected(stream) => Ok(Startup::Connected(stream, nine_p_bridge)),
        StartupEvent::Shutdown => {
            let cleanup = stop_nine_p_bridge(nine_p_bridge).await;
            combine(Ok(Startup::Shutdown), cleanup)
        }
        StartupEvent::Failed(error) => {
            let cleanup = stop_nine_p_bridge(nine_p_bridge).await;
            combine(Err(error), cleanup)
        }
        StartupEvent::NinePBridgeExited(error) => Err(error),
    }
}

async fn relay<R, W, S>(mut input: R, mut output: W, stream: S) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut stream_input, mut stream_output) = tokio::io::split(stream);
    let send = async {
        let mut buffer = [0_u8; 8192];
        let mut detector = ShutdownDetector::new();
        loop {
            let count = input.read(&mut buffer).await?;
            if count == 0 {
                break;
            }
            let mut shutdown = None;
            for (index, byte) in buffer[..count].iter().enumerate() {
                if detector.push(*byte) {
                    shutdown = Some(index);
                    break;
                }
            }
            match shutdown {
                Some(index) => {
                    stream_output.write_all(&buffer[..=index]).await?;
                    return stream_output.shutdown().await;
                }
                None => stream_output.write_all(&buffer[..count]).await?,
            }
        }
        if detector.line_started {
            stream_output.write_all(b"\n").await?;
            if detector.is_match() {
                return stream_output.shutdown().await;
            }
        }
        stream_output.write_all(SHUTDOWN_LINE.as_bytes()).await?;
        stream_output.write_all(b"\n").await?;
        stream_output.shutdown().await
    };
    let receive = async {
        tokio::io::copy(&mut stream_input, &mut output).await?;
        output.flush().await
    };
    tokio::pin!(send);
    tokio::pin!(receive);

    tokio::select! {
        result = &mut send => {
            result?;
            receive.await
        }
        result = &mut receive => result,
    }
}

async fn run_connected(stream: UnixStream, child: &mut Child) -> io::Result<()> {
    let relay = relay(tokio::io::stdin(), tokio::io::stdout(), stream);
    tokio::pin!(relay);
    let signal = shutdown_signal();
    tokio::pin!(signal);

    tokio::select! {
        result = &mut relay => result,
        result = child.wait() => {
            let status = result?;
            Err(unexpected_exit(status))
        }
        result = &mut signal => result,
    }
}

async fn stop_vm(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    let Some(id) = child.id() else {
        child.wait().await?;
        return Ok(());
    };
    let id =
        i32::try_from(id).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    match kill(Pid::from_raw(id), Signal::SIGTERM) {
        Ok(()) => {}
        Err(Errno::ESRCH) => {}
        Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
    }

    match timeout(VM_STOP_TIMEOUT, child.wait()).await {
        Ok(Ok(_status)) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(elapsed) => {
            child.kill().await?;
            child.wait().await?;
            Err(io::Error::new(io::ErrorKind::TimedOut, elapsed))
        }
    }
}

async fn drive_vm(
    listener: UnixListener,
    child: &mut Child,
    nine_p_bridge: NinePBridge,
) -> io::Result<()> {
    match wait_for_executor(listener, child, nine_p_bridge).await {
        Ok(Startup::Connected(stream, nine_p_bridge)) => {
            let operation = run_connected(stream, child).await;
            let stop = stop_vm(child).await;
            let bridge = stop_nine_p_bridge(nine_p_bridge).await;
            combine(combine(operation, stop), bridge)
        }
        Ok(Startup::Shutdown) => stop_vm(child).await,
        Err(error) => {
            let stop = stop_vm(child).await;
            combine(Err(error), stop)
        }
    }
}

async fn run_session(inputs: &VmInputs, session: &SessionPaths) -> io::Result<()> {
    let mut command = vm::launch_command(inputs, session).await?;
    let listener = match UnixListener::bind(&session.socket) {
        Ok(listener) => listener,
        Err(error) => return Err(error),
    };
    let nine_p_listener = match UnixListener::bind(&session.nine_p_socket) {
        Ok(listener) => listener,
        Err(error) => return Err(error),
    };
    let llm_proxy_bridge = match (&inputs.llm_proxy_socket, &session.llm_proxy_socket) {
        (Some(host_socket), Some(guest_socket)) => {
            let llm_listener = UnixListener::bind(guest_socket)?;
            Some(tokio::spawn(relay_llm_proxy(
                llm_listener,
                host_socket.clone(),
            )))
        }
        _ => None,
    };
    let nine_p_bridge = tokio::spawn(relay_nine_p(nine_p_listener, inputs.nine_p_socket.clone()));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            drop(listener);
            stop_llm_proxy_bridge(llm_proxy_bridge).await;
            let cleanup = stop_nine_p_bridge(nine_p_bridge).await;
            return combine(Err(error), cleanup);
        }
    };
    let result = drive_vm(listener, &mut child, nine_p_bridge).await;
    stop_llm_proxy_bridge(llm_proxy_bridge).await;
    result
}

async fn wait_for_preparation(child: &mut Child) -> io::Result<()> {
    let wait = timeout(IMAGE_PREPARATION_TIMEOUT, child.wait());
    tokio::pin!(wait);
    let signal = shutdown_signal();
    tokio::pin!(signal);

    tokio::select! {
        result = &mut wait => {
            let status = result
                .map_err(|elapsed| io::Error::new(io::ErrorKind::TimedOut, elapsed))??;
            if status.success() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("image preparation VM exited with {status}"),
                ))
            }
        }
        result = &mut signal => {
            result?;
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "image preparation interrupted",
            ))
        }
    }
}

async fn run_oci_preparation(
    inputs: &OciPreparationInputs,
    preparation: &OciPreparationPaths,
) -> io::Result<()> {
    let mut child = vm::oci_preparation_launch_command(inputs, preparation)
        .await?
        .spawn()?;
    let operation = wait_for_preparation(&mut child).await;
    let stop = stop_vm(&mut child).await;
    combine(operation, stop)?;
    vm::publish_oci_image(inputs, preparation)
}

async fn prepare_oci(
    kernel: PathBuf,
    initrd: PathBuf,
    oci_dir: PathBuf,
    destination: PathBuf,
) -> io::Result<PathBuf> {
    let uid = AgentUid(nix::unistd::geteuid().as_raw());
    let inputs = OciPreparationInputs::new(kernel, initrd, oci_dir, destination, uid)?;
    let preparation = OciPreparationPaths::create(&inputs)?;
    let operation = run_oci_preparation(&inputs, &preparation).await;
    let cleanup = preparation.remove();
    combine(operation, cleanup)?;
    Ok(inputs.destination)
}

async fn run_agents() -> io::Result<()> {
    let workspace = std::env::current_dir()?.canonicalize()?;
    let inputs = VmInputs::from_environment(workspace)?;
    let session = SessionPaths::create(&inputs)?;
    let operation = run_session(&inputs, &session).await;
    let cleanup = session.remove();
    combine(operation, cleanup)
}

pub(crate) async fn run() -> Result<(), Box<dyn Error>> {
    let invocation = parse_invocation(std::env::args_os().skip(1))?;
    match invocation {
        Invocation::Run => run_agents().await?,
        Invocation::PrepareOci {
            kernel,
            initrd,
            oci_dir,
            destination,
        } => {
            let destination = prepare_oci(kernel, initrd, oci_dir, destination).await?;
            println!("Prepared OCI rootfs: {}", destination.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
