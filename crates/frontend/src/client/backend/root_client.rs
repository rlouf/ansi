//! A client attached at the root of a runtime's namespace, and the journal
//! reads it answers from the files there.
//!
//! One event is `journal/events/ID`, one object `journal/objects/ID`, one
//! queue item `journal/queue/ID/item.json` with its `attempts` beside it, one
//! session `sessions/ID/session.json` with its `turns/N/item.json`; the
//! collections are directories to list. Journal controls answer filtered
//! event reads and supply turn metadata for a page of events.

use std::path::Path;

use ansi_client::Namespace;
use ansi_dispatch::{Attempt, DispatchError, QueueItem, QueueItemId, Session, SessionId};
use ansi_journal::{Event, EventFilter};
use ansi_substrate::Object;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::BackendError;
use crate::journal_read::{JournalRead, ObservationContext, ObservationWindow};
use crate::session_index::SessionIndexEntry;

/// A connection attached at the namespace's root, where the runtime's
/// journal and project files are. One request at a time, from any thread.
pub struct RootClient(Namespace);

impl RootClient {
    /// Attaches at the root of the namespace served at `namespace`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the socket refuses the connection.
    pub fn attach(namespace: &Path) -> Result<Self, BackendError> {
        Ok(Self(Namespace::attach(namespace, "")?))
    }

    /// Attaches at the root, giving up on any one reply that takes longer
    /// than `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the socket refuses the connection or a
    /// reply is late.
    pub fn attach_with_timeout(
        namespace: &Path,
        timeout: std::time::Duration,
    ) -> Result<Self, BackendError> {
        Ok(Self(Namespace::attach_with_timeout(
            namespace, "", timeout,
        )?))
    }

    /// Writes one JSON record to a control file and returns its raw reply.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] with the control file's refusal, or the
    /// transport's failure.
    pub fn call_raw(&self, path: &str, record: &Value) -> Result<Vec<u8>, BackendError> {
        Ok(self.0.call(path, record)?)
    }

    /// Writes one JSON record to a control file and returns its JSON reply.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] with the control file's refusal, or the
    /// transport's failure.
    pub fn call(&self, path: &str, record: &Value) -> Result<Value, BackendError> {
        let reply = self.call_raw(path, record)?;
        serde_json::from_slice(&reply)
            .map_err(|error| BackendError::new(format!("the runtime's reply is invalid: {error}")))
    }

    /// Reads one file's bytes.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the file cannot be read.
    pub fn read_raw(&self, path: &str) -> Result<Vec<u8>, BackendError> {
        Ok(self.0.read(path)?)
    }

    /// Reads one JSON file.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the file cannot be read or is not JSON.
    pub fn read(&self, path: &str) -> Result<Value, BackendError> {
        let bytes = self.read_raw(path)?;
        serde_json::from_slice(&bytes)
            .map_err(|error| BackendError::new(format!("the runtime's file is invalid: {error}")))
    }

    /// Lists a directory's entries.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the directory cannot be listed.
    pub fn list(&self, path: &str) -> Result<Vec<String>, BackendError> {
        Ok(self.0.list(path)?)
    }

    /// Reads `sessions/index`: every session the runtime records, one
    /// entry each, in one request.
    ///
    /// # Errors
    ///
    /// Returns [`BackendError`] when the index cannot be read.
    pub fn session_index(&self) -> Result<Vec<SessionIndexEntry>, BackendError> {
        let bytes = self.read_raw("sessions/index")?;
        Ok(self.records(&bytes, "sessions/index")?)
    }

    /// Reads one JSON file as a value, or none when there is no such file.
    fn optional<T: DeserializeOwned>(&self, path: &str) -> Result<Option<T>, DispatchError> {
        let bytes = match self.0.read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(transport(path, error)),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| transport(path, error))
    }

    /// Reads one JSON file that must exist.
    fn document<T: DeserializeOwned>(&self, path: &str) -> Result<T, DispatchError> {
        let bytes = self.0.read(path).map_err(|error| transport(path, error))?;
        serde_json::from_slice(&bytes).map_err(|error| transport(path, error))
    }

    /// Reads a file of JSON lines.
    fn records<T: DeserializeOwned>(
        &self,
        bytes: &[u8],
        path: &str,
    ) -> Result<Vec<T>, DispatchError> {
        bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).map_err(|error| transport(path, error)))
            .collect()
    }

    fn entries(&self, path: &str) -> Result<Vec<String>, DispatchError> {
        self.0.list(path).map_err(|error| transport(path, error))
    }
}

fn transport(path: &str, error: impl std::fmt::Display) -> DispatchError {
    DispatchError::Transport {
        detail: format!("{path}: {error}"),
    }
}

impl JournalRead for RootClient {
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError> {
        let filter =
            serde_json::to_value(filter).map_err(|error| transport("journal/query", error))?;
        let reply = self
            .call_raw("journal/query", &filter)
            .map_err(|error| transport("journal/query", error))?;
        self.records(&reply, "journal/query")
    }

    fn observation_context(
        &self,
        window: &ObservationWindow,
    ) -> Result<Option<ObservationContext>, DispatchError> {
        let path = "journal/observation";
        let request = serde_json::to_value(window).map_err(|error| transport(path, error))?;
        match self.0.call(path, &request) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| transport(path, error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(transport(path, error)),
        }
    }

    fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError> {
        self.optional(&format!("journal/events/{event_id}"))
    }

    fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError> {
        self.entries("journal/queue")?
            .iter()
            .map(|id| self.document(&format!("journal/queue/{id}/item.json")))
            .collect()
    }

    fn session_queue_items(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError> {
        let path = format!("sessions/{session}/turns");
        let mut numbers: Vec<usize> = match self.0.list(&path) {
            Ok(names) => names.iter().filter_map(|name| name.parse().ok()).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(transport(&path, error)),
        };
        numbers.sort_unstable();
        numbers
            .iter()
            .map(|number| self.document(&format!("{path}/{number}/item.json")))
            .collect()
    }

    fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError> {
        self.optional(&format!("journal/queue/{}/item.json", id.as_str()))
    }

    fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError> {
        let bytes = self
            .read_raw("journal/attempts")
            .map_err(|error| transport("journal/attempts", error))?;
        self.records(&bytes, "journal/attempts")
    }

    fn attempts_for(&self, id: &QueueItemId) -> Result<Vec<Attempt>, DispatchError> {
        let path = format!("journal/queue/{}/attempts", id.as_str());
        match self.0.read(&path) {
            Ok(bytes) => self.records(&bytes, &path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(transport(&path, error)),
        }
    }

    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError> {
        let mut sessions = Vec::new();
        for id in self.entries("sessions")? {
            if let Some(session) = self.optional(&format!("sessions/{id}/session.json"))? {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError> {
        self.document(&format!("sessions/{}/session.json", session_id.as_str()))
    }

    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError> {
        self.optional(&format!("journal/objects/{identifier}"))
    }
}
