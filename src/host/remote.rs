//! A blocking ipc-v0 client for a running `ansi serve`.
//!
//! One background thread owns the socket and the protocol session. The REPL
//! thread sends it requests one at a time and receives the responses back;
//! `event` notifications the server pushes between responses are queued
//! for the REPL to drain, which is how an attached turn is followed live.

use std::io::{BufRead, BufReader, Write as _};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::host::AgentProgress;
use ansi_ipc::{
    Action, InitializeParams, MAX_FRAME_BYTES, Message, Notification, PROTOCOL_VERSION,
    PeerIdentity, RequestId, Role, Session, ShutdownDirection,
};
use ansi_journal::Event;
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket};
use serde_json::{Map, Value};

const READ_SLICE: Duration = Duration::from_millis(50);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Reports a failed exchange with the server.
#[derive(Clone, Debug)]
pub struct RemoteError {
    message: String,
}

impl RemoteError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub(crate) fn from_display(error: impl std::fmt::Display) -> Self {
        Self::new(error.to_string())
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RemoteError {}

struct Command {
    method: String,
    params: Map<String, Value>,
    reply: Sender<Result<Value, RemoteError>>,
}

/// Talks ipc-v0 to a server's application socket.
pub struct IpcClient {
    commands: Sender<Command>,
    events: Receiver<Event>,
    progress: Receiver<AgentProgress>,
    instance_id: Option<String>,
    thread: Option<JoinHandle<()>>,
    timeout: Duration,
}

impl IpcClient {
    /// Connects to the socket and completes initialization as a client.
    ///
    /// # Errors
    ///
    /// Returns [`RemoteError`] when the socket cannot be reached or refuses
    /// the initialization.
    pub fn connect(path: &Path) -> Result<Self, RemoteError> {
        Self::connect_with_timeout(path, REQUEST_TIMEOUT)
    }

