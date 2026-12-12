//! Admitting children: tree limits, durable cancellation guards,
//! idempotent admission, and per-tree concurrent execution bounds.

use super::*;

#[test]
fn admission_observes_durable_cancellation_before_the_worker_receives_its_signal() {
    let temporary = TempDir::new().unwrap();
    let revision = project(temporary.path());
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = std::sync::Mutex::new(released);
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
        Arc::new(move |task, _cancellation| {
            started
                .send((task.session_id.clone(), task.queue_item_id.clone()))
                .unwrap();
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            completed_agent_execution()
        }),
    )
    .unwrap();
    runtime.ingest(draft(1)).unwrap();
    let (parent_session, item) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    runtime
        .mutate(move |dispatch| {
            dispatch.cancel_queue_item(
                &item.parse().unwrap(),
                None,
                Some("cancel before signalling"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(current_time_ms().unwrap()),
                    runtime_identity(current_time_ms().unwrap()),
                ),
            )
        })
        .unwrap()
        .unwrap();
    let error = runtime
        .session_control(
            serde_json::json!({
                "action": "admit",
                "origin": "namespace",
                "parent": parent_session,
                "agent": "worker",
                "revision_id": revision.revision_id(),
                "objective": "must not start",
                "key": "racing-child"
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap_err();
    release.send(()).unwrap();
    assert!(error.to_string().contains("durable cancellation request"));
    runtime.shutdown().unwrap();
}

#[test]
fn child_admission_is_idempotent_and_records_delegation_context() {
    let (_temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .expect("admit");
    let again = runtime
        .session_control(request.as_object().unwrap().clone())
        .expect("retry");
    assert_eq!(first["id"], again["id"]);
    assert_eq!(first["parent_session"], "parent");
    assert_eq!(first["parent_cursor"], 0);
    assert_eq!(first["status"], "queued");
    let directory = PathBuf::from(first["workspace"]["directory"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(directory.join("input")).unwrap(),
        "dirty input"
    );
    let events = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    let messages: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "session.message.requested")
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].payload["context"]["delegation"]["session_id"],
        first["id"]
    );
    assert_eq!(
        messages[0].payload["context"]["delegation"]["workspace"]["directory"],
        first["workspace"]["directory"]
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn admission_refuses_depth_and_outstanding_limits() {
    let (_temporary, runtime, request) = child_runtime();
    runtime.mutate(|dispatch| append_child_fact(dispatch, "limits", "parent", "parent",
        serde_json::json!({"limits": {"max_depth": 1, "max_outstanding": 1, "max_executing": 1}}),
        Some("job-limits:parent".to_owned()))).unwrap().unwrap();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let mut next = request.clone();
    next["key"] = Value::String("second".to_owned());
    assert!(
        runtime
            .session_control(next.as_object().unwrap().clone())
            .unwrap_err()
            .to_string()
            .contains("outstanding job limit")
    );
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    next["parent"] = Value::String(id);
    assert!(
        runtime
            .session_control(next.as_object().unwrap().clone())
            .unwrap_err()
            .to_string()
            .contains("maximum depth")
    );
    let list = runtime
        .session_control(
            serde_json::json!({"action": "list"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    runtime.shutdown().unwrap();
}

#[test]
fn tree_max_executing_caps_one_tree_without_blocking_unrelated_trees() {
    let (temporary, runtime, mut request) = child_runtime();
    let repository = temporary.path().join("repository");
    let other_repo = repository.clone();
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event("other-parent", &other_repo, 2))?;
            append_child_fact(
                dispatch,
                "limits",
                "parent",
                "parent",
                serde_json::json!({"limits": {"max_depth": 2, "max_outstanding": 8, "max_executing": 1}}),
                Some("job-limits:parent".to_owned()),
            )
        })
        .unwrap()
        .unwrap();

    // Two children in the capped tree ("parent"), plus one child in an unrelated tree ("other-parent").
    request["key"] = Value::String("tree-a-1".to_owned());
    let first_a = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    request["key"] = Value::String("tree-a-2".to_owned());
    let second_a = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    request["parent"] = Value::String("other-parent".to_owned());
    request["key"] = Value::String("tree-b-1".to_owned());
    let first_b = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    runtime.shutdown().unwrap();

    let (started_tx, started_rx) = mpsc::channel();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release_flag = Arc::clone(&released);
    let revision = project(&repository);
    let runtime = Runtime::start_interactive_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            started_tx.send(task.session_id.clone()).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !release_flag.load(std::sync::atomic::Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            completed_agent_execution()
        }),
    )
    .unwrap();

    let first_two = [
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
    ];
    assert!(
        first_two.contains(&first_b),
        "unrelated tree child must run while capped tree is at max_executing=1: {first_two:?}"
    );
    assert!(
        !(first_two.contains(&first_a) && first_two.contains(&second_a)),
        "capped tree must not run two children concurrently: {first_two:?}"
    );
    assert!(
        started_rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "second child of capped tree must wait until first completes"
    );

    released.store(true, std::sync::atomic::Ordering::SeqCst);
    let third = started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(third == first_a || third == second_a);
    runtime.shutdown().unwrap();
}

/// A manager turn on `parent` with three admitted children, and what its
/// agents report. The manager's first turn ends on a wait for every child;
/// `scripted` says how long each turn holds before it finishes.
struct Managed {
    _temporary: TempDir,
    runtime: Runtime,
    children: Vec<String>,
    reports: mpsc::Receiver<(String, String, Map<String, Value>)>,
    manager_may_wait: Arc<std::sync::atomic::AtomicBool>,
    children_may_finish: Arc<std::sync::atomic::AtomicUsize>,
    /// The most children that were running at one time.
    most_running: Arc<std::sync::atomic::AtomicUsize>,
}

fn managed(deadline_after_ms: Option<i64>) -> Managed {
    managed_in(deadline_after_ms, Lanes::server())
}

fn managed_in(deadline_after_ms: Option<i64>, lanes: Lanes) -> Managed {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (temporary, runtime, mut request) = child_runtime();
    let children: Vec<String> = (0..3)
        .map(|index| {
            request["key"] = Value::String(format!("report-{index}"));
            runtime
                .session_control(request.as_object().unwrap().clone())
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let revision = project(&temporary.path().join("repository"));
    let message = ansi_dispatch::SessionMessageRequest::new(
        "manage",
        "worker",
        "parent".parse().unwrap(),
        revision.revision_id(),
        "manager-run".parse().unwrap(),
    );
    let now = current_time_ms().unwrap();
    let identities = ansi_dispatch::SessionMessageIdentities::new(
        runtime_identity(now),
        runtime_identity(now),
        runtime_identity(now),
    );
    runtime
        .mutate(move |dispatch| dispatch.submit_session_message(&message, identities))
        .unwrap()
        .unwrap();
    runtime.shutdown().unwrap();

    let readers = Arc::new(std::sync::OnceLock::<Arc<crate::journal_read::SharedReaders>>::new());
    let journal = Arc::clone(&readers);
    let (report, reports) = mpsc::channel();
    let manager_may_wait = Arc::new(AtomicBool::new(false));
    let children_may_finish = Arc::new(AtomicUsize::new(0));
    let (may_wait, may_finish) = (
        Arc::clone(&manager_may_wait),
        Arc::clone(&children_may_finish),
    );
    let order = children.clone();
    let hold = move |ready: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
    };
    let running = Arc::new(AtomicUsize::new(0));
    let most_running = Arc::new(AtomicUsize::new(0));
    let (now_running, peak) = (Arc::clone(&running), Arc::clone(&most_running));
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            let kind = task.event.event_type.clone();
            report
                .send((
                    task.session_id.clone(),
                    kind.clone(),
                    task.event.payload.clone(),
                ))
                .unwrap();
            if let Some(index) = order.iter().position(|child| *child == task.session_id) {
                peak.fetch_max(
                    now_running.fetch_add(1, Ordering::SeqCst) + 1,
                    Ordering::SeqCst,
                );
                // The first `children_may_finish` children are let go.
                hold(&|| may_finish.load(Ordering::SeqCst) > index);
                now_running.fetch_sub(1, Ordering::SeqCst);
                return completed_agent_execution();
            }
            if kind.starts_with("runtime.wait.") {
                return completed_agent_execution();
            }
            hold(&|| may_wait.load(Ordering::SeqCst));
            let journal = loop {
                if let Some(journal) = journal.get() {
                    break journal;
                }
                thread::sleep(Duration::from_millis(1));
            };
            let known = journal
                .read(|dispatch| crate::services::events::child_states(dispatch, "parent"))
                .unwrap();
            let arms = crate::services::events::arms_for_children(
                &known,
                task.event.cursor.expect("the turn's input is journaled"),
            );
            let deadline = deadline_after_ms
                .map(|after| format_timestamp(current_time_ms().unwrap() + after).unwrap());
            let qid: QueueItemId = task.queue_item_id.parse().unwrap();
            AgentExecution::Completed(AttemptCompletion::new(
                "2026-08-13T00:00:00Z",
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                vec![ansi_dispatch::AttemptControl::wait_set(
                    ansi_dispatch::wait_handle(&qid, 0).to_string(),
                    arms,
                    ansi_dispatch::WaitMode::All,
                    deadline,
                    0,
                )],
            ))
        }),
        lanes,
    )
    .unwrap();
    let _set = readers.set(runtime.readers());
    Managed {
        _temporary: temporary,
        runtime,
        children,
        reports,
        manager_may_wait,
        children_may_finish,
        most_running,
    }
}

