//! An async ipc-v0 client for the control socket of a running server.

use std::collections::VecDeque;
use std::path::Path;

use ansi_ipc::{
    Action, InitializeParams, MAX_FRAME_BYTES, Message, PROTOCOL_VERSION, PeerIdentity, RequestId,
    Role, Session, ShutdownDirection,
};
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::remote::RemoteError;
use super::{ActiveProjectStatus, RuntimeStatus};

const ENDPOINT_CLOSED: &str = "the endpoint closed before answering";

/// An async ipc-v0 client for the control socket of a running `ansi serve`.
///
/// Unlike [`IpcClient`](super::IpcClient), it answers one request at a time
/// on the caller's runtime and never follows events; `ansi status` and
/// `ansi stop` use it to verify the instance, ping, and shut down.
pub(crate) struct ControlClient {
    session: Session,
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    next_id: u64,
}

impl ControlClient {
    pub(crate) async fn connect(path: &Path) -> Result<Self, RemoteError> {
        let stream = UnixStream::connect(path).await.map_err(|error| {
            RemoteError::new(format!("cannot connect to '{}': {error}", path.display()))
        })?;
        let (reader, writer) = stream.into_split();
        let parameters = InitializeParams {
            protocol_versions: vec![PROTOCOL_VERSION],
            peer: PeerIdentity::new("ansi", env!("CARGO_PKG_VERSION")),
            roles: vec![Role::Client],
            event_types: None,
            methods: None,
            heartbeat_seconds: Some(10.0),
            max_in_flight: Some(8),
        };
        let mut client = Self {
            session: Session::peer(parameters, ShutdownDirection::LocalSupervisesRemote),
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
        };
        let actions = client
            .session
            .initialize(RequestId::from("initialize"))
            .map_err(RemoteError::from_display)?;
        client.resolve(actions).await?;
        Ok(client)
    }

    pub(crate) fn verify_instance(&self, expected: &str) -> Result<(), RemoteError> {
        let result = self
            .session
            .initialization_result()
            .ok_or_else(|| RemoteError::new("the endpoint did not initialize"))?;
        let actual = result.config.get("instance_id").and_then(Value::as_str);
        if actual != Some(expected) {
            return Err(RemoteError::new(
                "the endpoint belongs to a different runtime instance",
            ));
        }
        Ok(())
    }

    pub(crate) async fn ping(&mut self) -> Result<(), RemoteError> {
        let actions = self.request("ping", Map::new())?;
        self.resolve(actions).await.map(|_result| ())
    }

    pub(crate) async fn active_project(&mut self) -> Result<ActiveProjectStatus, RemoteError> {
        let actions = self.request("agents.list", Map::new())?;
        let response = self.resolve(actions).await?;
        serde_json::from_value(response).map_err(|error| {
            RemoteError::new(format!(
                "the runtime returned an invalid agent list: {error}"
            ))
        })
    }

    pub(crate) async fn runtime_status(&mut self) -> Result<RuntimeStatus, RemoteError> {
        let actions = self.request("runtime.status", Map::new())?;
        let response = self.resolve(actions).await?;
        serde_json::from_value(response).map_err(|error| {
            RemoteError::new(format!("the runtime returned an invalid status: {error}"))
        })
    }

    pub(crate) async fn shutdown(&mut self) -> Result<(), RemoteError> {
        let mut parameters = Map::new();
        parameters.insert("reason".to_owned(), Value::String("ansi stop".to_owned()));
        let actions = self.request("shutdown", parameters)?;
        match self.resolve(actions).await {
            Ok(_result) => Ok(()),
            Err(error) if error.to_string() == ENDPOINT_CLOSED => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn request(
        &mut self,
        method: &str,
        parameters: Map<String, Value>,
    ) -> Result<Vec<Action>, RemoteError> {
        let id = RequestId::from(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        self.session
            .send_request(id, method, parameters)
            .map_err(RemoteError::from_display)
    }

    async fn resolve(&mut self, actions: Vec<Action>) -> Result<Value, RemoteError> {
        let mut actions = VecDeque::from(actions);
        loop {
            while let Some(action) = actions.pop_front() {
                match action {
                    Action::Send(message) => self.write_message(&message).await?,
                    Action::RequestResolved(resolved) => {
                        return resolved.outcome.map_err(|error| {
                            RemoteError::new(format!(
                                "request failed ({}): {}",
                                error.code, error.message
                            ))
                        });
                    }
                    Action::Violation(error) => return Err(RemoteError::from_display(error)),
                    Action::Close { reason } => {
                        return Err(RemoteError::new(
                            reason.unwrap_or_else(|| "the endpoint closed".to_owned()),
                        ));
                    }
                    Action::HandleRequest(request) => {
                        return Err(RemoteError::new(format!(
                            "unexpected request {:?}",
                            request.method
                        )));
                    }
                    Action::HandleNotification(notification) => {
                        return Err(RemoteError::new(format!(
                            "unexpected notification {:?}",
                            notification.method
                        )));
                    }
                }
            }
            let message = self.read_message().await?;
            for action in self.session.receive(message) {
                actions.push_back(action);
            }
        }
    }

    async fn write_message(&mut self, message: &Message) -> Result<(), RemoteError> {
        self.writer
            .write_all(message.to_json().as_bytes())
            .await
            .map_err(RemoteError::from_display)?;
        self.writer
            .write_all(b"\n")
            .await
            .map_err(RemoteError::from_display)?;
        self.writer.flush().await.map_err(RemoteError::from_display)
    }

    async fn read_message(&mut self) -> Result<Message, RemoteError> {
        let mut line = Vec::new();
        loop {
            let buffer = self
                .reader
                .fill_buf()
                .await
                .map_err(RemoteError::from_display)?;
            if buffer.is_empty() {
                return Err(RemoteError::new(ENDPOINT_CLOSED));
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let data_length = newline.unwrap_or(buffer.len());
            let remaining = MAX_FRAME_BYTES.saturating_sub(line.len());
            if data_length > remaining {
                return Err(RemoteError::new("the endpoint sent an oversized frame"));
            }
            line.extend_from_slice(&buffer[..data_length]);
            let consumed = newline.map_or(buffer.len(), |index| index + 1);
            self.reader.consume(consumed);
            if newline.is_some() {
                break;
            }
        }
        let line = std::str::from_utf8(&line).map_err(RemoteError::from_display)?;
        Message::parse_str(line).map_err(RemoteError::from_display)
    }
}
