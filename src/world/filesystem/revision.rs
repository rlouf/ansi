//! File identities and content revisions tracked across observations.
//!
//! Rehashing every file on each ambient observation would make large
//! workspaces unusable, so revisions are cached behind a length-and-mtime
//! fingerprint and only recomputed when the fingerprint moves.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cap_std::fs::Metadata as CapMetadata;

use crate::semantic::observation::RejectionReason;
use crate::semantic::refs::{FileId, FileRef, Revision};
use crate::world::filesystem::ActionFailure;

/// Cheap change detector standing in for a content hash between rehashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    pub(super) length: u64,
    pub(super) modified: Option<SystemTime>,
}

impl FileFingerprint {
    pub(super) fn capture_workspace(metadata: &CapMetadata) -> Self {
        Self {
            length: metadata.len(),
            modified: metadata.modified().map(|time| time.into_std()).ok(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ObservedRevision {
    fingerprint: FileFingerprint,
    revision: Revision,
}

/// Stable `FileRef` allocation plus the revision cache keyed by relative path.
///
/// References are never reused within a session so a reference the model
/// remembers from an earlier observation cannot silently point at a different
/// file that later appeared at the same path.
#[derive(Debug)]
pub(super) struct FileIndex {
    revisions: BTreeMap<PathBuf, ObservedRevision>,
    references: BTreeMap<PathBuf, FileRef>,
    paths: BTreeMap<FileRef, PathBuf>,
    next_file_id: u64,
}

impl FileIndex {
    pub(super) fn new() -> Self {
        Self {
            revisions: BTreeMap::new(),
            references: BTreeMap::new(),
            paths: BTreeMap::new(),
            next_file_id: 1,
        }
    }

    pub(super) fn reference(&mut self, relative: &Path) -> FileRef {
        if let Some(reference) = self.references.get(relative) {
            return *reference;
        }
        let reference = FileRef::new(FileId::new(self.next_file_id));
        self.next_file_id = self.next_file_id.saturating_add(1);
        self.references.insert(relative.to_path_buf(), reference);
        self.paths.insert(reference, relative.to_path_buf());
        reference
    }

    pub(super) fn path(&self, file: FileRef) -> Option<&Path> {
        self.paths.get(&file).map(PathBuf::as_path)
    }

    pub(super) fn cached_revision(
        &self,
        relative: &Path,
        fingerprint: &FileFingerprint,
    ) -> Option<Revision> {
        let observed = self.revisions.get(relative)?;
        if observed.fingerprint != *fingerprint {
            return None;
        }
        Some(observed.revision.clone())
    }

    pub(super) fn record(
        &mut self,
        relative: &Path,
        fingerprint: FileFingerprint,
        revision: Revision,
    ) {
        self.revisions.insert(
            relative.to_path_buf(),
            ObservedRevision {
                fingerprint,
                revision,
            },
        );
    }

    pub(super) fn forget(&mut self, relative: &Path) {
        self.revisions.remove(relative);
    }

    pub(super) fn retain_present(&mut self, present: &BTreeSet<PathBuf>) {
        self.revisions
            .retain(|path, _revision| present.contains(path));
    }

    pub(super) fn invalidate(&mut self) {
        self.revisions.clear();
    }
}

/// Renders a content hash in the hex form used for every file revision.
pub(super) fn hex_revision(hash: &blake3::Hash) -> Revision {
    Revision::new(hash.to_hex().to_string())
}

/// Derives a revision for a file too large to hash from its fingerprint.
///
/// Oversized files stay addressable by glob and search so the model can see
/// them, but hashing them would defeat the observation budget, so the
/// fingerprint stands in for the content under a distinct domain prefix.
pub(super) fn oversized_revision(fingerprint: &FileFingerprint) -> Revision {
    let FileFingerprint { length, modified } = fingerprint;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ansi.filesystem.oversized-revision.v1\0");
    hasher.update(&length.to_le_bytes());
    match modified {
        Some(modified) => match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => {
                hasher.update(&[1]);
                hasher.update(&duration.as_secs().to_le_bytes());
                hasher.update(&duration.subsec_nanos().to_le_bytes());
            }
            Err(error) => {
                let duration = error.duration();
                hasher.update(&[2]);
                hasher.update(&duration.as_secs().to_le_bytes());
                hasher.update(&duration.subsec_nanos().to_le_bytes());
            }
        },
        None => {
            hasher.update(&[0]);
        }
    }
    hex_revision(&hasher.finalize())
}

/// Parses a model-supplied revision back into the hash it must match.
pub(super) fn supplied_hash(revision: &Revision) -> Result<blake3::Hash, ActionFailure> {
    blake3::Hash::from_hex(revision.as_str()).map_err(|_error| {
        ActionFailure::new(
            RejectionReason::InvalidArguments,
            format!("{revision} is not a file revision"),
        )
    })
}
