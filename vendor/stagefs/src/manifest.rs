//! Content-addressed tree snapshots.
//!
//! Reuse over invention: the walker is ripgrep's `ignore` crate (parallel,
//! battle-tested filtering), hashing is blake3 (SIMD, mmap for large files),
//! and the "skip rehash when (size, mtime) match" trick is git's index.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use globset::GlobSet;
use ignore::{WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};

use crate::error::{Error, IoCtx, Result};
use crate::paths::rel_of;
use crate::STATE_DIR;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    File,
    Symlink,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: Kind,
    /// blake3 hex of file content, or of the symlink target string.
    pub hash: String,
    pub size: u64,
    pub mode: u32,
    /// (seconds, nanos) since epoch; used only for the stat cache.
    pub mtime: (u64, u32),
}

/// Sorted map: deterministic serialization, deterministic diffs.
pub type Manifest = BTreeMap<String, Entry>;

/// rel -> (size, mtime, hash). If size+mtime are unchanged we trust the hash.
pub type StatCache = BTreeMap<String, (u64, (u64, u32), String)>;

pub fn hash_file(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_mmap(path).ctx(path)?;
    Ok(hasher.finalize().to_hex().to_string())
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn mtime_of(md: &fs::Metadata) -> (u64, u32) {
    match md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    {
        Some(d) => (d.as_secs(), d.subsec_nanos()),
        None => (0, 0),
    }
}

fn entry_for(path: &Path, rel: &str, cache: Option<&StatCache>) -> Result<Option<(String, Entry)>> {
    let md = fs::symlink_metadata(path).ctx(path)?;
    let ft = md.file_type();
    if ft.is_dir() {
        return Ok(None); // dirs are implied; empty-dir fidelity is a documented v2 item
    }
    let mode = md.permissions().mode() & 0o7777;
    let mtime = mtime_of(&md);
    if ft.is_symlink() {
        let target = fs::read_link(path).ctx(path)?;
        let t = target.to_string_lossy();
        return Ok(Some((
            rel.to_string(),
            Entry {
                kind: Kind::Symlink,
                hash: hash_bytes(t.as_bytes()),
                size: 0,
                mode,
                mtime,
            },
        )));
    }
    let size = md.len();
    // git-index trick: unchanged (size, mtime) => reuse the cached hash.
    if let Some((csize, cmtime, chash)) = cache.and_then(|c| c.get(rel)) {
        if *csize == size && *cmtime == mtime {
            return Ok(Some((
                rel.to_string(),
                Entry {
                    kind: Kind::File,
                    hash: chash.clone(),
                    size,
                    mode,
                    mtime,
                },
            )));
        }
    }
    let hash = hash_file(path)?;
    Ok(Some((
        rel.to_string(),
        Entry {
            kind: Kind::File,
            hash,
            size,
            mode,
            mtime,
        },
    )))
}

/// Parallel snapshot of `root`, honoring user ignore globs and always
/// excluding the `.stagefs` state directory.
pub fn snapshot(root: &Path, ignore: &GlobSet, cache: Option<&StatCache>) -> Result<Manifest> {
    let root = Arc::new(root.to_path_buf());
    let ignore = Arc::new(ignore.clone());
    let cache: Option<Arc<StatCache>> = cache.map(|c| Arc::new(c.clone()));
    let (tx, rx) = mpsc::channel::<Result<Option<(String, Entry)>>>();

    let walker = WalkBuilder::new(root.as_ref())
        .standard_filters(false)
        .hidden(false)
        .follow_links(false)
        .filter_entry(|e| !e.file_name().to_string_lossy().starts_with(STATE_DIR))
        .build_parallel();

    walker.run(|| {
        let tx = tx.clone();
        let root = Arc::clone(&root);
        let ignore = Arc::clone(&ignore);
        let cache = cache.clone();
        Box::new(move |dent| {
            let dent = match dent {
                Ok(d) => d,
                Err(e) => {
                    let _ = tx.send(Err(Error::io(
                        root.as_ref().clone(),
                        std::io::Error::other(e),
                    )));
                    return WalkState::Quit;
                }
            };
            if dent.depth() == 0 {
                return WalkState::Continue;
            }
            let res = (|| {
                let rel = rel_of(&root, dent.path())?;
                if ignore.is_match(&rel) {
                    return Ok(None);
                }
                match entry_for(dent.path(), &rel, cache.as_deref()) {
                    // The walk races live writers (other agents' commits,
                    // external deleters): an entry that vanished between
                    // readdir and stat is simply absent, not an error.
                    Err(Error::Io { source, .. })
                        if source.kind() == std::io::ErrorKind::NotFound =>
                    {
                        Ok(None)
                    }
                    other => other,
                }
            })();
            let quit = res.is_err();
            let _ = tx.send(res);
            if quit {
                WalkState::Quit
            } else {
                WalkState::Continue
            }
        })
    });
    drop(tx);

    let mut out = Manifest::new();
    for item in rx {
        if let Some((rel, entry)) = item? {
            out.insert(rel, entry);
        }
    }
    Ok(out)
}

pub fn to_stat_cache(m: &Manifest) -> StatCache {
    m.iter()
        .filter(|(_, e)| e.kind == Kind::File)
        .map(|(k, e)| (k.clone(), (e.size, e.mtime, e.hash.clone())))
        .collect()
}
