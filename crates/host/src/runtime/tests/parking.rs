//! A delegated child can end its turn on a wait, and its parent is joined
//! when the child's session comes to rest.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::journal_read::SharedReaders;
use crate::services::events::{arms_for_children, child_states};

type Report = (String, String, bool, Map<String, Value>);

/// `parent` with a turn of its own and `count` admitted children, stopped
/// before any of them has run.
fn family(count: usize) -> (TempDir, ProjectRevision, Vec<String>) {
    let (temporary, runtime, mut request) = child_runtime();
    let children = (0..count)
        .map(|index| {
            request["key"] = Value::String(format!("child-{index}"));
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
    (temporary, revision, children)
}

fn completed_on(wait: ansi_dispatch::AttemptControl) -> AgentExecution {
    completed_with(vec![wait])
}

fn completed_with(controls: Vec<ansi_dispatch::AttemptControl>) -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        "2026-08-13T00:00:00Z",
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        controls,
    ))
}

/// How many standing watches `session` holds.
pub(super) fn watches(runtime: &Runtime, session: &str) -> usize {
    let session: ansi_dispatch::SessionId = session.parse().unwrap();
    runtime
        .mutate(move |dispatch| dispatch.list_watches(&session))
        .unwrap()
        .unwrap()
        .len()
}

