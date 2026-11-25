//! Lock fabric for parallel committers.
//!
//! The old design used one exclusive lock for the whole base. All
//! committers formed a single line. One thousand disjoint agents did
//! one thousand sequential commits. That was the throughput ceiling.
//!
//! This module shards the lock by write-set. A changeset names the
//! paths it touches before it takes any lock. We lock only those
//! paths. Two committers with disjoint write-sets do not wait for
//! each other. Contention now costs only where work truly overlaps.
//! For fully disjoint fleets, that cost is zero.
//!
//! Primitive choice: `flock(2)` on small bucket files, not `fcntl`
//! record locks. The reason is process semantics. An `fcntl` lock
//! belongs to the whole process. Two threads in one process would
//! never block each other, and one `close()` drops every lock the
//! process holds. That breaks library users with threads. A `flock`
//! belongs to the open file description. Two opens conflict
//! correctly, across threads and across processes. The kernel also
//! releases a `flock` when its owner dies. A crashed committer can
//! never leave the base wedged. Crash recovery gets liveness
//! detection for free (see `commit::recover_dead`).
//!
//! Deadlock freedom: every committer sorts its bucket list and locks
//! in ascending order. All committers use the same order, so no lock
//! cycle can form. This is two-phase locking with a total order.
//!
//! One reader/writer lock guards the whole world. Normal commits
//! take it SHARED, then take their buckets EXCLUSIVE. Whole-tree
//! operations (a previewed commit must land the exact verified tree)
//! take it EXCLUSIVE and need no buckets. Note one honest limit:
//! `flock` has no fairness queue, so a continuous stream of shared
//! holders can starve an exclusive waiter. The previewed path is the
//! human path; fleets pause for it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use fs4::FileExt;

use crate::error::{IoCtx, Result};
use crate::paths::validate_rel;

/// Bucket count. More buckets mean fewer false collisions between
/// unrelated paths, at the cost of more tiny lock files. 128 keeps
/// the directory small and makes a false collision harmless: two
/// paths that share a bucket only serialize, they never corrupt.
pub const BUCKETS: u32 = 128;

fn locks_dir(state: &Path) -> PathBuf {
    state.join("locks")
}

/// Map a relative path to its bucket. blake3 gives a uniform spread,
/// so hot directories do not all land in one bucket.
pub fn bucket_of(rel: &str) -> u32 {
    let h = blake3::hash(rel.as_bytes());
    let mut eight = [0u8; 8];
    eight.copy_from_slice(&h.as_bytes()[..8]);
    (u64::from_le_bytes(eight) % BUCKETS as u64) as u32
}

pub(crate) fn open_lock(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .ctx(path)
}

/// What a committer wants to freeze.
pub enum Scope<'a> {
    /// Freeze only these paths. This is the fast path.
    WriteSet(&'a BTreeSet<String>),
    /// Freeze the whole base. Used when the guarantee is about the
    /// entire tree, for example "land exactly the verified tree".
    Whole,
}

/// Held locks. Dropping this value releases every lock, because the
/// kernel unlocks a `flock` when its file closes. There is no unlock
/// code to forget and no unlock code that can fail halfway.
pub struct Shards {
    _global: fs::File,
    _buckets: Vec<fs::File>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Shared,
    Exclusive,
}

fn bucket_modes(paths: &BTreeSet<String>) -> Result<BTreeMap<u32, LockMode>> {
    let mut modes = BTreeMap::new();
    for path in paths {
        validate_rel(path)?;
        let mut prefix = PathBuf::new();
        for component in path.split('/') {
            prefix.push(component);
            let mode = if prefix == Path::new(path) {
                LockMode::Exclusive
            } else {
                LockMode::Shared
            };
            let prefix = prefix.to_str().expect("validated stagefs paths are UTF-8");
            let bucket = bucket_of(prefix);
            match modes.get_mut(&bucket) {
                None => {
                    modes.insert(bucket, mode);
                }
                Some(current) => match (*current, mode) {
                    (LockMode::Shared, LockMode::Exclusive) => *current = LockMode::Exclusive,
                    (LockMode::Shared, LockMode::Shared)
                    | (LockMode::Exclusive, LockMode::Shared)
                    | (LockMode::Exclusive, LockMode::Exclusive) => {}
                },
            }
        }
    }
    Ok(modes)
}

