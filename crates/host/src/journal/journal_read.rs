//! Read-only journal access shared by the runtime and its frontends.
//!
//! The runtime reads the journal through dispatch connections. A frontend
//! never opens the store: it reads the same things through the files at the
//! namespace's root, and the [`RootClient`](crate::RootClient) implements
//! this trait over them, so the same projections work over a forwarded
//! socket on another machine. The runtime answers those files from
//! a shared pool of read-only connections (`SharedReaders`) that never waits
//! behind the runtime actor's mailbox.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use ansi_dispatch::{Attempt, Dispatch, DispatchError, QueueItem, QueueItemId, Session, SessionId};
use ansi_journal::{Event, EventFilter};
use ansi_substrate::Object;

use crate::runtime::RuntimeError;

/// The journal reads a frontend needs, independent of where the store lives.
pub trait JournalRead {
    /// Lists events matching `filter` in cursor order.
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError>;
    /// Returns one event by id.
    fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError>;
    /// Lists every queue item.
    fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError>;
    /// Lists one session's queue items in queue order; an unknown or
    /// malformed session has none.
    fn session_queue_items(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError>;
    /// Returns one queue item by id.
    fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError>;
    /// Lists every attempt.
    fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError>;
    /// Lists one queue item's attempts in attempt order.
    fn attempts_for(&self, id: &QueueItemId) -> Result<Vec<Attempt>, DispatchError> {
        let mut attempts: Vec<Attempt> = self
            .list_attempts()?
            .into_iter()
            .filter(|attempt| attempt.queue_item_id() == id)
            .collect();
        attempts.sort_by_key(Attempt::attempt_number);
        Ok(attempts)
    }
    /// Lists session projections.
    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError>;
    /// Returns one session projection.
    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError>;
    /// Returns one retained trace object by address.
    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError>;
}

impl JournalRead for Dispatch {
    fn list_events(&self, filter: &EventFilter) -> Result<Vec<Event>, DispatchError> {
        Dispatch::list_events(self, filter)
    }

    fn get_event(&self, event_id: &str) -> Result<Option<Event>, DispatchError> {
        Dispatch::get_event(self, event_id)
    }

    fn list_queue_items(&self) -> Result<Vec<QueueItem>, DispatchError> {
        Dispatch::list_queue_items(self)
    }

    fn session_queue_items(&self, session: &str) -> Result<Vec<QueueItem>, DispatchError> {
        let Ok(session) = session.parse::<SessionId>() else {
            return Ok(Vec::new());
        };
        Dispatch::list_session_queue_items(self, &session)
    }

    fn queue_item(&self, id: &QueueItemId) -> Result<Option<QueueItem>, DispatchError> {
        Dispatch::queue_item(self, id)
    }

    fn list_attempts(&self) -> Result<Vec<Attempt>, DispatchError> {
        Dispatch::list_attempts(self)
    }

    fn attempts_for(&self, id: &QueueItemId) -> Result<Vec<Attempt>, DispatchError> {
        Dispatch::list_attempts_for_queue_item(self, id)
    }

    fn list_sessions(&self) -> Result<Vec<Session>, DispatchError> {
        Dispatch::list_sessions(self)
    }

    fn session_status(&self, session_id: &SessionId) -> Result<Session, DispatchError> {
        Dispatch::session_status(self, session_id)
    }

    fn trace_object(&self, identifier: &str) -> Result<Option<Object>, DispatchError> {
        Dispatch::trace_object(self, identifier)
    }
}

/// How many idle read-only connections [`SharedReaders`] keeps for reuse.
const IDLE_READERS: usize = 4;

/// Read-only connections shared by every session directory of one runtime.
///
/// A read borrows a connection on the calling thread and returns it, so a
/// directory walked once does not keep a connection of its own for the life
/// of the process; a burst opens more and keeps a few idle.
pub(crate) struct SharedReaders {
    database: PathBuf,
    idle: Mutex<Vec<Dispatch>>,
}

impl SharedReaders {
    pub(crate) fn new(database: PathBuf) -> Self {
        Self {
            database,
            idle: Mutex::default(),
        }
    }

    /// Runs `read` on an idle connection, or a fresh one when none is idle.
    ///
    /// # Errors
    ///
    /// Returns the store's error when no connection can be opened, or `read`'s.
    pub(crate) fn read<T>(&self, read: impl FnOnce(&Dispatch) -> io::Result<T>) -> io::Result<T> {
        let connection = self.checkout().map_err(io::Error::other)?;
        let result = read(&connection);
        self.checkin(connection);
        result
    }

    /// Runs `read` on an idle connection, or a fresh one when none is idle,
    /// mapping open failures to [`RuntimeError`].
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError`] when no read-only connection can be opened.
    pub(crate) fn read_runtime<T>(
        &self,
        read: impl FnOnce(&Dispatch) -> T,
    ) -> Result<T, RuntimeError> {
        let connection = self
            .checkout()
            .map_err(|error| RuntimeError::new(format!("cannot open a journal reader: {error}")))?;
        let result = read(&connection);
        self.checkin(connection);
        Ok(result)
    }

    fn checkout(&self) -> Result<Dispatch, DispatchError> {
        let idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop();
        match idle {
            Some(connection) => Ok(connection),
            None => Dispatch::open_read_only_waiting(&self.database),
        }
    }

    fn checkin(&self, connection: Dispatch) {
        let mut idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if idle.len() < IDLE_READERS {
            idle.push(connection);
        }
    }
}
