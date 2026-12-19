//! Small schedules with fixed actors, no wall-clock ordering and a fresh
//! database per case. Each trace printed by the harness is a replay recipe.
use super::*;

#[test]
fn cancel_and_child_finish() {
    for cancel_first in [false, true] {
        for named_run in [false, true] {
            eprintln!("cancel_and_child_finish cancel_first={cancel_first} named_run={named_run}");
            let tmp = TempDir::new().unwrap();
            let mut s = Script::open(tmp.path());
            let parent = s.submit("root");
            let child = s.delegate("root");
            let id = child.session.clone();
            let mut cancel = json!({"action":"cancel","id":"root","cascade":true});
            if named_run {
                cancel["run"] = s.control(json!({"action":"show","id":"root"}))["run_id"].clone();
            }
            if cancel_first {
                s.control(cancel.clone());
            }
            s.finish(child, vec![]);
            if !cancel_first {
                s.control(cancel.clone());
            }
            s.finish(parent, vec![]);
            s.drain();
            let status = s.control(json!({"action":"show","id":id}));
            let expected = if cancel_first {
                "cancelled"
            } else {
                "completed"
            };
            assert_eq!(status["status"], expected, "{:?}", s.trace);
            assert_eq!(status["result"]["status"], expected);
            assert_eq!(result_counts(&s.runtime), (1, 1));
            if named_run {
                // A redelivery of an old run cancellation must not acquire
                // authority over a later turn in the child session.
                let later = s.submit(&id);
                s.control(cancel.clone());
                assert!(ansi_agent::AbortSignal::reason(&later.cancel).is_none());
                s.park(later, None);
                s.control(cancel);
                assert_eq!(s.runtime.status().unwrap().active_waits, 1, "{:?}", s.trace);
            }
            s.runtime.shutdown().unwrap();
            for _ in 0..2 {
                let mut reopened = Script::start(tmp.path(), s.clock.clone());
                reopened.drain();
                assert_eq!(
                    reopened.runtime.status().unwrap().active_waits,
                    usize::from(named_run)
                );
                assert_eq!(result_counts(&reopened.runtime), (1, 1));
                reopened.runtime.shutdown().unwrap();
            }
        }
    }
}

#[test]
fn wait_and_event() {
    for event_first in [false, true] {
        eprintln!("wait_and_event event_first={event_first}");
        let tmp = TempDir::new().unwrap();
        let mut s = Script::open(tmp.path());
        let turn = s.submit("solo");
        if event_first {
            s.runtime.ingest(super::super::parking::approval()).unwrap();
        }
        s.park(turn, Some(500));
        if !event_first {
            assert_eq!(s.runtime.status().unwrap().active_waits, 1);
            s.runtime.ingest(super::super::parking::approval()).unwrap();
        }
        let resume = s.claim("solo");
        s.finish(resume, vec![]);
        s.clock.advance(&s.runtime, 501);
        s.drain();
        assert_eq!(s.runtime.status().unwrap().active_waits, 0);
        assert_eq!(
            s.runtime
                .query(|db| crate::Projection::new(db).turns("solo").unwrap().len())
                .unwrap(),
            2
        );
        s.runtime.shutdown().unwrap();
    }
}

#[test]
fn expiry_and_late_report() {
    for expired in [false, true] {
        eprintln!("expiry_and_late_report expired={expired}");
        let tmp = TempDir::new().unwrap();
        let mut s = Script::open(tmp.path());
        let turn = s.submit("solo");
        let item = turn.item.clone();
        let lease = u32::try_from(AGENT_LEASE_MS).unwrap();
        if expired {
            s.clock.advance(&s.runtime, lease);
            assert!(ansi_agent::AbortSignal::reason(&turn.cancel).is_some());
            turn.release.send(completed_agent_execution()).unwrap();
        } else {
            s.clock.advance(&s.runtime, lease - 1);
            assert!(ansi_agent::AbortSignal::reason(&turn.cancel).is_none());
            s.finish(turn, vec![]);
            s.clock.advance(&s.runtime, 1);
        }
        s.runtime.shutdown().unwrap();
        let mut reopened = Script::start(tmp.path(), s.clock);
        reopened.drain();
        let saved = reopened
            .runtime
            .query(move |db| db.queue_item(&item).unwrap().unwrap())
            .unwrap();
        assert_eq!(saved.attempt_count(), 1);
        assert_eq!(
            saved.status(),
            if expired {
                QueueItemStatus::Cancelled
            } else {
                QueueItemStatus::Completed
            }
        );
        reopened.runtime.shutdown().unwrap();
    }
}

