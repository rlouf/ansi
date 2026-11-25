//! Read-only executable directory served at `/agent/bin` inside a session's
//! 9P namespace when an agent (or its permitted skills) provides `bin/` helpers.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, RwLock};

use ansi_ninep::{Entry, Listing};

/// Dynamic directory listing of read-only executable (`0o555`) helpers.
pub(in crate::host) struct BinDirectory {
    entries: RwLock<BTreeMap<String, Arc<[u8]>>>,
}

impl BinDirectory {
    /// Creates a directory populated with `entries`.
    pub(in crate::host) fn new(entries: BTreeMap<String, Arc<[u8]>>) -> Self {
        Self {
            entries: RwLock::new(entries),
        }
    }

    /// Atomically replaces the visible executables for the next turn.
    pub(in crate::host) fn replace(&self, entries: BTreeMap<String, Arc<[u8]>>) -> io::Result<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_poison| io::Error::other("bin directory lock poisoned"))?;
        *guard = entries;
        Ok(())
    }
}

impl Listing for BinDirectory {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .entries
            .read()
            .map_err(|_poison| io::Error::other("bin directory lock poisoned"))?;
        Ok(guard
            .iter()
            .map(|(name, bytes)| (name.clone(), Entry::Executable(Arc::clone(bytes))))
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .entries
            .read()
            .map_err(|_poison| io::Error::other("bin directory lock poisoned"))?;
        Ok(guard
            .get(name)
            .map(|bytes| Entry::Executable(Arc::clone(bytes))))
    }
}
