//! Optional read-only `/agent/evidence` directory served over 9P during
//! `ansi learn` sessions (`friction.json` and `sessions/<id>.jsonl`).

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, RwLock};

use ansi_ninep::{Entry, Listing, View};

struct StaticBytes(Arc<[u8]>);

impl View for StaticBytes {
    fn read(&self) -> io::Result<Vec<u8>> {
        Ok(self.0.to_vec())
    }
}

struct SessionsDir {
    files: Arc<RwLock<BTreeMap<String, Arc<[u8]>>>>,
}

impl Listing for SessionsDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .files
            .read()
            .map_err(|_poison| io::Error::other("evidence sessions lock poisoned"))?;
        Ok(guard
            .iter()
            .filter_map(|(rel, bytes)| {
                rel.strip_prefix("sessions/").map(|name| {
                    (
                        name.to_owned(),
                        Entry::View(Arc::new(StaticBytes(Arc::clone(bytes)))),
                    )
                })
            })
            .collect())
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .files
            .read()
            .map_err(|_poison| io::Error::other("evidence sessions lock poisoned"))?;
        let key = format!("sessions/{name}");
        Ok(guard
            .get(&key)
            .map(|bytes| Entry::View(Arc::new(StaticBytes(Arc::clone(bytes))))))
    }
}

/// Dynamic read-only evidence directory mounted at `/agent/evidence` only for
/// active `ansi learn` sessions.
pub(in crate::host) struct EvidenceDirectory {
    files: Arc<RwLock<BTreeMap<String, Arc<[u8]>>>>,
}

impl EvidenceDirectory {
    pub(in crate::host) fn new(files: BTreeMap<String, Arc<[u8]>>) -> Self {
        Self {
            files: Arc::new(RwLock::new(files)),
        }
    }

    pub(in crate::host) fn replace(&self, files: BTreeMap<String, Arc<[u8]>>) -> io::Result<()> {
        let mut guard = self
            .files
            .write()
            .map_err(|_poison| io::Error::other("evidence directory lock poisoned"))?;
        *guard = files;
        Ok(())
    }
}

impl Listing for EvidenceDirectory {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        let guard = self
            .files
            .read()
            .map_err(|_poison| io::Error::other("evidence directory lock poisoned"))?;
        let mut out = Vec::new();
        if let Some(bytes) = guard.get("friction.json") {
            out.push((
                "friction.json".to_owned(),
                Entry::View(Arc::new(StaticBytes(Arc::clone(bytes)))),
            ));
        }
        if guard.keys().any(|k| k.starts_with("sessions/")) {
            out.push((
                "sessions".to_owned(),
                Entry::Directory(Arc::new(SessionsDir {
                    files: Arc::clone(&self.files),
                })),
            ));
        }
        Ok(out)
    }

    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        let guard = self
            .files
            .read()
            .map_err(|_poison| io::Error::other("evidence directory lock poisoned"))?;
        if name == "friction.json" {
            return Ok(guard
                .get("friction.json")
                .map(|bytes| Entry::View(Arc::new(StaticBytes(Arc::clone(bytes))))));
        }
        if name == "sessions" && guard.keys().any(|k| k.starts_with("sessions/")) {
            return Ok(Some(Entry::Directory(Arc::new(SessionsDir {
                files: Arc::clone(&self.files),
            }))));
        }
        Ok(None)
    }
}