#[test]
fn retry_and_shutdown() {
    for repair in [false, true] {
        eprintln!("retry_and_shutdown repair={repair}");
        let tmp = TempDir::new().unwrap();
        let mut s = Script::open(tmp.path());
        let turn = s.submit("solo");
        let item = turn.item.clone();
        let conn = rusqlite::Connection::open(&s.db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE INSERT ON journal_entries
            WHEN NEW.event_type IN ('runtime.attempt.completed','runtime.attempt.failed')
            BEGIN SELECT RAISE(FAIL,'blocked terminal'); END;",
        )
        .unwrap();
        let mut health = s.runtime.health.clone();
        turn.release.send(completed_agent_execution()).unwrap();
        let timer = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        timer.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), health.changed())
                .await
                .unwrap()
                .unwrap();
        });
        assert!(
            s.runtime
                .health()
                .error
                .unwrap()
                .contains("blocked terminal")
        );
        assert_eq!(s.runtime.status().unwrap().active_agents, 1);
        if repair {
            conn.execute_batch("DROP TRIGGER reject_terminal").unwrap();
            s.clock.advance(&s.runtime, 1000);
            s.drain();
            assert!(s.runtime.health().error.is_none());
            s.runtime.shutdown().unwrap();
        } else {
            assert!(
                s.runtime
                    .shutdown()
                    .unwrap_err()
                    .to_string()
                    .contains("unpersisted completion")
            );
        }
        let db = Dispatch::open_read_only(&s.db).unwrap();
        let saved = db.queue_item(&item).unwrap().unwrap();
        assert_eq!(saved.attempt_count(), 1);
        assert_eq!(saved.status() == QueueItemStatus::Completed, repair);
    }
}

#[test]
fn reattach_and_keyed_send() {
    for retry_first in [false, true] {
        eprintln!("reattach_and_keyed_send retry_first={retry_first}");
        let tmp = TempDir::new().unwrap();
        let mut s = Script::open(tmp.path());
        let message =
            json!({"action":"send","agent":"worker","id":"solo","text":"run","key":"stable"});
        let receipt = s.control(message.clone());
        let turn = s.claim("solo");
        if retry_first {
            assert_eq!(s.control(message.clone())["queued"], receipt["queued"]);
        }
        s.finish(turn, vec![]);
        s.runtime.shutdown().unwrap();
        let mut reopened = Script::start(tmp.path(), s.clock);
        assert_eq!(reopened.control(message)["queued"], receipt["queued"]);
        reopened.drain();
        assert_eq!(
            reopened
                .runtime
                .query(|db| db.list_queue_items().unwrap().len())
                .unwrap(),
            1
        );
        reopened.runtime.shutdown().unwrap();
    }
}

/// Where in the scenario the release changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChangeAt {
    BeforeTheDelegation,
    WhileTheChildRuns,
    WhileTheChildIsParked,
    AfterTheMailArrives,
}

/// Where the process stops during the change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopAt {
    /// After the runtime stopped: a change with no fault.
    AfterTheStop,
    /// After the drain, before the runtime stopped by itself.
    AfterTheDrain,
    /// While the release that returns builds its projections.
    DuringTheProjectionBuild,
    /// After the start, before the release becomes permanent: the release
    /// that returned stops at a turn boundary and starts one more time.
    BeforeTheReleaseIsPermanent,
}

