//! Reads parked on another session's answer.
//!
//! A turn that reads `turns/N/answer` of a session it delegated to is not
//! working: it waits. What is recorded here lets the runtime actor stop
//! counting such a turn against its lane, and let the awaited work take the
//! locks the turn holds. The answer readers write the registry; the actor
//! reads it and is told when it changes.
//!
//! Nothing here is journaled. A restart begins with no parked reads, and
//! recovery fences the claims that held them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// One read that waits for an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParkedRead {
    /// Names this read among the parked ones.
    pub(crate) id: u64,
    /// The session whose shell is reading.
    pub(crate) reader: String,
    /// The session whose turn is awaited.
    pub(crate) target: String,
    /// The queue item of the awaited turn.
    pub(crate) queue_item: String,
    /// Whether the answer exists and the read only waits for the reader's
    /// locks to be restored.
    pub(crate) ready: bool,
}

struct Entry {
    read: ParkedRead,
    /// The reader has started another command since this read parked, so
    /// the read runs in the background and its turn is not waiting on it.
    stale: bool,
}

#[derive(Default)]
struct State {
    next_id: u64,
    parked: BTreeMap<u64, Entry>,
    /// Sessions whose running turn has given up its locks.
    suspended: BTreeSet<String>,
}

/// The reads parked on an answer, shared by the answer readers and the actor.
pub(crate) struct BlockedReads {
    state: Mutex<State>,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl BlockedReads {
    /// A registry that calls `changed` whenever the actor should look again.
    pub(crate) fn new(changed: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::default(),
            changed: Box::new(changed),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records that `reader` waits for the answer of `queue_item` in
    /// `target`, and returns the name of the parked read.
    pub(crate) fn park(&self, reader: &str, target: &str, queue_item: &str) -> u64 {
        let id = {
            let mut state = self.state();
            state.next_id += 1;
            let id = state.next_id;
            state.parked.insert(
                id,
                Entry {
                    read: ParkedRead {
                        id,
                        reader: reader.to_owned(),
                        target: target.to_owned(),
                        queue_item: queue_item.to_owned(),
                        ready: false,
                    },
                    stale: false,
                },
            );
            id
        };
        (self.changed)();
        id
    }

    /// Records that the answer read `id` waited for exists. Returns whether
    /// the reader holds its locks, so the read may return the answer now.
    /// When it does, the read is no longer parked; when it does not, the read
    /// stays parked as ready until the actor has restored the locks.
    pub(crate) fn arrive(&self, id: u64) -> bool {
        let (held, changed) = {
            let mut state = self.state();
            let Some(reader) = state.parked.get(&id).map(|entry| entry.read.reader.clone()) else {
                return true;
            };
            if state.suspended.contains(&reader) {
                let entry = state.parked.get_mut(&id).expect("the read was just found");
                let newly = !entry.read.ready;
                entry.read.ready = true;
                (false, newly)
            } else {
                state.parked.remove(&id);
                (true, true)
            }
        };
        if changed {
            (self.changed)();
        }
        held
    }

    /// Forgets read `id`: its reader went away.
    pub(crate) fn unpark(&self, id: u64) {
        let removed = self.state().parked.remove(&id).is_some();
        if removed {
            (self.changed)();
        }
    }

    /// The reads a turn waits on. A read left behind in the background is
    /// not among them.
    pub(crate) fn waiting(&self) -> Vec<ParkedRead> {
        self.state()
            .parked
            .values()
            .filter(|entry| !entry.stale)
            .map(|entry| entry.read.clone())
            .collect()
    }

    /// Marks `reader` as having given up its locks, when one of the reads
    /// `ids` still waits for its answer. The actor calls this before it
    /// releases the locks, so a read that finds the answer in between waits
    /// for them.
    pub(crate) fn suspend(&self, reader: &str, ids: &[u64]) -> bool {
        let mut state = self.state();
        let waits = ids.iter().any(|id| {
            state
                .parked
                .get(id)
                .is_some_and(|entry| !entry.stale && !entry.read.ready)
        });
        if waits {
            state.suspended.insert(reader.to_owned());
        }
        waits
    }

    /// Marks `reader` as holding its locks again. The actor calls this after
    /// it has reacquired them, or when the turn that gave them up is gone.
    pub(crate) fn restore(&self, reader: &str) {
        self.state().suspended.remove(reader);
    }

    /// The sessions marked as having given up their locks.
    pub(crate) fn suspended(&self) -> Vec<String> {
        self.state().suspended.iter().cloned().collect()
    }

    /// Records that `reader` starts a command. Every read it has parked was
    /// left behind by an earlier command, so its turn no longer waits on
    /// them. Returns whether any read changed.
    pub(crate) fn begin_command(&self, reader: &str) -> bool {
        let mut changed = false;
        for entry in self.state().parked.values_mut() {
            if entry.read.reader == reader && !entry.stale {
                entry.stale = true;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn registry() -> (BlockedReads, Arc<AtomicUsize>) {
        let notified = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&notified);
        let reads = BlockedReads::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        (reads, notified)
    }

    #[test]
    fn a_parked_read_waits_until_it_arrives_or_its_reader_goes_away() {
        let (reads, notified) = registry();
        let first = reads.park("parent", "child-a", "item-a");
        let second = reads.park("parent", "child-b", "item-b");
        assert_eq!(notified.load(Ordering::SeqCst), 2);
        assert_eq!(
            reads
                .waiting()
                .iter()
                .map(|read| read.target.as_str())
                .collect::<Vec<_>>(),
            ["child-a", "child-b"]
        );

        assert!(reads.arrive(first));
        reads.unpark(second);
        assert!(reads.waiting().is_empty());
        assert_eq!(notified.load(Ordering::SeqCst), 4);

        // A read that is gone arrives and unparks without telling the actor.
        assert!(reads.arrive(first));
        reads.unpark(second);
        assert_eq!(notified.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn an_answer_that_arrives_without_the_locks_stays_parked_as_ready() {
        let (reads, _notified) = registry();
        let id = reads.park("parent", "child", "item");
        assert!(reads.suspend("parent", &[id]));
        assert_eq!(reads.suspended(), ["parent"]);

        assert!(!reads.arrive(id));
        let waiting = reads.waiting();
        assert_eq!(waiting.len(), 1);
        assert!(waiting[0].ready);
        // A ready read is no reason to give the locks up again.
        assert!(!reads.suspend("parent", &[id]));

        reads.restore("parent");
        assert!(reads.arrive(id));
        assert!(reads.waiting().is_empty());
        assert!(reads.suspended().is_empty());
    }

    #[test]
    fn a_read_left_behind_by_an_earlier_command_no_longer_counts() {
        let (reads, _notified) = registry();
        let id = reads.park("parent", "child", "item");
        let other = reads.park("other", "child", "item");

        assert!(reads.begin_command("parent"));
        assert!(!reads.begin_command("parent"));
        assert_eq!(
            reads
                .waiting()
                .iter()
                .map(|read| read.id)
                .collect::<Vec<_>>(),
            [other]
        );
        assert!(!reads.suspend("parent", &[id]));

        // A read parked by the new command counts again.
        let next = reads.park("parent", "child", "item");
        assert!(reads.suspend("parent", &[id, next]));
    }
}
