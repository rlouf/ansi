//! In-process VM session runner: boots the micro-VM, bridges the host's
//! JSON-lines control stream to the guest executor and relays 9P + optional
//! LLM proxy channels, always stopping the VM on shutdown or drop.

use super::inputs::{
    self, AgentUid, OciPreparationInputs, OciPreparationPaths, SessionPaths, VmInputs,
};
use nix::{
    errno::Errno,
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use std::{
    io,
    os::unix::net::UnixStream as StdUnixStream,
    path::PathBuf,
    process::ExitStatus,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Child,
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const VM_START_TIMEOUT: Duration = Duration::from_secs(180);
const VM_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const IMAGE_PREPARATION_TIMEOUT: Duration = Duration::from_secs(180);
const SHUTDOWN_LINE: &str = r#"{"type":"shutdown"}"#;

type NinePBridge = JoinHandle<io::Result<()>>;
type LlmProxyBridge = JoinHandle<()>;

/// Live handle to an in-process VM session running on the host's I/O runtime.
pub(crate) struct InProcessVm {
    stop: Mutex<Option<oneshot::Sender<()>>>,
    done: Mutex<Option<mpsc::Receiver<io::Result<()>>>>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl InProcessVm {
    /// Starts a micro-VM in-process on the shared I/O runtime, returning the
    /// host end of a Unix socketpair carrying the JSON-lines shell protocol.
    pub(crate) fn start(inputs: VmInputs) -> io::Result<(Self, StdUnixStream)> {
        let session = SessionPaths::create(&inputs)?;
        let (host_stream, vm_stream) = StdUnixStream::pair()?;
        vm_stream.set_nonblocking(true)?;
        let runtime = crate::io_runtime::io_runtime()?;
        let (stop_tx, stop_rx) = oneshot::channel();
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let (spawn_tx, spawn_rx) = mpsc::sync_channel::<io::Result<()>>(1);
        let last_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let recorded_error = Arc::clone(&last_error);

        runtime.spawn(async move {
            let local_stream = match UnixStream::from_std(vm_stream) {
                Ok(stream) => stream,
                Err(error) => {
                    let _ = session.remove();
                    let _ = spawn_tx.send(Err(error));
                    return;
                }
            };
            let started = spawn_session(&inputs, &session).await;
            let (listener, mut child, nine_p_bridge, llm_proxy_bridge) = match started {
                Ok(parts) => {
                    let _ = spawn_tx.send(Ok(()));
                    parts
                }
                Err(error) => {
                    let _ = session.remove();
                    let _ = spawn_tx.send(Err(error));
                    return;
                }
            };
            let result = drive_vm(listener, &mut child, nine_p_bridge, local_stream, stop_rx).await;
            stop_llm_proxy_bridge(llm_proxy_bridge).await;
            let cleanup = session.remove();
            let final_result = combine(result, cleanup);
            if let Err(error) = &final_result
                && let Ok(mut slot) = recorded_error.lock()
            {
                *slot = Some(error.to_string());
            }
            let _ = done_tx.send(final_result);
        });

        match spawn_rx.recv() {
            Ok(Ok(())) => Ok((
                Self {
                    stop: Mutex::new(Some(stop_tx)),
                    done: Mutex::new(Some(done_rx)),
                    last_error,
                },
                host_stream,
            )),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(io::Error::other(
                "in-process VM supervisor stopped during startup",
            )),
        }
    }

    /// Returns the last recorded supervisor error, if the VM exited abnormally.
    pub(crate) fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Waits briefly for a graceful protocol shutdown, then signals the VM
    /// supervisor to stop and waits for hypervisor and temp-directory cleanup.
    /// Returns `true` if the supervisor exited before timing out.
    pub(crate) fn shutdown(&mut self) -> bool {
        let done = self
            .done
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(done) = done {
            match done.recv_timeout(Duration::from_secs(3)) {
                Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected) => return true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if let Some(stop) = self
                .stop
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = stop.send(());
            }
            return matches!(
                done.recv_timeout(Duration::from_secs(17)),
                Ok(_) | Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }
        if let Some(stop) = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = stop.send(());
        }
        true
    }
}

impl Drop for InProcessVm {
    fn drop(&mut self) {
        self.shutdown();
    }
}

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

/// Relays concurrent guest LLM-proxy vsock connections (macOS `vfkit`) to the
/// host's allowlisted LLM reverse proxy Unix socket.
#[cfg(not(target_os = "linux"))]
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

/// Relays multiplexed guest LLM-proxy streams over the single Linux/QEMU
/// `ansi-llm` virtio-serial channel.
#[cfg(target_os = "linux")]
async fn relay_llm_proxy(listener: UnixListener, host_proxy_socket: PathBuf) {
    let Ok((guest, _address)) = listener.accept().await else {
        return;
    };
    drop(listener);
    let _ = ansi_shell_protocol::llm_mux::serve_host(guest, host_proxy_socket).await;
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

async fn wait_for_executor(
    listener: UnixListener,
    child: &mut Child,
    mut nine_p_bridge: NinePBridge,
    stop: &mut oneshot::Receiver<()>,
) -> io::Result<Startup> {
    let event = {
        let connection = timeout(VM_START_TIMEOUT, listener.accept());
        tokio::pin!(connection);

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
            _ = &mut *stop => StartupEvent::Shutdown,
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

async fn run_connected(
    guest_stream: UnixStream,
    host_stream: UnixStream,
    child: &mut Child,
    stop: &mut oneshot::Receiver<()>,
) -> io::Result<()> {
    let (host_input, host_output) = tokio::io::split(host_stream);
    let relay_fut = relay(host_input, host_output, guest_stream);
    tokio::pin!(relay_fut);

    tokio::select! {
        result = &mut relay_fut => result,
        result = child.wait() => {
            let status = result?;
            Err(unexpected_exit(status))
        }
        _ = &mut *stop => Ok(()),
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
    host_stream: UnixStream,
    mut stop: oneshot::Receiver<()>,
) -> io::Result<()> {
    match wait_for_executor(listener, child, nine_p_bridge, &mut stop).await {
        Ok(Startup::Connected(stream, nine_p_bridge)) => {
            let operation = run_connected(stream, host_stream, child, &mut stop).await;
            let stop_result = stop_vm(child).await;
            let bridge = stop_nine_p_bridge(nine_p_bridge).await;
            combine(combine(operation, stop_result), bridge)
        }
        Ok(Startup::Shutdown) => stop_vm(child).await,
        Err(error) => {
            let stop_result = stop_vm(child).await;
            combine(Err(error), stop_result)
        }
    }
}

async fn spawn_session(
    inputs: &VmInputs,
    session: &SessionPaths,
) -> io::Result<(UnixListener, Child, NinePBridge, Option<LlmProxyBridge>)> {
    let mut command = inputs::launch_command(inputs, session).await?;
    let listener = UnixListener::bind(&session.socket)?;
    let nine_p_listener = UnixListener::bind(&session.nine_p_socket)?;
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
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            drop(listener);
            stop_llm_proxy_bridge(llm_proxy_bridge).await;
            let cleanup = stop_nine_p_bridge(nine_p_bridge).await;
            return combine(Err(error), cleanup);
        }
    };
    Ok((listener, child, nine_p_bridge, llm_proxy_bridge))
}

/// Scoped `SIGINT`/`SIGTERM` watcher that unregisters cleanly on drop so
/// in-process OCI image preparation never permanently hijacks process signals.
struct SignalGuard {
    interrupted: Arc<AtomicBool>,
    ids: Vec<signal_hook::SigId>,
}

impl SignalGuard {
    fn register() -> io::Result<Self> {
        let interrupted = Arc::new(AtomicBool::new(false));
        let mut ids = Vec::with_capacity(2);
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            ids.push(signal_hook::flag::register(sig, Arc::clone(&interrupted))?);
        }
        Ok(Self { interrupted, ids })
    }

    async fn wait(&self) {
        while !self.interrupted.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

async fn wait_for_preparation(child: &mut Child) -> io::Result<()> {
    let wait = timeout(IMAGE_PREPARATION_TIMEOUT, child.wait());
    tokio::pin!(wait);
    let signals = SignalGuard::register()?;
    let interrupted = signals.wait();
    tokio::pin!(interrupted);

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
        () = &mut interrupted => Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "image preparation interrupted",
        )),
    }
}

async fn run_oci_preparation(
    inputs: &OciPreparationInputs,
    preparation: &OciPreparationPaths,
) -> io::Result<()> {
    let mut child = inputs::oci_preparation_launch_command(inputs, preparation)
        .await?
        .spawn()?;
    let operation = wait_for_preparation(&mut child).await;
    let stop = stop_vm(&mut child).await;
    combine(operation, stop)?;
    inputs::publish_oci_image(inputs, preparation)
}

pub(crate) async fn prepare_oci(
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

#[cfg(test)]
mod tests;
