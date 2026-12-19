//! Exercise the real mailbox, worker threads and store in a chosen order.
//! A script releases one worker at a time. Only the watchdog uses real time.
use super::*;
use ansi_dispatch::{AttemptControl, QueueItemStatus};
use serde_json::json;

struct Turn {
    session: String,
    event: String,
    /// Where the turn took its input in the journal.
    cursor: Option<u64>,
    item: QueueItemId,
    cancel: CancellationToken,
    release: mpsc::Sender<AgentExecution>,
}

struct Script {
    db: PathBuf,
    clock: Arc<clock::Inputs>,
    runtime: Runtime,
    turns: mpsc::Receiver<Turn>,
    trace: Vec<String>,
}

impl Script {
    fn open(root: &Path) -> Self {
        Self::start(root, clock::Inputs::new())
    }

    fn start(root: &Path, clock: Arc<clock::Inputs>) -> Self {
        let db = root.join("ansi.sqlite");
        let (send, turns) = mpsc::channel();
        let runner = Arc::new(move |task: AgentTask, cancel: CancellationToken| {
            let (release, receive) = mpsc::channel();
            send.send(Turn {
                cancel,
                session: task.session_id,
                cursor: task.event.cursor,
                event: task.event.event_type,
                item: task.queue_item_id.parse().unwrap(),
                release,
            })
            .unwrap();
            receive
                .recv_timeout(Duration::from_secs(15))
                .expect("script left worker blocked")
        });
        let runtime = clock
            .start(|| {
                Runtime::start_with_test_agent_runner(&db, project(&root.join("repo")), runner)
            })
            .unwrap();
        Self {
            db,
            clock,
            runtime,
            turns,
            trace: vec![],
        }
    }

    fn control(&mut self, command: Value) -> Value {
        self.trace.push(command.to_string());
        self.runtime
            .session_control(command.as_object().unwrap().clone())
            .unwrap()
    }

    fn submit(&mut self, id: &str) -> Turn {
        self.control(json!({"action":"send","agent":"worker","id":id,"text":"run"}));
        self.claim(id)
    }

    fn delegate(&mut self, parent: &str) -> Turn {
        let revision = self.runtime.revision_id.lock().unwrap().clone();
        let child=self.control(json!({"origin":"namespace","action":"admit","parent":parent,"agent":"worker","revision_id":revision,"key":"child","objective":"work"}));
        self.claim(child["id"].as_str().unwrap())
    }

    fn claim(&mut self, id: &str) -> Turn {
        let turn = self
            .turns
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("missing claim for {id} after {:?}", self.trace));
        assert_eq!(turn.session, id, "{:?}", self.trace);
        self.trace
            .push(format!("claim {id} {} {}", turn.item, turn.event));
        turn
    }

    fn finish(&mut self, turn: Turn, controls: Vec<AttemptControl>) {
        let item = turn.item;
        self.trace.push(format!("finish {item}"));
        let mut wake = self.runtime.subscribe();
        let now = self.runtime.query(|_| current_time_ms().unwrap()).unwrap();
        turn.release
            .send(AgentExecution::Completed(AttemptCompletion::new(
                format_timestamp(now).unwrap(),
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                controls,
            )))
            .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            for _ in 0..32 {
                tokio::time::timeout(Duration::from_secs(10), wake.changed())
                    .await
                    .unwrap_or_else(|_| panic!("stalled at {item} {:?}", self.trace))
                    .unwrap();
                let id = item.clone();
                let state = self
                    .runtime
                    .query(move |db| db.queue_item(&id).unwrap().unwrap().status())
                    .unwrap();
                if matches!(
                    state,
                    QueueItemStatus::Completed | QueueItemStatus::Cancelled
                ) {
                    return;
                }
            }
            panic!("exceeded wake budget at {item} {:?}", self.trace)
        });
    }

    fn park(&mut self, turn: Turn, after: Option<i64>) {
        let now = self.runtime.query(|_| current_time_ms().unwrap()).unwrap();
        let handle = ansi_dispatch::wait_handle(&turn.item, 0);
        let watch = format!("watch_{}", turn.item);
        self.finish(
            turn,
            vec![
                AttemptControl::wait(
                    handle.to_string(),
                    "approval.granted",
                    Map::new(),
                    after.map(|ms| format_timestamp(now + ms).unwrap()),
                    0,
                ),
                AttemptControl::watch(
                    watch,
                    ansi_dispatch::WaitArm::new("note.posted", Map::new(), Map::new()),
                    1,
                ),
            ],
        );
    }

    /// Ends a turn of a parent with a wait for the result of each of its
    /// children, as a manager does.
    fn park_on_children(&mut self, turn: Turn) {
        let parent = turn.session.clone();
        let cursor = turn
            .cursor
            .expect("the input of the turn is in the journal");
        let children = self
            .runtime
            .query(move |db| crate::services::events::child_states(db, &parent).unwrap())
            .unwrap();
        let arms = crate::services::events::arms_for_children(&children, cursor);
        let handle = ansi_dispatch::wait_handle(&turn.item, 0);
        self.finish(
            turn,
            vec![AttemptControl::wait_set(
                handle.to_string(),
                arms,
                ansi_dispatch::WaitMode::All,
                None,
                0,
            )],
        );
    }

    fn drain(&mut self) {
        self.clock.advance(&self.runtime, 0);
        let status = self.runtime.status().unwrap();
        assert_eq!(
            status.active_agents, 0,
            "undrained {status:?} {:?}",
            self.trace
        );
        assert!(self.turns.try_recv().is_err(), "{:?}", self.trace);
    }
}

