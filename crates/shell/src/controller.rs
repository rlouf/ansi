//! The host-side VM controller: it boots the VM, relays the host's JSON lines
//! to the guest executor and 9P to the actor views, and always stops the VM,
//! so no guest outlives the runtime that started it.

use crate::vm::{self, PreparationInputs, PreparationPaths, SessionPaths, VmInputs};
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
    PrepareImage {
        source: PathBuf,
        destination: PathBuf,
    },
}

fn parse_invocation(arguments: impl IntoIterator<Item = OsString>) -> io::Result<Invocation> {
    let mut arguments = arguments.into_iter();
    let Some(command) = arguments.next() else {
        return Ok(Invocation::Run);
    };
    if command != "prepare-image" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: ansi-shell [prepare-image OFFICIAL.raw PREPARED.raw]",
        ));
    }
    let Some(source) = arguments.next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prepare-image requires an official source image",
        ));
    };
    let Some(destination) = arguments.next() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prepare-image requires a prepared destination image",
        ));
    };
    if arguments.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "prepare-image accepts exactly two paths",
        ));
    }
    Ok(Invocation::PrepareImage {
        source: source.into(),
        destination: destination.into(),
    })
}

type NinePBridge = JoinHandle<io::Result<()>>;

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
    vm::clone_disk(inputs, session).await?;
    let mut command = vm::launch_command(inputs, session).await?;
    let listener = match UnixListener::bind(&session.socket) {
        Ok(listener) => listener,
        Err(error) => return Err(error),
    };
    let nine_p_listener = match UnixListener::bind(&session.nine_p_socket) {
        Ok(listener) => listener,
        Err(error) => return Err(error),
    };
    let nine_p_bridge = tokio::spawn(relay_nine_p(nine_p_listener, inputs.nine_p_socket.clone()));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            drop(listener);
            let cleanup = stop_nine_p_bridge(nine_p_bridge).await;
            return combine(Err(error), cleanup);
        }
    };
    drive_vm(listener, &mut child, nine_p_bridge).await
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

async fn run_preparation(
    inputs: &PreparationInputs,
    preparation: &PreparationPaths,
) -> io::Result<()> {
    vm::clone_preparation_disk(inputs, preparation).await?;
    let mut child = vm::preparation_launch_command(preparation).await?.spawn()?;
    let operation = wait_for_preparation(&mut child).await;
    let stop = stop_vm(&mut child).await;
    combine(operation, stop)?;
    vm::publish_prepared_image(inputs, preparation)
}

