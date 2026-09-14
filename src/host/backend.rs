//! Where an interactive session's turns run: in this process or on a server.
//!
//! The interactive host asks the same questions either way: run a turn,
//! cancel it, append a fact, read the journal, tell me what happened since I
//! last asked. Locally the runtime actor answers through its own dispatch
//! connection; attached, writes go over ipc-v0 to the server and reads open
//! the shared database directly, which is the same file the server writes.

use std::path::Path;
use std::str::FromStr;

use super::journal_read::{JournalRead, RemoteJournal};
use crate::interpreter::SkillSummary;
use ansi_agent::Observation;
use ansi_dispatch::{
    CancellationIdentities, DispatchError, QueueItemId, RunId, RuntimeEventIdentity, SessionId,
    SessionMessageIdentities, SessionMessageRequest,
};
use ansi_journal::Event;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::host::remote::{IpcClient, RemoteError};
use crate::host::{Runtime, RuntimeError};

/// What a running turn reports back while it runs.
pub enum TurnProgress {
    /// A live observation from the runner in this process.
    Observation(Observation),
    /// A journal event the server committed and pushed.
    Event(Event),
}

/// One submitted turn, as the backend identifies it.
pub struct SubmittedTurn {
    /// The queue item the turn became.
    pub queue_item_id: QueueItemId,
    /// The run id the message requested; the attempt may mint another.
    pub run_id: String,
}

/// Runs turns locally or on a server.
pub enum Backend {
    /// The runtime actor lives in this process.
    Local(Runtime),
    /// A server owns the runtime; this process talks ipc-v0 only and never
    /// opens the store.
    Remote {
        /// The socket client.
        client: IpcClient,
        /// The server's instance id, for error messages.
        instance_id: String,
    },
}

/// Reports a backend failure.
#[derive(Debug)]
pub struct BackendError(String);

impl std::fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

impl From<RuntimeError> for BackendError {
    fn from(error: RuntimeError) -> Self {
        Self(error.to_string())
    }
}

impl From<DispatchError> for BackendError {
    fn from(error: DispatchError) -> Self {
        Self(error.to_string())
    }
}

impl From<RemoteError> for BackendError {
    fn from(error: RemoteError) -> Self {
        Self(error.to_string())
    }
}

impl Backend {
    /// Attaches to the server at `socket`; every journal read goes through it.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the socket refuses the connection.
    pub fn attach(socket: &Path) -> Result<Self, BackendError> {
        let client = IpcClient::connect(socket)?;
        let instance_id = client.instance_id().unwrap_or("unknown").to_owned();
        Ok(Self::Remote {
            client,
            instance_id,
        })
    }

    /// Keeps metadata capture from waiting as long as an interactive client.
    pub(crate) fn attach_with_timeout(
        socket: &Path,
        timeout: std::time::Duration,
    ) -> Result<Self, BackendError> {
        let client = IpcClient::connect_with_timeout(socket, timeout)?;
        let instance_id = client.instance_id().unwrap_or("unknown").to_owned();
        Ok(Self::Remote {
            client,
            instance_id,
        })
    }

    /// Runs one read against the journal.
    ///
    /// Locally the runtime actor answers from its own dispatch connection;
    /// attached, every read inside `query` becomes a request to the server.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the runtime actor or the server is unavailable.
    pub fn query<T>(
        &self,
        query: impl FnOnce(&dyn JournalRead) -> Result<T, DispatchError> + Send + 'static,
    ) -> Result<T, BackendError>
    where
        T: Send + 'static,
    {
        match self {
            Self::Local(runtime) => Ok(runtime.query(move |dispatch| query(dispatch))??),
            Self::Remote {
                client,
                instance_id: _,
            } => Ok(query(&RemoteJournal::new(client))?),
        }
    }

    /// Loads a retained revision and the skills at its project root from the
    /// server, so an attached frontend needs neither the archive nor the
    /// workspace on its own disk.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] locally, where the caller owns the archive, or
    /// when the server does not retain the revision.
    pub fn fetch_revision(
        &self,
        revision_id: &str,
    ) -> Result<(super::ProjectRevision, Vec<SkillSummary>, Vec<String>), BackendError> {
        let Self::Remote { client, .. } = self else {
            return Err(BackendError(
                "a local runtime reads revisions from its own archive".to_owned(),
            ));
        };
        let mut params = Map::new();
        params.insert(
            "revision_id".to_owned(),
            Value::String(revision_id.to_owned()),
        );
        let result = client.request("ansi.project.revision", params)?;
        let decode = |field: &str| {
            result
                .get(field)
                .cloned()
                .ok_or_else(|| BackendError(format!("the server returned no {field}")))
        };
        let revision = serde_json::from_value(decode("revision")?)
            .map_err(|error| BackendError(format!("the server's revision is invalid: {error}")))?;
        let skills = serde_json::from_value(decode("skills")?)
            .map_err(|error| BackendError(format!("the server's skills are invalid: {error}")))?;
        let diagnostics = serde_json::from_value(decode("diagnostics")?).map_err(|error| {
            BackendError(format!("the server's diagnostics are invalid: {error}"))
        })?;
        Ok((revision, skills, diagnostics))
    }