/// What must be the same before and after a release change.
#[derive(Debug, Eq, PartialEq)]
struct Kept {
    sessions: Vec<(String, String)>,
    waits: usize,
}

/// Reads what a release change must keep, and the journal as an export. The
/// export verifies the whole chain.
fn kept(s: &mut Script, sessions: &[&str]) -> (Kept, Vec<u8>) {
    let sessions = sessions
        .iter()
        .map(|id| {
            let shown = s.control(json!({"action":"show","id":id}));
            (
                shown["id"].as_str().unwrap().to_owned(),
                shown["name"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let waits = s.runtime.status().unwrap().active_waits;
    let journal = s
        .runtime
        .query(|db| {
            let mut lines = Vec::new();
            db.export_journal(&mut lines).unwrap();
            lines
        })
        .unwrap();
    (Kept { sessions, waits }, journal)
}

/// Changes the release two times: a release with a newer projection layout
/// takes the store, then this release returns and builds its projections
/// from the journal. The process stops at `stop` on the way.
fn change_the_release(
    mut s: Script,
    root: &Path,
    stop: StopAt,
    start_again: bool,
    sessions: &[&str],
) -> Script {
    let (before, journal_before) = kept(&mut s, sessions);
    if stop == StopAt::AfterTheDrain {
        // The drain is a state of the process. It is gone with the process.
        s.runtime.drain(60_000).unwrap();
    }
    s.runtime.shutdown().unwrap();

    // Forward: the newer release rebuilt the projections with its layout.
    let store = rusqlite::Connection::open(&s.db).unwrap();
    store
        .execute_batch(
            "ALTER TABLE waits ADD COLUMN future TEXT;
             UPDATE dispatch_schema SET projection_epoch = 99;",
        )
        .unwrap();
    if stop == StopAt::DuringTheProjectionBuild {
        // Back, first try: the process stopped after it dropped a
        // projection and before it recorded its own epoch.
        store.execute_batch("DROP TABLE waits").unwrap();
    }
    drop(store);

    // Back: this release serves the store again.
    let mut s = Script::start(root, s.clock);
    if start_again {
        s.runtime.shutdown().unwrap();
        s = Script::start(root, s.clock);
    }
    let (after, journal_after) = kept(&mut s, sessions);
    assert_eq!(after, before, "{:?}", s.trace);
    // No earlier entry changed, and the chain verifies.
    assert!(
        journal_after.starts_with(&journal_before),
        "the journal from before the change is not the start of the journal after it: {:?}",
        s.trace
    );
    s
}

/// A parent delegates to a child, the child parks on a wait, and mail
/// arrives for the child. The release changes at one point, forward and
/// back, and the process stops at one point of the change.
#[test]
fn release_change_and_mail() {
    use ChangeAt::{
        AfterTheMailArrives, BeforeTheDelegation, WhileTheChildIsParked, WhileTheChildRuns,
    };
    for at in [
        BeforeTheDelegation,
        WhileTheChildRuns,
        WhileTheChildIsParked,
        AfterTheMailArrives,
    ] {
        for stop in [
            StopAt::AfterTheStop,
            StopAt::AfterTheDrain,
            StopAt::DuringTheProjectionBuild,
            StopAt::BeforeTheReleaseIsPermanent,
        ] {
            eprintln!("release_change_and_mail at={at:?} stop={stop:?}");
            let tmp = TempDir::new().unwrap();
            let mut s = Script::open(tmp.path());
            // The second start comes at once when no turn is in the queue.
            // After the mail arrived, the turn that it woke is in the queue:
            // the second start then comes at the next turn boundary.
            let again = stop == StopAt::BeforeTheReleaseIsPermanent;
            let again_at_the_boundary = again && at == AfterTheMailArrives;
            let again_at_once = again && !again_at_the_boundary;
            let first = s.submit("root");
            s.finish(first, vec![]);
            if at == BeforeTheDelegation {
                s = change_the_release(s, tmp.path(), stop, again_at_once, &["root"]);
            }

            let parent = s.submit("root");
            let child = s.delegate("root");
            let id = child.session.clone();
            if at == WhileTheChildRuns {
                // A restart waits for the turns that run. They reach their
                // turn boundaries while the runtime holds new turns back.
                s.runtime.drain(60_000).unwrap();
            }
            s.park(child, None);
            s.park_on_children(parent);
            assert_eq!(s.runtime.status().unwrap().active_waits, 2, "{:?}", s.trace);
            if at == WhileTheChildRuns || at == WhileTheChildIsParked {
                s = change_the_release(s, tmp.path(), stop, again_at_once, &["root", &id]);
            }

            if at == AfterTheMailArrives {
                // The mail arrives while a restart waits: the turn it wakes
                // stays in the queue, and the change finds it there.
                s.runtime.drain(60_000).unwrap();
            }
            s.runtime.ingest(super::super::parking::approval()).unwrap();
            if at == AfterTheMailArrives {
                s.clock.advance(&s.runtime, 0);
                assert!(s.turns.try_recv().is_err(), "{:?}", s.trace);
                s = change_the_release(s, tmp.path(), stop, false, &["root", &id]);
            }

            // The child receives its mail one time.
            let woken = s.claim(&id);
            assert_eq!(woken.event, "runtime.wait.matched", "{:?}", s.trace);
            // A second delivery of the same mail wakes nobody.
            s.runtime.ingest(super::super::parking::approval()).unwrap();
            if again_at_the_boundary {
                // A restart waits for the turn that runs, and the turn that
                // its result wakes stays in the queue.
                s.runtime.drain(60_000).unwrap();
            }
            s.finish(woken, vec![]);
            if again_at_the_boundary {
                s.clock.advance(&s.runtime, 0);
                assert!(s.turns.try_recv().is_err(), "{:?}", s.trace);
                s.runtime.shutdown().unwrap();
                s = Script::start(tmp.path(), s.clock);
            }
            // The parent receives the result one time.
            let joined = s.claim("root");
            assert_eq!(joined.event, "runtime.wait.matched", "{:?}", s.trace);
            s.finish(joined, vec![]);
            s.drain();

            let child_id = id.clone();
            let (root_turns, child_turns, attempts, matched) = s
                .runtime
                .query(move |db| {
                    let projection = crate::Projection::new(db);
                    // The mail itself is an item with no session and no
                    // attempt. Every other item is a turn.
                    let attempts: Vec<_> = db
                        .list_queue_items()
                        .unwrap()
                        .iter()
                        .filter(|item| item.session_id().is_some())
                        .map(ansi_dispatch::QueueItem::attempt_count)
                        .collect();
                    let matched = db
                        .list_events(&EventFilter {
                            event_type: Some("runtime.wait.matched".to_owned()),
                            ..EventFilter::default()
                        })
                        .unwrap()
                        .len();
                    (
                        projection.turns("root").unwrap().len(),
                        projection.turns(&child_id).unwrap().len(),
                        attempts,
                        matched,
                    )
                })
                .unwrap();
            // No turn ran two times: each queue item has one attempt, and
            // each session has the turns of the scenario and no more.
            assert_eq!((root_turns, child_turns), (3, 2), "{:?}", s.trace);
            assert_eq!(attempts, vec![1; 5], "{:?}", s.trace);
            assert_eq!(matched, 2, "{:?}", s.trace);
            assert_eq!(result_counts(&s.runtime).0, 1, "{:?}", s.trace);
            assert_eq!(s.runtime.status().unwrap().active_waits, 0, "{:?}", s.trace);
            let (_kept, _journal) = kept(&mut s, &["root", &id]);
            s.runtime.shutdown().unwrap();
        }
    }
}
