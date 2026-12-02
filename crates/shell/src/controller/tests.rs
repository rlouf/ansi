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
            OsString::from("prepare-oci"),
            OsString::from("vmlinuz"),
            OsString::from("initramfs.cpio.gz"),
            OsString::from("staged-oci"),
            OsString::from("rootfs.raw"),
        ])
        .unwrap(),
        Invocation::PrepareOci {
            kernel: PathBuf::from("vmlinuz"),
            initrd: PathBuf::from("initramfs.cpio.gz"),
            oci_dir: PathBuf::from("staged-oci"),
            destination: PathBuf::from("rootfs.raw"),
        }
    );

    for arguments in [
        vec![OsString::from("unknown")],
        vec![OsString::from("prepare-oci")],
        vec![OsString::from("prepare-oci"), OsString::from("vmlinuz")],
        vec![
            OsString::from("prepare-oci"),
            OsString::from("vmlinuz"),
            OsString::from("initramfs.cpio.gz"),
            OsString::from("staged-oci"),
            OsString::from("rootfs.raw"),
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