    /// Retains `revision` where turns can pin it: a local runtime already
    /// shares the caller's archive, a server receives it over the socket.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the server rejects the revision.
    pub fn record_revision(&self, revision: &super::ProjectRevision) -> Result<(), BackendError> {
        let Self::Remote { client, .. } = self else {
            return Ok(());
        };
        let mut params = Map::new();
        params.insert(
            "revision".to_owned(),
            serde_json::to_value(revision).map_err(|error| BackendError(error.to_string()))?,
        );
        client.request("ansi.project.record", params)?;
        Ok(())
    }

    /// Queues one user message as a turn on `session`, run as `agent`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the message is rejected.
    pub fn submit_turn(
        &self,
        message: &str,
        agent: &ansi_manifest::AgentSpec,
        session: &str,
        revision_id: &str,
        context: &super::InvocationContext,
        frontend: &str,
    ) -> Result<SubmittedTurn, BackendError> {
        if !context.cwd().is_absolute() {
            return Err(BackendError("invocation cwd must be absolute".to_owned()));
        }
        let context =
            serde_json::to_value(context).map_err(|error| BackendError(error.to_string()))?;
        let Value::Object(mut context) = context else {
            return Err(BackendError(
                "invocation context must be an object".to_owned(),
            ));
        };
        context.insert("frontend_id".into(), Value::String(frontend.into()));
        match self {
            Self::Local(runtime) => {
                let run_id = format!("run-{}", Uuid::new_v4());
                let request = SessionMessageRequest::new(
                    message,
                    &agent.slug,
                    parse_id::<SessionId>(session)?,
                    revision_id,
                    parse_id::<RunId>(&run_id)?,
                )
                .with_context(context)
                .with_lock_keys(agent.locks.clone());
                let now = now_ms()?;
                let identities = SessionMessageIdentities::new(
                    runtime_identity(now)?,
                    runtime_identity(now)?,
                    runtime_identity(now)?,
                );
                let submitted = runtime.mutate(move |dispatch| {
                    dispatch.submit_session_message(&request, identities)
                })??;
                Ok(SubmittedTurn {
                    queue_item_id: submitted.queue_item_id().clone(),
                    run_id,
                })
            }
            Self::Remote {
                client,
                instance_id: _,
            } => {
                let started = {
                    let session = session.to_owned();
                    let mut items = RemoteJournal::new(client).list_queue_items()?;
                    items.retain(|item| {
                        item.session_id().map(SessionId::as_str) == Some(session.as_str())
                    });
                    !items.is_empty()
                };
                let mut params = Map::new();
                params.insert("message".to_owned(), Value::String(message.to_owned()));
                params.insert("context".to_owned(), Value::Object(context));
                params.insert(
                    "revision_id".to_owned(),
                    Value::String(revision_id.to_owned()),
                );
                params.insert("session_id".to_owned(), Value::String(session.to_owned()));
                let method = if started {
                    "session.send"
                } else {
                    params.insert("agent".to_owned(), Value::String(agent.slug.clone()));
                    "session.start"
                };
                let result = client.request(method, params)?;
                let queue_item_id = result
                    .get("queue_item_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BackendError("the server returned no queue item".to_owned()))?;
                let run_id = result
                    .get("run_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BackendError("the server returned no run id".to_owned()))?;
                Ok(SubmittedTurn {
                    queue_item_id: parse_id(queue_item_id)?,
                    run_id: run_id.to_owned(),
                })
            }
        }
    }

    /// Asks the runtime to stop one turn.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the cancellation is rejected.
    pub fn cancel_turn(&self, turn: &SubmittedTurn, session: &str) -> Result<(), BackendError> {
        match self {
            Self::Local(runtime) => {
                let item = turn.queue_item_id.clone();
                let session = session.to_owned();
                let now = now_ms()?;
                let identities =
                    CancellationIdentities::new(runtime_identity(now)?, runtime_identity(now)?);
                runtime.mutate(move |dispatch| {
                    dispatch.cancel_queue_item(
                        &item,
                        Some(&session),
                        Some("cancelled by the user"),
                        identities,
                    )
                })??;
                runtime.cancel_active_run(&turn.queue_item_id)?;
                Ok(())
            }
            Self::Remote {
                client,
                instance_id: _,
            } => {
                let params = json!({
                    "run_id": turn.run_id,
                    "session_id": session,
                    "reason": "cancelled by the user",
                })
                .as_object()
                .cloned()
                .unwrap_or_default();
                client.request("session.cancel", params)?;
                Ok(())
            }
        }
    }

    /// Appends one session fact: a fork marker, a captured shell, an interrupted call.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the append is rejected.
    pub fn append(&self, event: Event) -> Result<(), BackendError> {
        match self {
            Self::Local(runtime) => {
                runtime
                    .mutate(move |dispatch| crate::host::append_session_event(dispatch, event))??;
                Ok(())
            }
            Self::Remote {
                client,
                instance_id: _,
            } => {
                let params = json!({
                    "type": event.event_type,
                    "payload": event.payload,
                    "idempotency_key": event.idempotency_key,
                    "caused_by": event.caused_by,
                    "session_id": event.session_id,
                    "run_id": event.run_id,
                    "turn_id": event.turn_id,
                })
                .as_object()
                .cloned()
                .unwrap_or_default();
                client.request("events.publish", params)?;
                Ok(())
            }
        }
    }

    /// Returns a progress source for the turn about to be submitted.
    ///
    /// The source is created before the turn is submitted so nothing the
    /// turn produces is missed.
    #[must_use]
    pub fn progress(&self) -> ProgressSource {
        match self {
            Self::Local(runtime) => ProgressSource::Local(runtime.subscribe_progress()),
            Self::Remote {
                client,
                instance_id: _,
            } => ProgressSource::Remote {
                after: RemoteJournal::new(client)
                    .list_events(&ansi_journal::EventFilter {
                        newest_first: true,
                        limit: Some(1),
                        ..ansi_journal::EventFilter::default()
                    })
                    .ok()
                    .and_then(|events| events.first().and_then(|event| event.cursor))
                    .unwrap_or(0),
            },
        }
    }

    /// Drains what the turn reported since the last call.
    pub fn poll_progress(
        &self,
        source: &mut ProgressSource,
        queue_item_id: &QueueItemId,
    ) -> Vec<TurnProgress> {
        match (self, source) {
            (Self::Local(_runtime), ProgressSource::Local(receiver)) => {
                let mut progress = Vec::new();
                loop {
                    match receiver.try_recv() {
                        Ok(update) if update.queue_item_id == queue_item_id.as_str() => {
                            progress.push(TurnProgress::Observation(update.observation));
                        }
                        Ok(_other_run) => continue,
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_skipped)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
                        | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                            return progress;
                        }
                    }
                }
            }
            (
                Self::Remote {
                    client,
                    instance_id: _,
                },
                ProgressSource::Remote { after },
            ) => {
                let mut progress = Vec::new();
                let _notifications = client.drain_events();
                let dispatch = RemoteJournal::new(client);
                let session = dispatch
                    .queue_item(queue_item_id)
                    .ok()
                    .flatten()
                    .and_then(|item| item.session_id().map(|id| id.as_str().to_owned()));
                let Ok(batch) =
                    super::observation::read_events(&dispatch, session.as_deref(), *after)
                else {
                    return progress;
                };
                *after = batch.next;
                for event in batch.events {
                    progress.push(TurnProgress::Event(event));
                }
                progress
            }
            (Self::Local(_runtime), ProgressSource::Remote { .. }) => Vec::new(),
            (
                Self::Remote {
                    client: _,
                    instance_id: _,
                },
                ProgressSource::Local(_receiver),
            ) => Vec::new(),
        }
    }