#[test]
fn scripted_wait_deadline_is_repeatable() {
    let scenario = || {
        let temp = TempDir::new().unwrap();
        let mut script = Script::open(temp.path());
        let turn = script.submit("solo");
        script.park(turn, Some(1000));
        script.clock.advance(&script.runtime, 999);
        script.drain();
        assert_eq!(script.runtime.status().unwrap().active_waits, 1);
        script.clock.advance(&script.runtime, 1);
        let deadline = script.claim("solo");
        assert!(deadline.event.starts_with("runtime.wait."));
        script.finish(deadline, vec![]);
        script.clock.advance(&script.runtime, 1);
        script.drain();
        script.runtime.shutdown().unwrap();
        assert!(script.db.exists());
        script.trace
    };
    assert_eq!(scenario(), scenario());
}

#[test]
fn scripted_cancel_before_delivery() {
    let temp = TempDir::new().unwrap();
    let mut script = Script::open(temp.path());
    let root = script.submit("parent");
    let child = script.delegate("parent");
    script.park(child, None);
    script.park(root, None);
    script.control(json!({"action":"cancel","id":"parent","cascade":true}));
    script.runtime.ingest(super::parking::approval()).unwrap();
    script.drain();
    assert_eq!(script.runtime.status().unwrap().active_waits, 0);
    script.runtime.shutdown().unwrap();
}