/// Acquire locks for `scope`. Blocks until granted.
///
/// Order is fixed for every caller: global first, then buckets in
/// ascending index. A fixed total order is what makes deadlock
/// impossible here.
pub fn acquire(state: &Path, scope: Scope<'_>) -> Result<Shards> {
    let dir = locks_dir(state);
    fs::create_dir_all(&dir).ctx(&dir)?;
    let global_path = dir.join("global");
    let global = open_lock(&global_path)?;
    match scope {
        Scope::Whole => {
            // Exclusive on the global lock excludes every sharer,
            // so no bucket locks are needed.
            global.lock_exclusive().ctx(&global_path)?;
            Ok(Shards {
                _global: global,
                _buckets: Vec::new(),
            })
        }
        Scope::WriteSet(paths) => {
            FileExt::lock_shared(&global).ctx(&global_path)?;
            let modes = bucket_modes(paths)?;
            let mut buckets = Vec::with_capacity(modes.len());
            for (id, mode) in modes {
                let p = dir.join(format!("b{id:03}"));
                let f = open_lock(&p)?;
                match mode {
                    LockMode::Shared => FileExt::lock_shared(&f).ctx(&p)?,
                    LockMode::Exclusive => f.lock_exclusive().ctx(&p)?,
                }
                buckets.push(f);
            }
            Ok(Shards {
                _global: global,
                _buckets: buckets,
            })
        }
    }
}

/// Guard for compacting the shared stat cache. Committers never take
/// this: per-commit cache maintenance is an O(1) APPEND to a sidecar
/// log with no lock at all (a blocking update convoyed 8 threads to
/// 0.3x of serial; a serial read-modify-write taxed every commit
/// O(cache-size) — both measured). Only the occasional compaction
/// (fold log into the JSON, at `begin`) takes this, and only with
/// try-lock: busy means someone else is compacting, skip.
pub struct CacheLock(#[allow(dead_code)] fs::File);

/// Non-blocking variant. The stat cache is advisory: correctness
/// never depends on an entry, only speed. So no committer should
/// ever SLEEP to update it — on an oversubscribed host, blocking
/// here convoys every committer through one point (measured: 8
/// threads on 1 core ran 3x SLOWER than serial before this change).
/// Busy means someone else is refreshing it; skip and move on. The
/// worst case of a skipped update is one future rehash.
pub fn try_lock_cache(state: &Path) -> Result<Option<CacheLock>> {
    let dir = locks_dir(state);
    fs::create_dir_all(&dir).ctx(&dir)?;
    let p = dir.join("cache");
    let f = open_lock(&p)?;
    match f.try_lock_exclusive() {
        Ok(()) => Ok(Some(CacheLock(f))),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_stable_and_bounded() {
        for rel in ["a", "src/deep/file.rs", "z/zz", ""] {
            let b = bucket_of(rel);
            assert!(b < BUCKETS);
            assert_eq!(b, bucket_of(rel), "hash must be deterministic");
        }
    }

    #[test]
    fn same_process_opens_do_conflict() {
        // This is the property that ruled out fcntl: two handles in
        // one process must exclude each other, or threaded library
        // users lose all isolation.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("b000");
        let a = open_lock(&p).unwrap();
        a.lock_exclusive().unwrap();
        let b = open_lock(&p).unwrap();
        assert!(b.try_lock_exclusive().is_err(), "second open must block");
        drop(a);
        assert!(b.try_lock_exclusive().is_ok(), "drop must release");
    }

    #[test]
    fn child_scope_locks_its_parent_for_structure() {
        let dir = tempfile::tempdir().unwrap();
        let parent = "tree";
        let mut suffix = 0;
        let leaf = loop {
            let candidate = format!("{parent}/child-{suffix}");
            if bucket_of(parent) != bucket_of(&candidate) {
                break candidate;
            }
            suffix += 1;
        };
        let paths = BTreeSet::from([leaf]);
        let _held = acquire(dir.path(), Scope::WriteSet(&paths)).unwrap();
        let parent_lock = locks_dir(dir.path()).join(format!("b{:03}", bucket_of(parent)));
        let probe = open_lock(&parent_lock).unwrap();

        assert!(probe.try_lock_exclusive().is_err());
    }
}
