//! The actor's loop: deadlines that still let queued commands in, claims
//! that expire under a running turn, and batches that share one refresh.

use super::*;

#[test]
fn expired_active_turn_is_cancelled_before_it_can_be_reclaimed() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    const HEARTBEAT_MS: i64 = 200;
    let runtime = Runtime::start_with_test_lanes(
        &database,
        project(temporary.path()),
        Arc::new(move |task, cancellation| {
            started.send((task.queue_item_id, cancellation)).unwrap();
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
            completed_agent_execution()
        }),
        Lanes::server().with_heartbeat_ms(HEARTBEAT_MS),
    )
    .unwrap();
    runtime.ingest(draft(0)).unwrap();
    let (item, cancellation) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    let paused_database = database.clone();
    runtime
        .mutate(move |_dispatch| {
            let connection = rusqlite::Connection::open(paused_database).unwrap();
            connection
                .execute("UPDATE queue_claims SET claimed_until = claimed_at + 1", [])
                .unwrap();
            thread::sleep(Duration::from_millis(HEARTBEAT_MS as u64 + 100));
        })
        .unwrap();
    runtime.status().unwrap();
    assert_eq!(
        ansi_agent::AbortSignal::reason(&cancellation),
        Some(ansi_agent::AbortReason::Cancelled)
    );
    assert!(
        received.try_recv().is_err(),
        "the expired turn must not restart"
    );
    let dispatch = Dispatch::open(&database).unwrap();
    let item = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item.attempt_count(), 1);
    assert!(item.cancellation_requested_event_id().is_some());
    release.send(()).unwrap();
    runtime.shutdown().unwrap();
}

#[test]
fn overdue_deadline_still_receives_queued_commands() {
    let (sender, receiver) = mpsc::channel();
    let (reply, _response) = mpsc::channel();
    sender.send(RuntimeCommand::Shutdown { reply }).unwrap();

    let Received::Command(RuntimeCommand::Shutdown { reply: _reply }) = receive_until(&receiver, 0)
    else {
        panic!("an overdue maintenance deadline must not starve queued commands");
    };
    let Received::Deadline = receive_until(&receiver, 0) else {
        panic!("maintenance must run when no command is queued");
    };
    drop(sender);
    let Received::Closed = receive_until(&receiver, 0) else {
        panic!("an overdue deadline must not hide a disconnected channel");
    };
}

#[test]
fn queued_mutations_share_one_refresh_and_one_wake() {
    let temporary = TempDir::new().expect("temporary directory");
    let runtime = Arc::new(
        Runtime::start_without_agents_for_test(
            temporary.path().join("ansi.sqlite"),
            project(temporary.path()),
        )
        .expect("runtime"),
    );
    let epochs = runtime.subscribe();
    let gate = Arc::new(Barrier::new(2));
    let blocker = {
        let runtime = Arc::clone(&runtime);
        let gate = Arc::clone(&gate);
        thread::spawn(move || {
            runtime
                .query(move |_dispatch| {
                    gate.wait();
                })
                .expect("the actor runs the blocking query");
        })
    };
    thread::sleep(Duration::from_millis(50));
    let before = *epochs.borrow();

    let mutations = 40;
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writers: Vec<_> = (0..mutations)
        .map(|_| {
            let runtime = Arc::clone(&runtime);
            let sent = Arc::clone(&sent);
            thread::spawn(move || {
                sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                runtime.mutate(|_dispatch| ()).expect("the mutation runs");
            })
        })
        .collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sent.load(std::sync::atomic::Ordering::SeqCst) < mutations {
        assert!(std::time::Instant::now() < deadline, "writers must start");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(50));
    gate.wait();
    for writer in writers {
        writer.join().expect("every mutation completes");
    }
    blocker.join().expect("the blocking query completes");

    let after = *epochs.borrow();
    assert!(
        after - before <= 2,
        "{mutations} queued mutations woke the runtime {} times",
        after - before
    );
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn matching_ingress_resumes_active_wait_without_self_matching_earlier_publish() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (ran_tx, ran_rx) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let event_type = task.event.event_type.clone();
            let session_id = task.session_id.clone();
            ran_tx.send((event_type.clone(), session_id)).unwrap();
            if event_type == "example.created" {
                let mut payload = Map::new();
                payload.insert("ticket".to_owned(), Value::String("T-1".to_owned()));
                let qid: QueueItemId = task.queue_item_id.parse().unwrap();
                let controls = vec![
                    ansi_dispatch::AttemptControl::publish(
                        ansi_dispatch::publish_event_handle(&qid, 0).to_string(),
                        "approval.granted",
                        payload.clone(),
                        None,
                        0,
                    ),
                    ansi_dispatch::AttemptControl::wait(
                        ansi_dispatch::wait_handle(&qid, 1).to_string(),
                        "approval.granted",
                        payload,
                        None,
                        1,
                    ),
                ];
                return AgentExecution::Completed(AttemptCompletion::new(
                    "2026-08-13T00:00:00Z",
                    ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                    Map::new(),
                    controls,
                ));
            }
            completed_agent_execution()
        }),
    )
    .expect("runtime");

    runtime.ingest(draft(1)).expect("ingest trigger");
    let (first_type, session_id) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first_type, "example.created");

    // Wait must stay active and NOT self-match the event published at position 0.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runtime.status().unwrap().active_waits != 1 {
        assert!(std::time::Instant::now() < deadline, "wait was not created");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        ran_rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "wait must not self-match an event created earlier in the same attempt"
    );

    // A later matching ingress event resumes the wait on the same session.
    let mut payload = Map::new();
    payload.insert("ticket".to_owned(), Value::String("T-1".to_owned()));
    runtime
        .ingest(DraftEvent {
            event_type: "approval.granted".to_owned(),
            source: "external".to_owned(),
            payload,
            idempotency_key: Some("approval:T-1".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        })
        .expect("ingest matching event");
    let (resumed_type, resumed_session) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(resumed_type, "runtime.wait.matched");
    assert_eq!(resumed_session, session_id);
    assert_eq!(runtime.status().unwrap().active_waits, 0);
    runtime.shutdown().expect("shutdown");
}

