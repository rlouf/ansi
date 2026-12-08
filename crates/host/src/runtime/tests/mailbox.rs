//! A standing watch keeps what arrives between waits, and a wait on the
//! mailbox resumes the session on it.

use super::*;

fn note(body: &str) -> DraftEvent {
    let mut payload = Map::new();
    payload.insert("body".to_owned(), Value::String(body.to_owned()));
    DraftEvent {
        event_type: "note.posted".to_owned(),
        source: "external".to_owned(),
        payload,
        idempotency_key: Some(format!("note:{body}")),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
    }
}

fn ready() -> DraftEvent {
    DraftEvent {
        event_type: "work.ready".to_owned(),
        source: "external".to_owned(),
        payload: Map::new(),
        idempotency_key: Some("work:ready".to_owned()),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
    }
}

fn completed_with(controls: Vec<ansi_dispatch::AttemptControl>) -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        "2026-08-13T00:00:00Z",
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        controls,
    ))
}

#[test]
fn a_standing_watch_delivers_what_arrived_between_two_waits() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (ran_tx, ran_rx) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let payload = task.event.payload.clone();
            ran_tx
                .send((task.event.event_type.clone(), payload.clone()))
                .unwrap();
            let qid: QueueItemId = task.queue_item_id.parse().unwrap();
            let handle = ansi_dispatch::wait_handle(&qid, 1).to_string();
            match task.event.event_type.as_str() {
                // The first turn starts watching notes, and parks on
                // something else.
                "example.created" => completed_with(vec![
                    ansi_dispatch::AttemptControl::watch(
                        "watch_notes",
                        ansi_dispatch::WaitArm::new("note.posted", Map::new(), Map::new()),
                        0,
                    ),
                    ansi_dispatch::AttemptControl::wait(handle, "work.ready", Map::new(), None, 1),
                ]),
                // Resumed by the other thing, it parks on its mailbox.
                "runtime.wait.matched" if payload["event_type"] == "work.ready" => {
                    completed_with(vec![ansi_dispatch::AttemptControl::wait_set(
                        handle,
                        vec![ansi_dispatch::WaitArm::mailbox()],
                        ansi_dispatch::WaitMode::Any,
                        None,
                        1,
                    )])
                }
                _ => completed_agent_execution(),
            }
        }),
    )
    .expect("runtime");

    runtime.ingest(draft(1)).expect("ingest trigger");
    let (first, _payload) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first, "example.created");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runtime.status().unwrap().active_waits == 0 {
        assert!(std::time::Instant::now() < deadline, "the first wait");
        thread::sleep(Duration::from_millis(5));
    }

    // A note arrives while the session waits for something else: the wait
    // does not name notes, so nothing runs, and the watch keeps the note.
    let kept = runtime.ingest(note("while parked")).expect("ingest note");
    assert!(ran_rx.recv_timeout(Duration::from_millis(150)).is_err());
    let session: ansi_dispatch::SessionId = runtime
        .mutate(|dispatch| dispatch.list_active_waits())
        .unwrap()
        .unwrap()[0]
        .session_id()
        .clone();
    let held = |runtime: &Runtime| -> Vec<String> {
        let session = session.clone();
        runtime
            .mutate(move |dispatch| dispatch.mailbox(&session, &[], &[], usize::MAX))
            .unwrap()
            .unwrap()
            .0
            .iter()
            .map(|message| message.event().id.clone())
            .collect()
    };
    assert_eq!(held(&runtime), vec![kept.event_id.to_string()]);

    // The other thing arrives; the second turn runs and waits on its mail.
    // The note that arrived between the two waits resumes it at once.
    runtime.ingest(ready()).expect("ingest ready");
    let (second, resumed_on) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(second, "runtime.wait.matched");
    assert_eq!(resumed_on["event_type"], "work.ready");
    let (third, delivered) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(third, "runtime.wait.matched");
    assert_eq!(delivered["matched_event_id"], kept.event_id.as_str());
    assert_eq!(delivered["payload"]["body"], "while parked");

    // What the wait handed over has left the mailbox; the watch stays.
    assert!(held(&runtime).is_empty());
    let session_for_watches = session.clone();
    assert_eq!(
        runtime
            .mutate(move |dispatch| dispatch.list_watches(&session_for_watches))
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(runtime.status().unwrap().active_waits, 0);
    runtime.shutdown().expect("shutdown");
}

/// One worker whose every event shares a session, subscribed to the event
/// that opens its work and to the reply it will wait for.
fn shared_session_project(root: &Path) -> ProjectRevision {
    let agents = root.join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\n\
         subscribes: [example.created, approval.granted]\nsession: shared\n---\nWork.\n",
    )
    .expect("agent source");
    ProjectRevision::load(root).expect("project revision")
}

#[test]
fn a_reply_that_is_routed_to_a_parked_session_and_matches_its_wait_starts_one_turn() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (ran_tx, ran_rx) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        shared_session_project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            ran_tx.send(task.event.event_type.clone()).unwrap();
            if task.event.event_type != "example.created" {
                return completed_agent_execution();
            }
            let qid: QueueItemId = task.queue_item_id.parse().unwrap();
            completed_with(vec![ansi_dispatch::AttemptControl::wait(
                ansi_dispatch::wait_handle(&qid, 0).to_string(),
                "approval.granted",
                Map::new(),
                None,
                0,
            )])
        }),
    )
    .expect("runtime");

    runtime.ingest(draft(1)).expect("ingest trigger");
    assert_eq!(
        ran_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "example.created"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runtime.status().unwrap().active_waits == 0 {
        assert!(std::time::Instant::now() < deadline, "the wait");
        thread::sleep(Duration::from_millis(5));
    }

    // The reply is both subscribed to by the session's agent and awaited by
    // the session. It reaches the session once, as the match of its wait.
    let reply = runtime
        .ingest(DraftEvent {
            event_type: "approval.granted".to_owned(),
            source: "external".to_owned(),
            payload: Map::new(),
            idempotency_key: Some("approval:1".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        })
        .expect("ingest the reply");
    assert_eq!(reply.route_count, 0);
    assert_eq!(
        ran_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "runtime.wait.matched"
    );
    assert!(ran_rx.recv_timeout(Duration::from_millis(250)).is_err());

    // With no wait to take it, the same kind of event is routed as a turn.
    let again = runtime
        .ingest(DraftEvent {
            event_type: "approval.granted".to_owned(),
            source: "external".to_owned(),
            payload: Map::new(),
            idempotency_key: Some("approval:2".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        })
        .expect("ingest another");
    assert_eq!(again.route_count, 1);
    assert_eq!(
        ran_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        "approval.granted"
    );
    runtime.shutdown().expect("shutdown");
}
