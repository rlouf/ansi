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

use ansi_dispatch::{Dispatch, DispatchError};

use crate::runtime::RuntimeError;

pub use ansi_session::JournalRead;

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