#[test]
fn blocking_unsafe_effect_dead_letters_instead_of_retrying() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let revision = project_with_front_matter(
        temporary.path(),
        "retry:\n  max_attempts: 3\n  backoff_seconds: 0.05\n",
    );
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_runner = Arc::clone(&attempts);
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        revision,
        Arc::new(move |task, _cancellation| {
            attempts_runner.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let sink = task.event_sink.unwrap();
            let effect_key = format!("effect:unsafe:{}", task.queue_item_id);
            let base = serde_json::json!({
                "effect_key": effect_key,
                "scope": task.queue_item_id,
                "operation": "ansi.bash",
                "params": {},
                "semantics": "unsafe_to_retry",
                "queue_item_id": task.queue_item_id,
                "attempt_id": format!("att_{}_1", task.queue_item_id),
                "target_agent": task.agent.slug,
                "tool_call_id": "call-1",
            });
            for (suffix, event_type, idem_prefix) in [
                (
                    "planned",
                    "runtime.effect.planned",
                    "runtime.effect.planned",
                ),
                (
                    "started",
                    "runtime.effect.started",
                    "runtime.effect.started",
                ),
            ] {
                let mut payload = base.as_object().unwrap().clone();
                payload.insert("status".to_owned(), Value::String(suffix.to_owned()));
                if suffix == "started" {
                    payload.insert("delivery_attempt".to_owned(), serde_json::json!(1));
                }
                let idem = if suffix == "planned" {
                    format!("{idem_prefix}:{effect_key}")
                } else {
                    format!("{idem_prefix}:{effect_key}:1")
                };
                sink.record(
                    &format!("eff-{suffix}-1"),
                    &DraftEvent {
                        event_type: event_type.to_owned(),
                        source: "ansi".to_owned(),
                        payload,
                        idempotency_key: Some(idem),
                        caused_by: Some(task.event.id.clone()),
                        session_id: Some(task.session_id.clone()),
                        run_id: Some(task.run_id.clone()),
                        turn_id: None,
                    },
                )
                .unwrap();
            }
            AgentExecution::Failed(AgentExecutionError::new(
                "provider timed out mid-command",
                AttemptFailureCode::ProviderTimeout,
            ))
        }),
    )
    .expect("runtime");

    runtime.ingest(draft(1)).expect("ingest");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().unwrap();
        if status.queue.get("dead_lettered") == Some(&1) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "queue item with started unsafe effect must dead-letter: {status:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "must not retry once an unsafe_to_retry effect started without a terminal outcome"
    );
    runtime.shutdown().expect("shutdown");
}
