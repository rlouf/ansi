//! Disposable, actor-owned projections. Only a committed journal read advances
//! a cutoff. A worker can hold a snapshot but cannot publish one back.

use std::collections::VecDeque;
use std::sync::Arc;

use super::*;

const SESSION_LIMIT: usize = 16;
const BYTE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct ActiveHistories {
    // Least recently used first. At most 16 entries, including borrowed ones.
    entries: VecDeque<Entry>,
}

struct Entry {
    session: String,
    // Invalidated snapshots remain charged until the last worker lets go.
    before: Option<u64>,
    history: Arc<SessionHistory>,
}

impl ActiveHistories {
    pub(crate) fn invalidate(&mut self) {
        self.entries.retain_mut(|entry| {
            entry.before = None;
            Arc::strong_count(&entry.history) > 1
        });
    }

    pub(crate) fn snapshot(
        &mut self,
        db: &Dispatch,
        session: &str,
        before: Option<u64>,
    ) -> Result<Arc<SessionHistory>, RuntimeError> {
        let replay = || session_history(db, session, before).map(Arc::new);
        let Some(end) = before else {
            return replay();
        };
        let resident = self
            .entries
            .iter()
            .position(|entry| entry.session == session && entry.before.is_some());
        let history = if let Some(index) = resident {
            let entry = &self.entries[index];
            let start = entry.before.expect("resident cutoff");
            if start == end {
                let hit = Arc::clone(&entry.history);
                let entry = self.entries.remove(index).expect("resident entry");
                self.entries.push_back(entry);
                return Ok(hit);
            }
            if start > end || Arc::strong_count(&entry.history) != 1 {
                // Older retries and overlapping claims must not disturb a live snapshot.
                return replay();
            }
            let events = db.list_session_history_range(session, start, before)?;
            let previous = self.entries.remove(index).expect("resident entry");
            if events.iter().any(|event| event.event_type == FORK_EVENT) {
                // Revisit the complete ancestry with one visited set.
                replay()?
            } else {
                let mut history = previous.history;
                let state = Arc::get_mut(&mut history).expect("the actor is the only owner");
                for event in events {
                    state.apply(event);
                }
                history
            }
        } else {
            replay()?
        };
        self.admit(session, end, &history);
        Ok(history)
    }

    fn admit(&mut self, session: &str, before: u64, history: &Arc<SessionHistory>) {
        let bytes = history.bytes() + session.len();
        if bytes > BYTE_LIMIT {
            return;
        }
        let mut total = bytes + self.entries.iter().map(Entry::bytes).sum::<usize>();
        while total > BYTE_LIMIT || self.entries.len() >= SESSION_LIMIT {
            let Some(idle) = self
                .entries
                .iter()
                .position(|entry| Arc::strong_count(&entry.history) == 1)
            else {
                return;
            };
            total -= self.entries.remove(idle).expect("idle entry").bytes();
        }
        self.entries.push_back(Entry {
            session: session.to_owned(),
            before: Some(before),
            history: Arc::clone(history),
        });
    }
}

impl Entry {
    fn bytes(&self) -> usize {
        self.session.capacity() + self.history.bytes()
    }
}

impl SessionHistory {
    fn bytes(&self) -> usize {
        self.heap_bytes
            + self.timeline.capacity() * size_of::<Map<String, Value>>()
            + size_of::<Self>()
    }
}

// Conservative estimate for the maps, keys, values and spare slots in the
// ordered JSON representation. This is a retention budget, not process RSS.
pub(super) fn map_bytes(map: &Map<String, Value>) -> usize {
    256 + map
        .iter()
        .map(|(key, value)| 256 + key.capacity() + value_bytes(value))
        .sum::<usize>()
}

fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Object(map) => map_bytes(map),
        Value::Array(values) => {
            values.capacity() * size_of::<Value>() + values.iter().map(value_bytes).sum::<usize>()
        }
        Value::String(s) => s.capacity(),
        _ => 0,
    }
}

#[test]
fn pressure_evicts_idle_sessions_and_keeps_borrowed_snapshots_charged() {
    let mut active = ActiveHistories::default();
    let db = Dispatch::open_in_memory().unwrap();
    let workers: Vec<_> = (0..SESSION_LIMIT)
        .map(|i| active.snapshot(&db, &i.to_string(), Some(1)).unwrap())
        .collect();
    drop(active.snapshot(&db, "overflow", Some(1)).unwrap());
    assert_eq!(active.entries.len(), SESSION_LIMIT);
    assert!(Arc::ptr_eq(
        &workers[0],
        &active.snapshot(&db, "0", Some(1)).unwrap()
    ));
    active.invalidate();
    assert_eq!(active.entries.len(), SESSION_LIMIT);
    drop(workers);
    for i in 0..(4 * SESSION_LIMIT) {
        let session = i.to_string();
        drop(active.snapshot(&db, &session, Some(1)).unwrap());
        assert_eq!(active.entries.len(), SESSION_LIMIT);
        assert_eq!(active.entries.back().unwrap().session, session);
    }

    // Exercise byte pressure separately from count pressure, without
    // constructing multi-megabyte JSON fixtures.
    let half = Arc::new(SessionHistory {
        heap_bytes: BYTE_LIMIT / 2,
        ..Default::default()
    });
    active.admit("large", 1, &half);
    active.admit("pinned", 1, &half);
    assert_eq!(active.entries.back().unwrap().session, "large");
    assert!(active.entries.iter().map(Entry::bytes).sum::<usize>() <= BYTE_LIMIT);
    let oversize = Arc::new(SessionHistory {
        heap_bytes: BYTE_LIMIT,
        ..Default::default()
    });
    active.admit("oversize", 1, &oversize);
    assert_eq!(active.entries.back().unwrap().session, "large");
    drop(half);
    active.invalidate();
    assert!(active.entries.is_empty());
}