impl Managed {
    /// Waits for the manager's next turn and returns what it was given.
    fn continuation(&self) -> (String, Map<String, Value>) {
        loop {
            let (session, kind, payload) =
                self.reports.recv_timeout(Duration::from_secs(10)).unwrap();
            if session == "parent" && kind.starts_with("runtime.wait.") {
                return (kind, payload);
            }
        }
    }

    fn wait_until(&self, what: &str, ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The child sessions whose results a continuation carries.
    fn reported(payload: &Map<String, Value>) -> Vec<String> {
        let mut sessions: Vec<String> = payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                assert_eq!(message["event_type"], "ansi.job.joined");
                assert_eq!(message["payload"]["result"]["status"], "completed");
                message["payload"]["session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        sessions.sort();
        sessions
    }
}

#[test]
fn a_manager_parks_on_its_children_and_resumes_once_with_every_result() {
    use std::sync::atomic::Ordering;
    let managed = managed(None);
    managed.manager_may_wait.store(true, Ordering::SeqCst);
    managed.wait_until("the manager never parked", || {
        managed.runtime.status().unwrap().active_waits == 1
    });
    // The manager's turn is over: only its three children hold a slot.
    assert_eq!(managed.runtime.status().unwrap().active_agents, 3);

    managed.children_may_finish.store(3, Ordering::SeqCst);
    let (kind, payload) = managed.continuation();
    assert_eq!(kind, "runtime.wait.matched");
    let mut expected = managed.children.clone();
    expected.sort();
    assert_eq!(Managed::reported(&payload), expected);
    // One continuation, not one per child.
    assert!(
        managed
            .reports
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    );
    managed.runtime.shutdown().unwrap();
}

#[test]
fn a_parked_manager_gets_three_children_through_a_single_delegated_slot() {
    use std::sync::atomic::Ordering;
    // As with ANSI_SUBAGENT_SLOTS=1: one delegated turn at a time.
    let managed = managed_in(None, Lanes::server().with_delegated_slots(1));
    managed.manager_may_wait.store(true, Ordering::SeqCst);
    managed.children_may_finish.store(3, Ordering::SeqCst);
    let (kind, payload) = managed.continuation();
    assert_eq!(kind, "runtime.wait.matched");
    let mut expected = managed.children.clone();
    expected.sort();
    assert_eq!(Managed::reported(&payload), expected);
    assert_eq!(managed.most_running.load(Ordering::SeqCst), 1);
    managed.runtime.shutdown().unwrap();
}

#[test]
fn a_manager_whose_deadline_passes_gets_what_finished_and_who_did_not() {
    use std::sync::atomic::Ordering;
    let managed = managed(Some(400));
    managed.manager_may_wait.store(true, Ordering::SeqCst);
    managed.children_may_finish.store(2, Ordering::SeqCst);

    let (kind, payload) = managed.continuation();
    assert_eq!(kind, "runtime.wait.timed_out");
    let mut finished = managed.children[..2].to_vec();
    finished.sort();
    assert_eq!(Managed::reported(&payload), finished);
    let unsatisfied = payload["unsatisfied"].as_array().unwrap();
    assert_eq!(unsatisfied.len(), 1);
    assert_eq!(
        unsatisfied[0]["fields"]["session_id"],
        managed.children[2].as_str()
    );
    managed.children_may_finish.store(3, Ordering::SeqCst);
    managed.runtime.shutdown().unwrap();
}

#[test]
fn a_wait_on_children_that_already_finished_resumes_when_the_turn_commits() {
    use std::sync::atomic::Ordering;
    let managed = managed(None);
    managed.children_may_finish.store(3, Ordering::SeqCst);
    let readers = managed.runtime.readers();
    managed.wait_until("the children were never joined", || {
        readers
            .read(|dispatch| crate::services::events::child_states(dispatch, "parent"))
            .unwrap()
            .iter()
            .all(|child| !child.pending && child.joined_cursor.is_some())
    });

    // Every child finished while the manager was still working.
    managed.manager_may_wait.store(true, Ordering::SeqCst);
    let (kind, payload) = managed.continuation();
    assert_eq!(kind, "runtime.wait.matched");
    assert_eq!(Managed::reported(&payload).len(), 3);
    managed.runtime.shutdown().unwrap();
}

#[test]
fn keyed_retries_at_the_tree_limit_survive_reopen() {
    let (temp, runtime, admission) = child_runtime();
    runtime
        .mutate(|db| {
            append_child_fact(
                db,
                "limits",
                "parent",
                "parent",
                serde_json::json!({"limits":{"max_depth":1,"max_outstanding":2,"max_executing":1}}),
                Some("job-limits:parent".to_owned()),
            )
        })
        .unwrap()
        .unwrap();
    let child = runtime
        .session_control(admission.as_object().unwrap().clone())
        .unwrap();
    let follow = serde_json::json!({"id":child["id"],"action":"send","key":"second","text":"next"});
    let queued = runtime
        .session_control(follow.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let revision = ProjectRevision::load(&temp.path().join("repository")).unwrap();
    let runtime =
        Runtime::start_without_agents_for_test(temp.path().join("ansi.sqlite"), revision).unwrap();
    let submit = |v: &Value| runtime.session_control(v.as_object().unwrap().clone());
    assert_eq!(submit(&admission).unwrap()["id"], child["id"]);
    assert_eq!(submit(&follow).unwrap()["queued"], queued["queued"]);
    for (field, value) in [
        ("text", serde_json::json!("changed")),
        ("agent", serde_json::json!("other")),
        ("context", serde_json::json!({"cwd":"/"})),
        ("input", serde_json::json!({"changed":true})),
        ("revision_id", serde_json::json!("missing")),
    ] {
        let mut conflict = follow.clone();
        conflict[field] = value;
        assert!(
            submit(&conflict)
                .unwrap_err()
                .to_string()
                .contains("different request"),
            "{field}"
        );
    }
    let mut next = follow;
    next["key"] = Value::String("new".to_owned());
    assert!(
        submit(&next)
            .unwrap_err()
            .to_string()
            .contains("outstanding turn limit")
    );
    assert_eq!(
        runtime
            .query(|db| db.list_queue_items().unwrap().len())
            .unwrap(),
        2
    );
    runtime.shutdown().unwrap();
}
