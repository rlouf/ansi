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