    /// Gives prompt hooks a shorter failure bound than interactive requests.
    pub(crate) fn connect_with_timeout(
        path: &Path,
        timeout: Duration,
    ) -> Result<Self, RemoteError> {
        let stream = connect_stream(path, timeout).map_err(|error| {
            RemoteError::new(format!("cannot connect to '{}': {error}", path.display()))
        })?;
        stream
            .set_read_timeout(Some(READ_SLICE))
            .map_err(|error| RemoteError::new(error.to_string()))?;
        let parameters = InitializeParams {
            protocol_versions: vec![PROTOCOL_VERSION],
            peer: PeerIdentity::new("ansi", env!("CARGO_PKG_VERSION")),
            roles: vec![Role::Client],
            event_types: None,
            methods: None,
            heartbeat_seconds: Some(10.0),
            max_in_flight: Some(8),
        };
        let mut session = Session::peer(parameters, ShutdownDirection::LocalSupervisesRemote);
        let actions = session
            .initialize(RequestId::from("initialize"))
            .map_err(|error| RemoteError::new(error.to_string()))?;
        let mut link = Link {
            session,
            reader: BufReader::new(
                stream
                    .try_clone()
                    .map_err(|error| RemoteError::new(error.to_string()))?,
            ),
            writer: stream,
            events: None,
            progress: None,
            timeout,
        };
        link.resolve(actions)?;
        let instance_id = link.session.initialization_result().and_then(|result| {
            result
                .config
                .get("instance_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let (commands, command_receiver) = mpsc::channel::<Command>();
        let (event_sender, events) = mpsc::sync_channel(256);
        link.events = Some(event_sender);
        let (progress_sender, progress) = mpsc::sync_channel(1024);
        link.progress = Some(progress_sender);
        let thread = thread::Builder::new()
            .name("ansi-ipc-client".to_owned())
            .spawn(move || link.run(command_receiver))
            .map_err(|error| RemoteError::new(error.to_string()))?;
        Ok(Self {
            commands,
            events,
            progress,
            instance_id,
            thread: Some(thread),
            timeout,
        })
    }

    /// Returns the server instance the socket identified itself as.
    #[must_use]
    pub fn instance_id(&self) -> Option<&str> {
        self.instance_id.as_deref()
    }

    /// Sends one request and waits for its result.
    ///
    /// # Errors
    ///
    /// Returns [`RemoteError`] when the server answers with an error, closes,
    /// or does not answer in time.
    pub fn request(&self, method: &str, params: Map<String, Value>) -> Result<Value, RemoteError> {
        let (reply, receiver) = mpsc::channel();
        self.commands
            .send(Command {
                method: method.to_owned(),
                params,
                reply,
            })
            .map_err(|_error| RemoteError::new("the server connection is closed"))?;
        match receiver.recv_timeout(self.timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(RemoteError::new(format!(
                "the server did not answer {method} in time"
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(RemoteError::new("the server connection is closed"))
            }
        }
    }

    /// Returns the run observations the server pushed since the last drain.
    pub fn drain_progress(&self) -> Vec<AgentProgress> {
        let mut progress = Vec::new();
        loop {
            match self.progress.try_recv() {
                Ok(update) => progress.push(update),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return progress,
            }
        }
    }

    /// Returns the events the server pushed since the last drain.
    pub fn drain_events(&self) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            match self.events.try_recv() {
                Ok(event) => events.push(event),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return events,
            }
        }
    }
}

fn connect_stream(path: &Path, timeout: Duration) -> std::io::Result<UnixStream> {
    let deadline = std::time::Instant::now() + timeout;
    let address = UnixAddr::new(path)?;
    let socket = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::empty(),
        None,
    )?;
    fcntl(&socket, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let stream = UnixStream::from(socket);
    stream.set_nonblocking(true)?;
    match connect(stream.as_raw_fd(), &address) {
        Ok(()) => {}
        Err(Errno::EINPROGRESS | Errno::EINTR) => loop {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the server did not accept the connection in time",
                ));
            };
            let mut descriptors = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
            let timeout = PollTimeout::try_from(remaining).unwrap_or(PollTimeout::MAX);
            match poll(&mut descriptors, timeout) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {
                    if let Some(error) = stream.take_error()? {
                        return Err(error);
                    }
                    stream.peer_addr()?;
                    break;
                }
            }
        },
        Err(error) => return Err(error.into()),
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        let (reply, _receiver) = mpsc::channel();
        let _sent = self.commands.send(Command {
            method: "shutdown".to_owned(),
            params: {
                let mut params = Map::new();
                params.insert(
                    "reason".to_owned(),
                    Value::String("client exiting".to_owned()),
                );
                params
            },
            reply,
        });
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

/// The socket, the protocol session, and where pushed events go.
struct Link {
    session: Session,
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    events: Option<SyncSender<Event>>,
    progress: Option<SyncSender<AgentProgress>>,
    timeout: Duration,
}

impl Link {
    fn run(mut self, commands: Receiver<Command>) {
        loop {
            match commands.try_recv() {
                Ok(command) => {
                    let result = self.exchange(&command.method, command.params);
                    let closed = result.is_err() && command.method == "shutdown";
                    let _sent = command.reply.send(result);
                    if command.method == "shutdown" || closed {
                        return;
                    }
                }
                Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }
            match self.read_message(std::time::Instant::now() + self.timeout) {
                Ok(Some(message)) => {
                    let actions = self.session.receive(message);
                    if self.handle_idle_actions(actions).is_err() {
                        return;
                    }
                }
                Ok(None) => {}
                Err(_closed) => return,
            }
        }
    }

    fn exchange(&mut self, method: &str, params: Map<String, Value>) -> Result<Value, RemoteError> {
        let id = RequestId::from(uuid::Uuid::new_v4().to_string());
        let actions = self
            .session
            .send_request(id, method, params)
            .map_err(|error| RemoteError::new(error.to_string()))?;
        self.resolve(actions)
    }