/// Fail one SQLite write on a disposable database, then lose the process
/// without running any Rust destructors. The parent sees only committed WAL.
#[test]
fn abrupt_exit_at_cancellation_boundary() {
    const CASE: &str = "ANSI_TEST_CANCEL_BOUNDARY";
    const LOST: i32 = 86;
    if let Some(point) = std::env::var_os(CASE) {
        let root = std::env::current_dir().unwrap();
        let db = root.join("ansi.sqlite");
        let runtime =
            Runtime::start_without_agents_for_test(&db, project(&root.join("repo"))).unwrap();
        runtime
            .session_control(
                json!({"action":"send","id":"solo","agent":"worker","text":"queued"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        let trigger = match point.to_str().unwrap() {
            "before" => "ansi.job.cancelled",
            "after" => "runtime.queue_item.cancel_requested",
            _ => panic!("unknown fault point"),
        };
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&format!("CREATE TRIGGER stop_here BEFORE INSERT ON journal_entries WHEN NEW.event_type='{trigger}' BEGIN SELECT RAISE(FAIL,'injected boundary'); END;")).unwrap();
        let error = runtime
            .session_control(
                json!({"action":"cancel","id":"solo","cascade":true})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("injected boundary"), "{error}");
        std::process::exit(LOST);
    }
    for point in ["before", "after"] {
        let dir = TempDir::new().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::tests::script::abrupt_exit_at_cancellation_boundary",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env(CASE, point)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(LOST), "{point}");
        let db = dir.path().join("ansi.sqlite");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("DROP TRIGGER stop_here")
            .unwrap();
        let mut count = None;
        for _ in 0..2 {
            let runtime =
                Runtime::start_without_agents_for_test(&db, project(&dir.path().join("repo")))
                    .unwrap();
            let (outcome, events) = runtime
                .query(|db| {
                    let turns = crate::Projection::new(db).turns("solo").unwrap();
                    (
                        turns[0].status(),
                        db.list_events(&EventFilter::default()).unwrap().len(),
                    )
                })
                .unwrap();
            assert_eq!(
                outcome == QueueItemStatus::Cancelled,
                point == "after",
                "{point}"
            );
            assert_eq!(
                events,
                *count.get_or_insert(events),
                "repeat recovery at {point}"
            );
            runtime.shutdown().unwrap();
        }
    }
}

#[test]
fn stalled_script_names_the_blocked_claim() {
    let temp = TempDir::new().unwrap();
    let mut script = Script::open(temp.path());
    let turn = script.submit("stalled");
    let error = std::panic::catch_unwind(AssertUnwindSafe(|| script.drain())).unwrap_err();
    assert!(
        error
            .downcast_ref::<String>()
            .unwrap()
            .contains("claim stalled")
    );
    script.finish(turn, vec![]);
    script.drain();
    script.runtime.shutdown().unwrap();
}

#[test]
fn recover_listener_cleanup_without_cancelling_a_later_watch() {
    let temp = TempDir::new().unwrap();
    let mut script = Script::open(temp.path());
    let root = script.submit("parent");
    let child = script.delegate("parent");
    script.park(child, None);
    script.park(root, None);
    let conn = rusqlite::Connection::open(&script.db).unwrap();
    conn.execute_batch("CREATE TRIGGER stop_cleanup BEFORE INSERT ON journal_entries WHEN NEW.event_type='runtime.watch.removed' BEGIN SELECT RAISE(FAIL,'interrupt removal'); END;").unwrap();
    let err = script
        .runtime
        .session_control(
            json!({"action":"cancel","id":"parent","cascade":true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("interrupt removal"), "{err}");
    conn.execute_batch("DROP TRIGGER stop_cleanup").unwrap();
    script.runtime.shutdown().unwrap();
    let mut script = Script::start(temp.path(), script.clock);
    script.drain();
    assert_eq!(script.runtime.status().unwrap().active_waits, 0);
    assert_eq!(super::parking::watches(&script.runtime, "parent"), 0);
    let later = script.submit("parent");
    script.park(later, None);
    script.control(json!({"action":"cancel","id":"parent"}));
    script.runtime.shutdown().unwrap();
    for _ in 0..2 {
        let runtime = Script::start(temp.path(), script.clock.clone()).runtime;
        assert_eq!(runtime.status().unwrap().active_waits, 1);
        assert_eq!(super::parking::watches(&runtime, "parent"), 1);
        runtime.shutdown().unwrap();
    }
}

#[test]
fn childless_cascade_prevents_late_delivery_after_restart() {
    for cascade in [true, false] {
        let temp = TempDir::new().unwrap();
        let mut script = Script::open(temp.path());
        let root = script.submit("solo");
        script.park(root, None);
        script.control(json!({"action":"cancel","id":"solo","cascade":cascade}));
        script.runtime.shutdown().unwrap();
        let mut script = Script::start(temp.path(), script.clock);
        script.runtime.ingest(super::parking::approval()).unwrap();
        if !cascade {
            let turn = script.claim("solo");
            script.finish(turn, vec![]);
        }
        script.drain();
        script.runtime.shutdown().unwrap();
    }
}

#[test]
fn one_wait_receives_one_continuation_across_duplicate_delivery_and_reopen() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let turn = script.submit("solo");
    script.park(turn, Some(1000));
    let show = json!({"action":"show","id":"solo"});
    assert_eq!(script.control(show.clone())["status"], "waiting");
    script.runtime.shutdown().unwrap();
    let mut script = Script::start(dir.path(), script.clock);
    assert_eq!(script.control(show.clone())["status"], "waiting");
    script.runtime.ingest(super::parking::approval()).unwrap();
    let resume = script.claim("solo");
    script.runtime.ingest(super::parking::approval()).unwrap();
    assert_eq!(script.control(show.clone())["status"], "running");
    script.finish(resume, vec![]);
    script.runtime.shutdown().unwrap();
    let mut script = Script::start(dir.path(), script.clock);
    script.clock.advance(&script.runtime, 1001);
    script.runtime.ingest(super::parking::approval()).unwrap();
    script.drain();
    assert_eq!(script.control(show)["status"], "completed");
    assert_eq!(
        script
            .runtime
            .query(|db| (
                db.list_events(&EventFilter {
                    event_type: Some("runtime.wait.matched".to_owned()),
                    ..EventFilter::default()
                })
                .unwrap()
                .len(),
                crate::Projection::new(db).turns("solo").unwrap().len()
            ))
            .unwrap(),
        (1, 2)
    );
    script.runtime.shutdown().unwrap();
}

#[test]
fn a_release_records_itself_once_across_restarts() {
    let dir = TempDir::new().unwrap();
    let releases = |runtime: &Runtime| {
        runtime
            .query(|db| {
                (
                    db.list_events(&EventFilter {
                        event_type: Some(ansi_dispatch::RELEASE_STARTED_EVENT.to_owned()),
                        ..EventFilter::default()
                    })
                    .unwrap()
                    .len(),
                    db.last_release().unwrap(),
                )
            })
            .unwrap()
    };
    let current = Some(ansi_dispatch::Release::current());

    let mut script = Script::open(dir.path());
    assert_eq!(releases(&script.runtime), (1, current.clone()));
    let turn = script.submit("solo");
    script.park(turn, Some(1000));
    script.runtime.shutdown().unwrap();

    // The same release serves the store again and adds no entry. The parked
    // session is the one the first runtime left.
    let mut script = Script::start(dir.path(), script.clock);
    assert_eq!(releases(&script.runtime), (1, current));
    assert_eq!(
        script.control(json!({"action":"show","id":"solo"}))["status"],
        "waiting"
    );
    script.runtime.shutdown().unwrap();
}

#[test]
fn a_parked_session_wakes_once_after_the_projections_change_layout() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let turn = script.submit("solo");
    script.park(turn, Some(1000));
    let show = json!({"action":"show","id":"solo"});
    assert_eq!(script.control(show.clone())["status"], "waiting");
    script.runtime.shutdown().unwrap();

    // A release with a newer projection layout served the store and stopped.
    // This release reads the whole journal, so it builds its own projections
    // again and the session is parked on the same wait.
    rusqlite::Connection::open(&script.db)
        .unwrap()
        .execute_batch(
            "ALTER TABLE waits ADD COLUMN future TEXT;
             UPDATE dispatch_schema SET projection_epoch = 99;",
        )
        .unwrap();
    let mut script = Script::start(dir.path(), script.clock);
    assert_eq!(script.control(show.clone())["status"], "waiting");

    script.runtime.ingest(super::parking::approval()).unwrap();
    let resume = script.claim("solo");
    script.runtime.ingest(super::parking::approval()).unwrap();
    script.finish(resume, vec![]);
    script.drain();
    assert_eq!(script.control(show)["status"], "completed");
    assert_eq!(
        script
            .runtime
            .query(|db| (
                db.list_events(&EventFilter {
                    event_type: Some("runtime.wait.matched".to_owned()),
                    ..EventFilter::default()
                })
                .unwrap()
                .len(),
                crate::Projection::new(db).turns("solo").unwrap().len()
            ))
            .unwrap(),
        (1, 2)
    );
    script.runtime.shutdown().unwrap();
}

#[test]
fn a_drain_holds_new_turns_and_ends_at_its_end_time() {
    let temp = TempDir::new().unwrap();
    let mut script = Script::open(temp.path());
    let running = script.submit("first");
    script.runtime.drain(1000).unwrap();
    assert!(script.runtime.status().unwrap().draining);

    // Work that arrives during the drain stays queued.
    script.control(json!({"action":"send","agent":"worker","id":"second","text":"run"}));
    script.clock.advance(&script.runtime, 0);
    assert_eq!(script.runtime.status().unwrap().active_agents, 1);
    assert!(script.turns.try_recv().is_err(), "{:?}", script.trace);

    // The turn that runs reaches its boundary and its result is durable.
    script.finish(running, vec![]);
    let status = script.runtime.status().unwrap();
    assert_eq!((status.active_agents, status.draining), (0, true));
    assert!(script.turns.try_recv().is_err(), "{:?}", script.trace);

    // No restart comes. The drain ends at its end time, not before, and the
    // held turn starts once.
    script.clock.advance(&script.runtime, 999);
    assert!(script.runtime.status().unwrap().draining);
    assert!(script.turns.try_recv().is_err(), "{:?}", script.trace);
    script.clock.advance(&script.runtime, 1);
    let held = script.claim("second");
    assert!(!script.runtime.status().unwrap().draining);
    script.finish(held, vec![]);
    script.drain();
    assert_eq!(
        script
            .runtime
            .query(|db| crate::Projection::new(db).turns("second").unwrap().len())
            .unwrap(),
        1
    );
    script.runtime.shutdown().unwrap();
}

#[test]
fn a_drain_starts_only_the_children_of_a_turn_that_runs() {
    let temp = TempDir::new().unwrap();
    let mut script = Script::open(temp.path());
    let parent = script.submit("parent");
    script.runtime.drain(60_000).unwrap();

    // The parent turn runs and cannot end without its child, so the child
    // starts during the drain.
    let child = script.delegate("parent");
    script.finish(child, vec![]);
    script.finish(parent, vec![]);
    assert_eq!(script.runtime.status().unwrap().active_agents, 0);

    // The parent has no turn running now. Nothing that runs waits for a new
    // child, so its turn stays queued until the drain ends.
    let revision = script.runtime.revision_id.lock().unwrap().clone();
    let later = script.control(json!({"origin":"namespace","action":"admit","parent":"parent","agent":"worker","revision_id":revision,"key":"later","objective":"work"}));
    let later = later["id"].as_str().unwrap().to_owned();
    script.clock.advance(&script.runtime, 0);
    assert_eq!(script.runtime.status().unwrap().active_agents, 0);
    assert!(script.turns.try_recv().is_err(), "{:?}", script.trace);

    script.runtime.resume().unwrap();
    assert!(!script.runtime.status().unwrap().draining);
    let held = script.claim(&later);
    script.finish(held, vec![]);
    script.drain();
    script.runtime.shutdown().unwrap();
}

#[test]
fn a_drain_does_not_survive_a_restart_and_held_work_runs_once_after_it() {
    let temp = TempDir::new().unwrap();
    let mut script = Script::open(temp.path());
    script.runtime.drain(60_000).unwrap();
    script.control(json!({"action":"send","agent":"worker","id":"solo","text":"run"}));
    script.clock.advance(&script.runtime, 0);
    assert_eq!(script.runtime.status().unwrap().active_agents, 0);
    assert!(script.turns.try_recv().is_err(), "{:?}", script.trace);
    script.runtime.shutdown().unwrap();

    // The runtime that starts is not draining. The work that arrived during
    // the drain runs in it, one time.
    let mut script = Script::start(temp.path(), script.clock);
    assert!(!script.runtime.status().unwrap().draining);
    let held = script.claim("solo");
    script.finish(held, vec![]);
    script.drain();
    assert_eq!(
        script
            .runtime
            .query(|db| crate::Projection::new(db).turns("solo").unwrap().len())
            .unwrap(),
        1
    );
    script.runtime.shutdown().unwrap();
}

fn result_counts(runtime: &Runtime) -> (usize, usize) {
    runtime
        .query(|db| {
            let count = |kind: &str| {
                db.list_events(&EventFilter {
                    event_type: Some(kind.to_owned()),
                    ..EventFilter::default()
                })
                .unwrap()
                .len()
            };
            (count("ansi.job.result"), count("ansi.job.joined"))
        })
        .unwrap()
}

#[test]
fn an_unreadable_wait_cannot_make_a_parked_session_look_complete() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let turn = script.submit("solo");
    script.park(turn, None);
    script.runtime.shutdown().unwrap();
    let db = Dispatch::open_read_only(&script.db).unwrap();
    let summary = || crate::runtime_services::session_status(&db, "solo", None);
    assert_eq!(summary().unwrap()["status"], "waiting");
    rusqlite::Connection::open(&script.db)
        .unwrap()
        .execute_batch("ALTER TABLE waits RENAME TO unavailable_waits")
        .unwrap();
    assert!(summary().is_err());
}

#[test]
fn summary_picks_the_latest_result_for_its_own_turn() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let first = script.submit("solo");
    let previous = first.item.clone();
    script.finish(first, vec![]);
    let second = script.submit("solo");
    let current = second.item.clone();
    script.finish(second, vec![]);
    script
        .runtime
        .mutate(move |db| {
            for (item, text) in [
                (&current, "draft"),
                (&current, "final"),
                (&previous, "late"),
            ] {
                append_child_fact(
                    db,
                    "result",
                    "solo",
                    "solo",
                    json!({"queue_item_id":item.as_str(),"summary":text}),
                    None,
                )
                .unwrap();
            }
        })
        .unwrap();
    let status = script.control(json!({"action":"show","id":"solo"}));
    assert_eq!(status["result"]["summary"], "final");
    script.runtime.shutdown().unwrap();
}

