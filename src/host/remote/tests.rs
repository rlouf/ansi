use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::time::Instant;

use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, UnixAddr, connect, listen, socket,
};
use serde_json::json;

use super::*;

#[test]
fn short_ipc_deadline_bounds_a_full_connection_backlog() {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();
    listen(&listener, Backlog::new(1).unwrap()).unwrap();
    let address = UnixAddr::new(&path).unwrap();
    let mut connections = Vec::new();
    let mut full = false;
    for _ in 0..128 {
        let stream = UnixStream::from(
            socket(
                AddressFamily::Unix,
                SockType::Stream,
                SockFlag::empty(),
                None,
            )
            .unwrap(),
        );
        stream.set_nonblocking(true).unwrap();
        let result = connect(stream.as_raw_fd(), &address);
        connections.push(stream);
        if result.is_err() {
            full = true;
            break;
        }
    }
    assert!(full, "the fixture must fill the listener backlog");
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let _result = stopped.recv_timeout(Duration::from_secs(2));
        drop(listener);
        drop(connections);
    });
    let started = Instant::now();
    let result = IpcClient::connect_with_timeout(&path, Duration::from_millis(100));
    let elapsed = started.elapsed();
    let _result = stop.send(());
    server.join().unwrap();

    assert!(result.is_err());
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

#[test]
fn short_ipc_deadline_bounds_an_incomplete_initialization_frame() {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        stream.write_all(b"{\"jsonrpc\":").unwrap();
        let _result = stopped.recv_timeout(Duration::from_secs(2));
    });
    let started = Instant::now();
    let result = IpcClient::connect_with_timeout(&path, Duration::from_millis(100));
    let elapsed = started.elapsed();
    stop.send(()).unwrap();
    server.join().unwrap();

    assert!(result.is_err());
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

#[test]
fn short_ipc_deadline_bounds_an_incomplete_reply_and_client_cleanup() {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        initialize_client(&mut reader, &mut stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let request: Value = serde_json::from_str(&request).unwrap();
        stream.write_all(b"{\"jsonrpc\":").unwrap();
        let _result = stopped.recv_timeout(Duration::from_secs(2));
        request
    });
    let client = IpcClient::connect_with_timeout(&path, Duration::from_millis(100)).unwrap();
    let parameters = json!({
        "type": "ansi.shell.command",
        "payload": {"command": "printf 'hé\\n'\nfalse", "cwd": "/path with spaces", "exit_code": 1},
        "idempotency_key": "shell-command:binding:1:completed",
        "session_id": "session-1",
    })
    .as_object()
    .unwrap()
    .clone();
    let started = Instant::now();
    let result = client.request("events.publish", parameters.clone());
    drop(client);
    let elapsed = started.elapsed();
    stop.send(()).unwrap();
    let request = server.join().unwrap();

    assert!(result.is_err());
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    assert_eq!(request["params"], Value::Object(parameters));
}

#[test]
fn short_ipc_deadline_bounds_a_peer_that_stops_reading() {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (stop, stopped) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        initialize_client(&mut reader, &mut stream);
        let _result = stopped.recv_timeout(Duration::from_secs(2));
    });
    let client = IpcClient::connect_with_timeout(&path, Duration::from_millis(100)).unwrap();
    let parameters = json!({
        "type": "ansi.shell.command",
        "payload": {"command": "x".repeat(48 * 1024)},
    })
    .as_object()
    .unwrap()
    .clone();
    let started = Instant::now();
    let result = client.request("events.publish", parameters);
    drop(client);
    let elapsed = started.elapsed();
    stop.send(()).unwrap();
    server.join().unwrap();

    let error = result.unwrap_err().to_string();
    assert!(error.contains("in time"), "{error}");
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