    /// Drives actions until the pending request resolves.
    fn resolve(&mut self, actions: Vec<Action>) -> Result<Value, RemoteError> {
        let mut actions = std::collections::VecDeque::from(actions);
        let deadline = std::time::Instant::now() + self.timeout;
        loop {
            while let Some(action) = actions.pop_front() {
                match action {
                    Action::Send(message) => self.write_message(&message, deadline)?,
                    Action::RequestResolved(resolved) => {
                        return resolved.outcome.map_err(|error| {
                            RemoteError::new(format!("{} ({})", error.message, error.code))
                        });
                    }
                    Action::Violation(error) => return Err(RemoteError::new(error.to_string())),
                    Action::Close { reason } => {
                        return Err(RemoteError::new(
                            reason.unwrap_or_else(|| "the server closed the connection".to_owned()),
                        ));
                    }
                    Action::HandleRequest(request) => {
                        return Err(RemoteError::new(format!(
                            "unexpected request {:?} from the server",
                            request.method
                        )));
                    }
                    Action::HandleNotification(notification) => {
                        self.forward_notification(notification);
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(RemoteError::new("the server did not answer in time"));
            }
            match self.read_message(deadline)? {
                Some(message) => {
                    for action in self.session.receive(message) {
                        actions.push_back(action);
                    }
                }
                None => continue,
            }
        }
    }

    fn handle_idle_actions(&mut self, actions: Vec<Action>) -> Result<(), RemoteError> {
        for action in actions {
            match action {
                Action::Send(message) => {
                    self.write_message(&message, std::time::Instant::now() + self.timeout)?;
                }
                Action::HandleNotification(notification) => {
                    self.forward_notification(notification);
                }
                Action::RequestResolved(_resolved) => {}
                Action::Violation(error) => return Err(RemoteError::new(error.to_string())),
                Action::Close { reason: _reason } => {
                    return Err(RemoteError::new("the server closed the connection"));
                }
                Action::HandleRequest(_request) => {}
            }
        }
        Ok(())
    }

    fn forward_notification(&self, notification: Notification) {
        match notification.method.as_str() {
            "event" => {
                let Some(events) = &self.events else {
                    return;
                };
                let Some(event) = notification.params.get("event") else {
                    return;
                };
                if let Ok(event) = serde_json::from_value::<Event>(event.clone()) {
                    let _sent = events.try_send(event);
                }
            }
            "ansi.progress" => {
                let Some(progress) = &self.progress else {
                    return;
                };
                let Some(update) = notification.params.get("progress") else {
                    return;
                };
                if let Ok(update) = serde_json::from_value::<AgentProgress>(update.clone()) {
                    let _sent = progress.try_send(update);
                }
            }
            _other => {}
        }
    }

    fn write_message(
        &mut self,
        message: &Message,
        deadline: std::time::Instant,
    ) -> Result<(), RemoteError> {
        let frame = format!("{}\n", message.to_json());
        let mut remaining = frame.as_bytes();
        while !remaining.is_empty() {
            let Some(timeout) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err(RemoteError::new("the server did not answer in time"));
            };
            self.writer
                .set_write_timeout(Some(timeout.min(READ_SLICE)))
                .map_err(|error| RemoteError::new(error.to_string()))?;
            match self.writer.write(remaining) {
                Ok(0) => return Err(RemoteError::new("the server closed the connection")),
                Ok(written) => remaining = &remaining[written..],
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(RemoteError::new(error.to_string())),
            }
        }
        Ok(())
    }

    /// Reads one frame, or none when the read slice elapsed with no data.
    fn read_message(
        &mut self,
        deadline: std::time::Instant,
    ) -> Result<Option<Message>, RemoteError> {
        let mut line = Vec::new();
        loop {
            let Some(timeout) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err(RemoteError::new("the server did not answer in time"));
            };
            self.reader
                .get_ref()
                .set_read_timeout(Some(timeout.min(READ_SLICE)))
                .map_err(|error| RemoteError::new(error.to_string()))?;
            let buffer = match self.reader.fill_buf() {
                Ok(buffer) => buffer,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut =>
                {
                    if line.is_empty() {
                        return Ok(None);
                    }
                    continue;
                }
                Err(error) => return Err(RemoteError::new(error.to_string())),
            };
            if buffer.is_empty() {
                return Err(RemoteError::new("the server closed the connection"));
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let data_length = newline.unwrap_or(buffer.len());
            if data_length > MAX_FRAME_BYTES.saturating_sub(line.len()) {
                return Err(RemoteError::new("the server sent an oversized frame"));
            }
            line.extend_from_slice(&buffer[..data_length]);
            let consumed = newline.map_or(buffer.len(), |index| index + 1);
            self.reader.consume(consumed);
            if newline.is_some() {
                break;
            }
        }
        let line =
            std::str::from_utf8(&line).map_err(|error| RemoteError::new(error.to_string()))?;
        Message::parse_str(line)
            .map(Some)
            .map_err(|error| RemoteError::new(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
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
        }).as_object().unwrap().clone();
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
}