    /// Stops the local runtime actor; a server keeps running.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the actor did not stop cleanly.
    pub fn shutdown(self) -> Result<(), BackendError> {
        match self {
            Self::Local(runtime) => Ok(runtime.shutdown()?),
            Self::Remote {
                client,
                instance_id: _,
            } => {
                drop(client);
                Ok(())
            }
        }
    }

    /// Describes the backend for the prompt header.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Local(_runtime) => "local".to_owned(),
            Self::Remote {
                client: _,
                instance_id,
            } => format!("attached to {instance_id}"),
        }
    }
}

/// Where a turn's progress comes from.
pub enum ProgressSource {
    /// The local runtime's observation broadcast.
    Local(tokio::sync::broadcast::Receiver<crate::host::AgentProgress>),
    /// The server's event notifications, read from the client.
    Remote {
        /// Replays durable events after reconnect without repeating earlier output.
        after: u64,
    },
}

fn parse_id<T: FromStr>(text: &str) -> Result<T, BackendError>
where
    T::Err: std::fmt::Display,
{
    T::from_str(text).map_err(|error| BackendError(error.to_string()))
}

fn now_ms() -> Result<i64, BackendError> {
    let duration = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| BackendError(error.to_string()))?;
    i64::try_from(duration.as_millis()).map_err(|error| BackendError(error.to_string()))
}

fn runtime_identity(now: i64) -> Result<RuntimeEventIdentity, BackendError> {
    RuntimeEventIdentity::new(format!("runtime_{}", Uuid::new_v4()), now)
        .map_err(|error| BackendError(error.to_string()))
}