#[test]
fn short_ipc_deadline_accepts_fragmented_successful_replies() {
    let directory = tempfile::TempDir::new().unwrap();
    let path = directory.path().join("ipc.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        initialize_client(&mut reader, &mut stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let request: Value = serde_json::from_str(&request).unwrap();
        let response = format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "id": request["id"], "result": {"accepted": true}})
        );
        let split = response.len() / 2;
        stream.write_all(&response.as_bytes()[..split]).unwrap();
        thread::sleep(Duration::from_millis(20));
        stream.write_all(&response.as_bytes()[split..]).unwrap();
    });
    let client = IpcClient::connect_with_timeout(&path, Duration::from_millis(250)).unwrap();
    let result = client
        .request(
            "events.publish",
            json!({"type": "ansi.shell.command", "payload": {}})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    drop(client);
    server.join().unwrap();

    assert_eq!(result, json!({"accepted": true}));
}

fn initialize_client(reader: &mut BufReader<UnixStream>, writer: &mut UnixStream) {
    let mut request = String::new();
    reader.read_line(&mut request).unwrap();
    let request: Value = serde_json::from_str(&request).unwrap();
    writeln!(
        writer,
        "{}",
        json!({
            "jsonrpc": "2.0", "id": request["id"], "result": {
                "protocol_version": PROTOCOL_VERSION,
                "runtime": {"name": "capture-fixture", "version": "0"},
                "roles": ["client"], "config": {"instance_id": "fixture"},
                "heartbeat_seconds": 10.0, "max_in_flight": 8,
            },
        })
    )
    .unwrap();
}

fn pushed_event(cursor: u64) -> Event {
    Event {
        id: format!("evt-{cursor}"),
        event_type: "test.event".to_owned(),
        source: "test".to_owned(),
        payload: Map::new(),
        idempotency_key: None,
        caused_by: None,
        session_id: Some("session-1".to_owned()),
        run_id: None,
        turn_id: None,
        timestamp_ms: 0,
        cursor: Some(cursor),
    }
}

fn push_cursors(pushes: &[EventPush]) -> Vec<Option<u64>> {
    pushes
        .iter()
        .map(|push| match push {
            EventPush::Event(event) => event.cursor,
            EventPush::Gap { after_cursor } => *after_cursor,
        })
        .collect()
}

#[test]
fn a_full_event_buffer_yields_a_gap_naming_the_last_delivered_cursor() {
    let (events, drained) = mpsc::sync_channel(2);
    let (progress, _progress) = mpsc::sync_channel(1);
    let mut pushes = PushBuffers::new(events, progress);
    for cursor in 1..=4 {
        pushes.push_event(pushed_event(cursor));
    }

    let first: Vec<EventPush> = drained.try_iter().collect();
    assert!(matches!(
        first[..],
        [EventPush::Event(_), EventPush::Event(_)]
    ));
    assert_eq!(push_cursors(&first), [Some(1), Some(2)]);

    pushes.push_event(pushed_event(5));
    let second: Vec<EventPush> = drained.try_iter().collect();
    assert!(matches!(
        second[..],
        [EventPush::Gap { .. }, EventPush::Event(_)]
    ));
    assert_eq!(push_cursors(&second), [Some(2), Some(5)]);
}

#[test]
fn a_server_gap_reaches_both_streams_before_later_pushes() {
    let (events, drained_events) = mpsc::sync_channel(4);
    let (progress, drained_progress) = mpsc::sync_channel(4);
    let mut pushes = PushBuffers::new(events, progress);
    pushes.push_event(pushed_event(7));
    pushes.server_gap();
    pushes.push_event(pushed_event(9));

    let events: Vec<EventPush> = drained_events.try_iter().collect();
    assert!(matches!(
        events[..],
        [
            EventPush::Event(_),
            EventPush::Gap { .. },
            EventPush::Event(_)
        ]
    ));
    assert_eq!(push_cursors(&events), [Some(7), Some(7), Some(9)]);
    let progress: Vec<ProgressPush> = drained_progress.try_iter().collect();
    assert!(matches!(progress[..], [ProgressPush::Gap]));
}