#[test]
fn a_failed_child_result_is_retried_without_new_journal_entries() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let root = script.submit("parent");
    let child = script.delegate("parent");
    script.finish(root, vec![]);
    let conn = rusqlite::Connection::open(&script.db).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_result BEFORE INSERT ON journal_entries WHEN NEW.event_type='ansi.job.result' BEGIN SELECT RAISE(FAIL,'interrupt result'); END;").unwrap();
    script.finish(child, vec![]);
    assert_eq!(result_counts(&script.runtime), (0, 0));
    // Repair storage without appending an event or restarting the actor.
    conn.execute_batch("DROP TRIGGER reject_result").unwrap();
    script.clock.advance(&script.runtime, 1_000);
    assert_eq!(result_counts(&script.runtime), (1, 1));
    script.runtime.shutdown().unwrap();
}

#[test]
fn the_latest_child_turn_joins_once_after_a_failed_join_and_reopen() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let root = script.submit("parent");
    let child = script.delegate("parent");
    let id = child.session.clone();
    script.finish(root, vec![]);
    let follow = script.control(json!({"action":"send","id":id,"text":"again"}));
    script.finish(child, vec![]);
    let latest = script.claim(&id);
    assert_eq!(result_counts(&script.runtime), (0, 0));
    let conn = rusqlite::Connection::open(&script.db).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_join BEFORE INSERT ON journal_entries WHEN NEW.event_type='ansi.job.joined' BEGIN SELECT RAISE(FAIL,'interrupt join'); END;").unwrap();
    script.finish(latest, vec![]);
    assert_eq!(result_counts(&script.runtime), (1, 0));
    script.runtime.shutdown().unwrap();
    conn.execute_batch("DROP TRIGGER reject_join").unwrap();
    for _ in 0..2 {
        let mut reopened = Script::start(dir.path(), script.clock.clone());
        reopened.drain();
        let status = reopened.control(json!({"action":"show","id":id}));
        assert_eq!(
            status["result"]["queue_item_id"],
            follow["queued"]["queue_item_id"]
        );
        assert_eq!(status["result"]["status"], status["status"]);
        assert_eq!(result_counts(&reopened.runtime), (1, 1));
        reopened.runtime.shutdown().unwrap();
    }
}

#[test]
fn overdue_wait_is_refreshed_even_when_the_next_batch_is_full_of_reads() {
    let dir = TempDir::new().unwrap();
    let mut script = Script::open(dir.path());
    let turn = script.submit("solo");
    script.park(turn, Some(500));
    script.drain();
    let (ready, blocked) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    script
        .runtime
        .sender
        .send(RuntimeCommand::Query {
            query: Box::new(move |_| {
                ready.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).unwrap();
            }),
        })
        .unwrap();
    blocked.recv_timeout(Duration::from_secs(5)).unwrap();
    script.clock.elapse(500);
    let mut replies = Vec::new();
    for _ in 0..=ACTOR_BATCH {
        let (reply, received) = mpsc::channel();
        script
            .runtime
            .sender
            .send(RuntimeCommand::Status { reply })
            .unwrap();
        replies.push(received);
    }
    release.send(()).unwrap();
    let last = replies
        .pop()
        .unwrap()
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let resume = script.claim("solo");
    script.finish(resume, vec![]);
    script.runtime.shutdown().unwrap();
    assert_eq!(last.active_waits, 0, "a command won every deadline race");
}

mod bounded;