async fn prepare_image(source: PathBuf, destination: PathBuf) -> io::Result<PathBuf> {
    let inputs = PreparationInputs::new(source, destination)?;
    let preparation = PreparationPaths::create(&inputs)?;
    let operation = run_preparation(&inputs, &preparation).await;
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
        Invocation::PrepareImage {
            source,
            destination,
        } => {
            let destination = prepare_image(source, destination).await?;
            println!("Prepared image: {}", destination.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        process::Stdio,
        sync::atomic::{AtomicU64, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static NEXT_TEST_SOCKET: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn invocation_accepts_run_or_one_exact_preparation_command() {
        assert_eq!(
            parse_invocation(Vec::<OsString>::new()).unwrap(),
            Invocation::Run
        );
        assert_eq!(
            parse_invocation([
                OsString::from("prepare-image"),
                OsString::from("official.raw"),
                OsString::from("prepared.raw"),
            ])
            .unwrap(),
            Invocation::PrepareImage {
                source: PathBuf::from("official.raw"),
                destination: PathBuf::from("prepared.raw"),
            }
        );

        for arguments in [
            vec![OsString::from("unknown")],
            vec![OsString::from("prepare-image")],
            vec![
                OsString::from("prepare-image"),
                OsString::from("official.raw"),
            ],
            vec![
                OsString::from("prepare-image"),
                OsString::from("official.raw"),
                OsString::from("prepared.raw"),
                OsString::from("extra"),
            ],
        ] {
            assert_eq!(
                parse_invocation(arguments).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    struct TestSocket(PathBuf);

    impl TestSocket {
        fn create() -> Self {
            let sequence = NEXT_TEST_SOCKET.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ansi-shell-macos-test-{}-{sequence}.sock",
                std::process::id()
            ));
            Self(path)
        }
    }

    impl Drop for TestSocket {
        fn drop(&mut self) {
            match fs::remove_file(&self.0) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => panic!("could not remove test socket: {error}"),
            }
        }
    }

    #[tokio::test]
    async fn relay_copies_requests_and_responses_without_interpreting_them() {
        let request = b"{\"type\":\"hello\",\"version\":1}";
        let response = b"{\"type\":\"ready\",\"version\":1,\"limits\":{}}\n";
        let (host, mut guest) = tokio::io::duplex(4096);
        let mut output = Vec::new();
        let host_side = relay(request.as_slice(), &mut output, host);
        let guest_side = async {
            let mut received = Vec::new();
            guest.read_to_end(&mut received).await.unwrap();
            let mut expected = request.to_vec();
            expected.push(b'\n');
            expected.extend_from_slice(b"{\"type\":\"shutdown\"}\n");
            assert_eq!(received, expected);
            guest.write_all(response).await.unwrap();
            guest.shutdown().await.unwrap();
        };

        let (host_result, ()) = tokio::join!(host_side, guest_side);

        host_result.unwrap();
        assert_eq!(output, response);
    }

    #[tokio::test]
    async fn relay_stops_reading_after_an_explicit_shutdown_frame() {
        let requests = b"{\"type\":\"shutdown\"}\n{\"type\":\"ignored\"}\n";
        let (host, mut guest) = tokio::io::duplex(4096);
        let mut output = Vec::new();
        let host_side = relay(requests.as_slice(), &mut output, host);
        let guest_side = async {
            let mut received = Vec::new();
            guest.read_to_end(&mut received).await.unwrap();
            guest.shutdown().await.unwrap();
            received
        };

        let (host_result, received) = tokio::join!(host_side, guest_side);

        host_result.unwrap();
        assert_eq!(received, b"{\"type\":\"shutdown\"}\n");
        assert!(output.is_empty());
    }

    #[tokio::test]
    async fn nine_p_bridge_relays_only_one_connection() {
        let service_socket = TestSocket::create();
        let service_listener = UnixListener::bind(&service_socket.0).unwrap();
        let guest_socket = TestSocket::create();
        let guest_listener = UnixListener::bind(&guest_socket.0).unwrap();
        let bridge = tokio::spawn(relay_nine_p(guest_listener, service_socket.0.clone()));

        let mut guest = UnixStream::connect(&guest_socket.0).await.unwrap();
        let (mut service, _address) = service_listener.accept().await.unwrap();
        match UnixStream::connect(&guest_socket.0).await {
            Ok(mut extra_guest) => {
                let _write = extra_guest.write_all(b"ignored").await;
            }
            Err(_error) => {}
        }
        assert!(
            timeout(Duration::from_millis(50), service_listener.accept())
                .await
                .is_err()
        );

        guest.write_all(b"request").await.unwrap();
        let mut request = [0_u8; 7];
        service.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"request");

        service.write_all(b"response").await.unwrap();
        let mut response = [0_u8; 8];
        guest.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"response");

        drop(guest);
        drop(service);
        bridge.await.unwrap().unwrap();
        assert!(service_socket.0.exists());
    }

    #[test]
    fn shutdown_detection_is_incremental_and_exact() {
        let mut detector = ShutdownDetector::new();
        for byte in SHUTDOWN_LINE.bytes() {
            assert!(!detector.push(byte));
        }
        assert!(detector.push(b'\n'));

        let mut detector = ShutdownDetector::new();
        for byte in b" {\"type\":\"shutdown\"}\n" {
            assert!(!detector.push(*byte));
        }
        assert!(!detector.is_match());

        let mut detector = ShutdownDetector::new();
        for byte in SHUTDOWN_LINE.bytes() {
            assert!(!detector.push(byte));
        }
        assert!(!detector.push(b'\r'));
        assert!(detector.is_match());
    }

    #[tokio::test]
    async fn executor_startup_reports_an_early_vm_exit() {
        let socket = TestSocket::create();
        let listener = UnixListener::bind(&socket.0).unwrap();
        let service_socket = TestSocket::create();
        let service_listener = UnixListener::bind(&service_socket.0).unwrap();
        let guest_socket = TestSocket::create();
        let guest_listener = UnixListener::bind(&guest_socket.0).unwrap();
        let bridge = tokio::spawn(relay_nine_p(guest_listener, service_socket.0.clone()));
        let mut child = tokio::process::Command::new("/usr/bin/false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let error = wait_for_executor(listener, &mut child, bridge)
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("VM process exited"));
        drop(service_listener);
    }

    #[tokio::test]
    async fn image_preparation_requires_a_successful_vm_exit() {
        let mut successful = tokio::process::Command::new("/usr/bin/true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for_preparation(&mut successful).await.unwrap();

        let mut failed = tokio::process::Command::new("/usr/bin/false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let error = wait_for_preparation(&mut failed).await.unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(error.to_string().contains("image preparation VM exited"));
    }

    #[tokio::test]
    async fn stop_vm_terminates_and_reaps_the_child() {
        let mut child = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("trap 'exit 0' TERM; while :; do sleep 1; done")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        stop_vm(&mut child).await.unwrap();

        assert!(child.try_wait().unwrap().is_some());
    }
}
