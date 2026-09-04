//! A blocking ipc-v0 client for a running `ansi serve`.
//!
//! One background thread owns the socket and the protocol session. The REPL
//! thread sends it requests one at a time and receives the responses back;
//! `event` notifications the server pushes between responses are queued
//! for the REPL to drain, which is how an attached turn is followed live.

use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ansi_ipc::{
    Action, InitializeParams, MAX_FRAME_BYTES, Message, PROTOCOL_VERSION, PeerIdentity, RequestId,
    Role, Session, ShutdownDirection,
};
use ansi_journal::Event;
use serde_json::{Map, Value};

const READ_SLICE: Duration = Duration::from_millis(50);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Reports a failed exchange with the server.
#[derive(Clone, Debug)]
pub struct RemoteError {
    message: String,
}

impl RemoteError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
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
    instance_id: Option<String>,
    thread: Option<JoinHandle<()>>,
}

impl IpcClient {
    /// Connects to the socket and completes initialization as a client.
    ///
    /// # Errors
    ///
    /// Returns [`RemoteError`] when the socket cannot be reached or refuses
    /// the initialization.
    pub fn connect(path: &Path) -> Result<Self, RemoteError> {
        let stream = UnixStream::connect(path).map_err(|error| {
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
        let (event_sender, events) = mpsc::channel();
        link.events = Some(event_sender);
        let thread = thread::Builder::new()
            .name("ansi-ipc-client".to_owned())
            .spawn(move || link.run(command_receiver))
            .map_err(|error| RemoteError::new(error.to_string()))?;
        Ok(Self {
            commands,
            events,
            instance_id,
            thread: Some(thread),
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
        match receiver.recv_timeout(REQUEST_TIMEOUT) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(RemoteError::new(format!(
                "the server did not answer {method} in time"
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(RemoteError::new("the server connection is closed"))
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
    events: Option<Sender<Event>>,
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
            match self.read_message() {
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
        let deadline = std::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            while let Some(action) = actions.pop_front() {
                match action {
                    Action::Send(message) => self.write_message(&message)?,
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
                        self.forward_notification(notification.params);
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(RemoteError::new("the server did not answer in time"));
            }
            match self.read_message()? {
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
                Action::Send(message) => self.write_message(&message)?,
                Action::HandleNotification(notification) => {
                    self.forward_notification(notification.params);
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

    fn forward_notification(&self, params: Map<String, Value>) {
        let Some(events) = &self.events else {
            return;
        };
        let Some(event) = params.get("event") else {
            return;
        };
        if let Ok(event) = serde_json::from_value::<Event>(event.clone()) {
            let _sent = events.send(event);
        }
    }

    fn write_message(&mut self, message: &Message) -> Result<(), RemoteError> {
        self.writer
            .write_all(message.to_json().as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush())
            .map_err(|error| RemoteError::new(error.to_string()))
    }

    /// Reads one frame, or none when the read slice elapsed with no data.
    fn read_message(&mut self) -> Result<Option<Message>, RemoteError> {
        let mut line = Vec::new();
        loop {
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
