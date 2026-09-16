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

fn observation() -> AgentProgress {
    AgentProgress {
        queue_item_id: "qi-1".to_owned(),
        agent_slug: "interactive".to_owned(),
        session_id: "session-1".to_owned(),
        run_id: "run-1".to_owned(),
        observation: ansi_agent::Observation::TextDelta {
            text: "hi".to_owned(),
        },
    }
}

fn shape(pushes: &[Push]) -> Vec<String> {
    pushes
        .iter()
        .map(|push| match push {
            Push::Event(event) => format!("event {}", event.cursor.unwrap_or(0)),
            Push::Observation(_) => "observation".to_owned(),
            Push::Gap { after_cursor } => format!("gap {after_cursor:?}"),
        })
        .collect()
}

#[test]
fn a_full_buffer_yields_one_gap_naming_the_last_delivered_event() {
    let (pushes, drained) = mpsc::sync_channel(3);
    let mut buffer = PushBuffer::new(pushes);
    buffer.push(Push::Event(pushed_event(1)));
    buffer.push(Push::Observation(observation()));
    buffer.push(Push::Event(pushed_event(2)));
    buffer.push(Push::Observation(observation()));
    buffer.push(Push::Event(pushed_event(3)));

    let first: Vec<Push> = drained.try_iter().collect();
    assert_eq!(shape(&first), ["event 1", "observation", "event 2"]);

    buffer.push(Push::Event(pushed_event(4)));
    let second: Vec<Push> = drained.try_iter().collect();
    assert_eq!(shape(&second), ["gap Some(2)", "event 4"]);
}

#[test]
fn a_server_gap_lands_in_order_before_later_pushes() {
    let (pushes, drained) = mpsc::sync_channel(8);
    let mut buffer = PushBuffer::new(pushes);
    buffer.push(Push::Event(pushed_event(7)));
    buffer.server_gap();
    buffer.push(Push::Observation(observation()));
    buffer.push(Push::Event(pushed_event(9)));

    let all: Vec<Push> = drained.try_iter().collect();
    assert_eq!(
        shape(&all),
        ["event 7", "gap Some(7)", "observation", "event 9"]
    );
}