/// What the family's agents do. The parent ends its first turn on a wait
/// for every child; a child ends its first turn on a wait for an approval
/// when `children_park`; every later turn just finishes. Each turn reports
/// its session, its input, and whether it ran as a delegated job.
fn agents(
    journal: Arc<OnceLock<Arc<SharedReaders>>>,
    report: mpsc::Sender<Report>,
    children_park: bool,
    parent_may_wait: Arc<AtomicBool>,
) -> Arc<AgentRunner> {
    Arc::new(move |task, _cancellation| {
        let kind = task.event.event_type.clone();
        let delegated = matches!(task.invocation, InvocationContext::Delegated { .. });
        report
            .send((
                task.session_id.clone(),
                kind.clone(),
                delegated,
                task.event.payload.clone(),
            ))
            .unwrap();
        if kind.starts_with("runtime.wait.") {
            return completed_agent_execution();
        }
        let qid: QueueItemId = task.queue_item_id.parse().unwrap();
        let handle = ansi_dispatch::wait_handle(&qid, 0).to_string();
        if task.session_id != "parent" {
            if !children_park {
                return completed_agent_execution();
            }
            // A child that parks also keeps notes as mail while it waits.
            return completed_with(vec![
                ansi_dispatch::AttemptControl::wait(
                    handle,
                    "approval.granted",
                    Map::new(),
                    None,
                    0,
                ),
                ansi_dispatch::AttemptControl::watch(
                    format!("watch_{}", task.queue_item_id),
                    ansi_dispatch::WaitArm::new("note.posted", Map::new(), Map::new()),
                    1,
                ),
            ]);
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !parent_may_wait.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        let journal = loop {
            if let Some(journal) = journal.get() {
                break journal;
            }
            thread::sleep(Duration::from_millis(1));
        };
        let known = journal
            .read(|dispatch| child_states(dispatch, "parent"))
            .unwrap();
        completed_on(ansi_dispatch::AttemptControl::wait_set(
            handle,
            arms_for_children(&known, task.event.cursor.unwrap()),
            ansi_dispatch::WaitMode::All,
            None,
            0,
        ))
    })
}

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// The next turn that resumes a wait: its session, input, lane and payload.
fn next_resumed(reports: &mpsc::Receiver<Report>) -> Report {
    loop {
        let report = reports.recv_timeout(Duration::from_secs(10)).unwrap();
        if report.1.starts_with("runtime.wait.") {
            return report;
        }
    }
}

pub(super) fn approval() -> DraftEvent {
    DraftEvent {
        event_type: "approval.granted".to_owned(),
        source: "external".to_owned(),
        payload: Map::new(),
        idempotency_key: Some("approval:1".to_owned()),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
    }
}

fn joins(runtime: &Runtime) -> usize {
    runtime
        .query(|dispatch| {
            dispatch
                .list_events(&EventFilter {
                    event_type: Some("ansi.job.joined".to_owned()),
                    ..EventFilter::default()
                })
                .unwrap()
                .len()
        })
        .unwrap()
}

#[test]
fn a_child_parks_its_parent_parks_on_it_and_both_resume_in_order() {
    let (temporary, revision, children) = family(1);
    let journal = Arc::new(OnceLock::new());
    let (report, reports) = mpsc::channel();
    let parent_may_wait = Arc::new(AtomicBool::new(true));
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        agents(Arc::clone(&journal), report, true, parent_may_wait),
    )
    .unwrap();
    let _set = journal.set(runtime.readers());

    // The child's first turn is over and the parent waits for the child,
    // yet nothing is joined: the child is parked, not finished.
    wait_until("parent and child never parked", || {
        runtime.status().unwrap().active_waits == 2
    });
    thread::sleep(Duration::from_millis(150));
    assert_eq!(joins(&runtime), 0);
    assert_eq!(runtime.status().unwrap().active_waits, 2);
    // Its `result` waits with it, where the answer of its first turn is
    // already there to read.
    let mut result = open(&runtime, &children[0], &["result"]);
    let mut first_answer = open(&runtime, &children[0], &["turns", "1", "answer"]);
    assert!(result.read(0, 4_096).unwrap().is_none());
    assert!(first_answer.read(0, 4_096).unwrap().is_some());
    // Its summary agrees with `result`: the child is waiting, not done.
    let summary = |session: &str| {
        let session = session.to_owned();
        runtime
            .mutate(move |dispatch| {
                crate::runtime_services::session_status(dispatch, &session, None)
            })
            .unwrap()
            .unwrap()
    };
    let parked = summary(&children[0]);
    assert_eq!(parked["status"], "waiting");
    assert_eq!(parked["waiting_on"], "approval.granted");
    let manager = summary("parent");
    assert_eq!(manager["status"], "waiting");
    assert!(
        manager["waiting_on"]
            .as_str()
            .unwrap()
            .starts_with("child "),
        "{manager}"
    );

    runtime.ingest(approval()).unwrap();
    // The child resumes first, still as a delegated job in its workspace.
    let (session, kind, delegated, _payload) = next_resumed(&reports);
    assert_eq!(
        (session.as_str(), kind.as_str()),
        (children[0].as_str(), "runtime.wait.matched")
    );
    assert!(delegated);
    // Its session then comes to rest, which resumes the parent with its result.
    let (session, kind, delegated, payload) = next_resumed(&reports);
    assert_eq!(
        (session.as_str(), kind.as_str()),
        ("parent", "runtime.wait.matched")
    );
    assert!(!delegated);
    let messages = payload["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["payload"]["session_id"], children[0].as_str());
    assert_eq!(messages[0]["payload"]["result"]["status"], "completed");
    assert_eq!(joins(&runtime), 1);
    assert_eq!(runtime.status().unwrap().active_waits, 0);
    assert!(result.read(0, 4_096).unwrap().is_some());
    let rested = summary(&children[0]);
    assert_eq!(rested["status"], "completed");
    assert!(rested.get("waiting_on").is_none());
    runtime.shutdown().unwrap();
}

/// Opens a file of `session`'s directory, as a frontend reads it.
fn open(runtime: &Runtime, session: &str, path: &[&str]) -> Box<dyn ansi_ninep::Reader> {
    let mut entry = runtime.session_directories().session(session).unwrap();
    for step in path {
        let ansi_ninep::Entry::Directory(directory) = entry else {
            panic!("{step} is not inside a directory");
        };
        entry = directory
            .lookup(step)
            .unwrap()
            .unwrap_or_else(|| panic!("no {step}"));
    }
    let ansi_ninep::Entry::Stream(stream) = entry else {
        panic!("{path:?} is not a stream");
    };
    stream.open().unwrap()
}

#[test]
fn a_parked_child_still_counts_against_its_tree() {
    let (temporary, runtime, mut request) = child_runtime();
    runtime
        .mutate(|dispatch| {
            append_child_fact(
                dispatch,
                "limits",
                "parent",
                "parent",
                serde_json::json!({"limits": {"max_depth": 2, "max_outstanding": 1, "max_executing": 1}}),
                Some("job-limits:parent".to_owned()),
            )
        })
        .unwrap()
        .unwrap();
    runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();

    let (report, _reports) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        project(&temporary.path().join("repository")),
        agents(
            Arc::new(OnceLock::new()),
            report,
            true,
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .unwrap();
    wait_until("the child never parked", || {
        runtime.status().unwrap().active_waits == 1
    });
    // The tree allows one outstanding job, and the parked child is it.
    request["key"] = Value::String("second".to_owned());
    let refused = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap_err();
    assert!(
        refused.to_string().contains("outstanding job limit"),
        "{refused}"
    );
    runtime.shutdown().unwrap();
}

#[test]
fn cancelling_the_root_with_its_tree_leaves_nobody_waiting() {
    let (temporary, revision, children) = family(2);
    let journal = Arc::new(OnceLock::new());
    let (report, reports) = mpsc::channel();
    let parent_may_wait = Arc::new(AtomicBool::new(true));
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        agents(Arc::clone(&journal), report, true, parent_may_wait),
    )
    .unwrap();
    let _set = journal.set(runtime.readers());
    wait_until("the tree never parked", || {
        runtime.status().unwrap().active_waits == 3
    });
    // Each parked child also watches for notes.
    for child in &children {
        assert_eq!(watches(&runtime, child), 1);
    }

    runtime
        .session_control(
            serde_json::json!({"action": "cancel", "id": "parent", "cascade": true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(runtime.status().unwrap().active_waits, 0);
    // Nobody in the tree keeps listening either.
    for child in &children {
        assert_eq!(watches(&runtime, child), 0);
    }

    // What the children waited for resumes nobody now.
    while reports.try_recv().is_ok() {}
    runtime.ingest(approval()).unwrap();
    assert!(reports.recv_timeout(Duration::from_millis(250)).is_err());
    runtime.shutdown().unwrap();
}

#[test]
fn a_parked_parent_and_its_queued_children_survive_a_restart() {
    let (temporary, revision, children) = family(3);
    let journal = Arc::new(OnceLock::new());
    let (report, reports) = mpsc::channel();
    let parent_may_wait = Arc::new(AtomicBool::new(true));
    // The first runtime has no room for delegated work: the parent parks on
    // children that have not started.
    let runtime = Runtime::start_with_test_lanes(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
        agents(
            Arc::clone(&journal),
            report.clone(),
            false,
            Arc::clone(&parent_may_wait),
        ),
        Lanes {
            delegated: 0,
            ..Lanes::server()
        },
    )
    .unwrap();
    let _set = journal.set(runtime.readers());
    wait_until("the parent never parked", || {
        runtime.status().unwrap().active_waits == 1
    });
    runtime.shutdown().unwrap();

    let journal = Arc::new(OnceLock::new());
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        agents(Arc::clone(&journal), report, false, parent_may_wait),
    )
    .unwrap();
    let _set = journal.set(runtime.readers());
    let (session, kind, _delegated, payload) = next_resumed(&reports);
    assert_eq!(
        (session.as_str(), kind.as_str()),
        ("parent", "runtime.wait.matched")
    );
    let mut reported: Vec<&str> = payload["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["payload"]["session_id"].as_str().unwrap())
        .collect();
    reported.sort_unstable();
    let mut expected: Vec<&str> = children.iter().map(String::as_str).collect();
    expected.sort_unstable();
    assert_eq!(reported, expected);
    runtime.shutdown().unwrap();
}

#[test]
fn a_parked_child_whose_parent_was_lost_stops_waiting_and_is_interrupted() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let parent = first["id"].as_str().unwrap().to_owned();
    let mut nested = request.clone();
    nested["parent"] = Value::String(parent.clone());
    nested["origin"] = Value::String("namespace".to_owned());
    nested["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(nested.as_object().unwrap().clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    runtime.shutdown().unwrap();

    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    let mut claim = |token: &str| {
        dispatch
            .claim_next_queue_item_in_lane(
                AGENT_WORKER_NAME,
                ClaimToken::new(token).unwrap(),
                AGENT_LEASE_MS,
                current_time_ms().unwrap(),
                QueueLane::Any,
            )
            .unwrap()
            .unwrap()
    };
    // The lost runtime was running the parent's turn, and the child had
    // ended its own on a wait.
    let _running = claim("claim-parent");
    let parked = claim("claim-child");
    let now = current_time_ms().unwrap();
    dispatch
        .start_claimed_attempt(
            &parked,
            now,
            runtime_identity(now),
            runtime_identity(now),
            &format_timestamp(now).unwrap(),
            None,
        )
        .unwrap();
    dispatch
        .complete_claimed_attempt(
            &parked,
            now,
            &[
                runtime_identity(now),
                runtime_identity(now),
                runtime_identity(now),
                runtime_identity(now),
            ],
            &AttemptCompletion::new(
                format_timestamp(now).unwrap(),
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                vec![
                    ansi_dispatch::AttemptControl::wait(
                        ansi_dispatch::wait_handle(parked.queue_item_id(), 0).to_string(),
                        "approval.granted",
                        Map::new(),
                        None,
                        0,
                    ),
                    ansi_dispatch::AttemptControl::watch(
                        "watch_of_the_lost_child",
                        ansi_dispatch::WaitArm::new("note.posted", Map::new(), Map::new()),
                        1,
                    ),
                ],
            ),
        )
        .unwrap();
    assert_eq!(dispatch.list_active_waits().unwrap().len(), 1);
    let child_id: ansi_dispatch::SessionId = child.parse().unwrap();
    assert_eq!(dispatch.list_watches(&child_id).unwrap().len(), 1);

    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    assert!(dispatch.list_active_waits().unwrap().is_empty());
    // The interrupted child keeps no watch, and a replay agrees.
    assert!(dispatch.list_watches(&child_id).unwrap().is_empty());
    dispatch.rebuild_projections().unwrap();
    assert!(dispatch.list_watches(&child_id).unwrap().is_empty());
    let interrupted: Vec<String> = dispatch
        .list_events(&EventFilter {
            event_type: Some("ansi.job.interrupted".to_owned()),
            ..EventFilter::default()
        })
        .unwrap()
        .into_iter()
        .filter_map(|event| event.session_id)
        .collect();
    assert!(interrupted.contains(&parent), "{interrupted:?}");
    assert!(interrupted.contains(&child), "{interrupted:?}");
}

/// Only the unrelated family's presence varies. Both roots have zero children.
#[test]
fn childless_cancel_scope_and_rebuild() {
    for unrelated in [false, true] {
        for cascade in [false, true] {
            let (temporary, runtime, request) = child_runtime();
            if unrelated {
                runtime
                    .session_control(request.as_object().unwrap().clone())
                    .unwrap();
            }
            runtime
                .session_control(
                    serde_json::json!({
                        "action":"send","agent":"worker","id":"solo","text":"park"
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap();
            runtime.shutdown().unwrap();
            let db = temporary.path().join("ansi.sqlite");
            let (report, _reports) = mpsc::channel();
            let runtime = Runtime::start_with_test_agent_runner(
                &db,
                project(&temporary.path().join("repository")),
                agents(
                    Arc::new(OnceLock::new()),
                    report,
                    true,
                    Arc::new(AtomicBool::new(true)),
                ),
            )
            .unwrap();
            wait_until("sessions never parked", || {
                runtime.status().unwrap().active_waits == 1 + usize::from(unrelated)
            });
            assert_eq!(watches(&runtime, "solo"), 1);
            // Characterization at 4d72211. Tree cleanup depends on the global
            // delegation list even though solo has no children in either case.
            let cleaned = cascade && unrelated;
            for _ in 0..2 {
                runtime
                    .session_control(
                        serde_json::json!({
                            "action":"cancel","id":"solo","cascade":cascade
                        })
                        .as_object()
                        .unwrap()
                        .clone(),
                    )
                    .unwrap();
                assert_eq!(watches(&runtime, "solo"), usize::from(!cleaned));
            }
            runtime.shutdown().unwrap();
            let mut store = Dispatch::open(&db).unwrap();
            store.rebuild_projections().unwrap();
            let waiting = store.waiting_sessions().unwrap();
            assert_eq!(waiting.contains("solo"), !cleaned);
            assert_eq!(
                waiting.len(),
                usize::from(unrelated) + usize::from(!cleaned)
            );
            assert_eq!(
                store.list_watches(&"solo".parse().unwrap()).unwrap().len(),
                usize::from(!cleaned)
            );
            let facts = store
                .list_events(&EventFilter {
                    session_id: Some("solo".to_owned()),
                    event_type: Some(crate::event_types::JOB_CANCELLED.to_owned()),
                    ..EventFilter::default()
                })
                .unwrap();
            assert_eq!(facts.len(), 2);
            assert!(facts.iter().all(|fact| fact.payload["tree"] == cleaned));
        }
    }
}
