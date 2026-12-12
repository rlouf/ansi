//! Test inputs are scoped to one startup and its actor thread. Worker scripts
//! supply their own outputs. Dispatch still derives its real durable identities.
use super::*;
use std::cell::RefCell;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

thread_local! {
    static CURRENT: RefCell<Option<Arc<Inputs>>> = const { RefCell::new(None) };
}

pub(in crate::runtime) struct Inputs {
    start: Instant,
    unix_ms: i64,
    elapsed: AtomicI64,
    sequence: AtomicU64,
}

impl Inputs {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            start: Instant::now(),
            unix_ms: 1_800_000_000_000,
            elapsed: AtomicI64::new(0),
            sequence: AtomicU64::new(1),
        })
    }

    pub(super) fn start<T>(self: &Arc<Self>, build: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                CURRENT.set(None);
            }
        }
        assert!(current().is_none());
        install(Some(self.clone()));
        let _reset = Reset;
        build()
    }

    pub(super) fn elapse(&self, delta: u32) {
        self.elapsed.fetch_add(i64::from(delta), Ordering::SeqCst);
    }

    pub(super) fn advance(&self, runtime: &Runtime, delta: u32) {
        self.elapse(delta);
        // The reply follows lease maintenance, due work and the wake signal.
        runtime
            .request(|reply| RuntimeCommand::Step { reply })
            .unwrap();
    }
}

pub(in crate::runtime) fn install(input: Option<Arc<Inputs>>) {
    CURRENT.set(input);
}

pub(in crate::runtime) fn current() -> Option<Arc<Inputs>> {
    CURRENT.with_borrow(Clone::clone)
}

pub(in crate::runtime) fn now() -> Option<i64> {
    current().map(|t| t.unix_ms + t.elapsed.load(Ordering::SeqCst))
}

pub(in crate::runtime) fn instant() -> Option<Instant> {
    current().map(|t| t.start + Duration::from_millis(t.elapsed.load(Ordering::SeqCst) as u64))
}

pub(in crate::runtime) fn uuid() -> Option<Uuid> {
    current().map(|t| {
        uuid::Builder::from_random_bytes(
            u128::from(t.sequence.fetch_add(1, Ordering::SeqCst)).to_be_bytes(),
        )
        .into_uuid()
    })
}

#[test]
fn independent_actor_clocks_and_ids() {
    let run = || {
        let clock = Inputs::new();
        let dir = TempDir::new().unwrap();
        let runtime = clock.start(|| {
            Runtime::start_without_agents_for_test(dir.path().join("store"), project(dir.path()))
                .unwrap()
        });
        let sample = || {
            runtime
                .query(|_| (current_time_ms().unwrap(), next_event_id("event")))
                .unwrap()
        };
        let first = sample();
        clock.advance(&runtime, 999);
        assert_eq!(sample().0, first.0 + 999);
        clock.advance(&runtime, 1);
        assert_eq!(sample().0, first.0 + 1000);
        clock.advance(&runtime, 1);
        let last = sample();
        assert_eq!(last.0, first.0 + 1001);
        assert_ne!(first.1, last.1);
        runtime.shutdown().unwrap();
        assert!(current().is_none());
        (first, last)
    };
    let other = thread::spawn(run);
    assert_eq!(run(), other.join().unwrap());
}
