//! The actor's loop: deadlines that still let queued commands in, claims
//! that expire under a running turn, and batches that share one refresh.

use super::*;

#[test]
fn failed_completion_persistence_recovers_without_replaying_the_worker() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let _sent = started.send(task.queue_item_id);
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            completed_agent_execution()
        }),
    )
    .expect("runtime");
    runtime.ingest(draft(0)).expect("ingress");
    let item = received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_completion BEFORE INSERT ON journal_entries
         WHEN NEW.event_type = 'runtime.attempt.completed'
         BEGIN SELECT RAISE(FAIL, 'injected completion failure'); END;
         CREATE TRIGGER reject_failure BEFORE INSERT ON journal_entries
         WHEN NEW.event_type = 'runtime.attempt.failed'
         BEGIN SELECT RAISE(FAIL, 'injected fallback failure'); END;",
        )
        .expect("install terminal persistence faults");
    release.send(()).expect("finish worker");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let health = loop {
        let health = runtime.health();
        if health.retry_delay_ms == Some(2_000) || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let status = runtime.status().expect("status during backoff");
    let still_degraded = runtime.health();
    connection
        .execute_batch("DROP TRIGGER reject_completion; DROP TRIGGER reject_failure;")
        .expect("repair before assertions");

    let error = health.error.as_deref().unwrap_or_default();
    assert!(error.contains("injected completion failure"), "{health:?}");
    assert!(error.contains("injected fallback failure"), "{health:?}");
    assert!(
        error.contains(&item),
        "diagnostic identifies the queue item: {health:?}"
    );
    assert_eq!(health.retry_delay_ms, Some(2_000));
    assert_eq!(
        still_degraded, health,
        "status cannot clear an unpersisted result"
    );
    assert_eq!(
        status.active_agents, 1,
        "retain ownership until the outcome is durable"
    );
    wait_for_runtime_health(&runtime, |health| health.error.is_none());
    runtime.shutdown().expect("shutdown");
    let dispatch = Dispatch::open_read_only(&database).expect("reader");
    let item = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item.status(), ansi_dispatch::QueueItemStatus::Completed);
    assert_eq!(item.attempt_count(), 1);
    assert!(
        received.try_recv().is_err(),
        "persistence retry must not execute the agent again"
    );
}

#[test]
fn shutdown_reports_unpersisted_completion_without_waiting_for_database_repair() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let runtime = Arc::new(
        Runtime::start_with_test_agent_runner(
            &database,
            project(temporary.path()),
            Arc::new(move |_task, _cancellation| {
                let _sent = started.send(());
                let _released = released
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                completed_agent_execution()
            }),
        )
        .expect("runtime"),
    );
    runtime.ingest(draft(0)).expect("ingress");
    received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_terminal BEFORE INSERT ON journal_entries
         WHEN NEW.event_type IN ('runtime.attempt.completed', 'runtime.attempt.failed')
         BEGIN SELECT RAISE(FAIL, 'injected terminal failure'); END;",
        )
        .expect("install persistence fault");
    release.send(()).expect("finish worker");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while runtime.health().error.is_none() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let (stopped, stopping) = mpsc::channel();
    let shutdown = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || {
            let _sent = stopped.send(runtime.shutdown());
        })
    };
    let result = stopping.recv_timeout(Duration::from_millis(500));
    let health = runtime.health();
    connection
        .execute_batch("DROP TRIGGER reject_terminal")
        .expect("repair before assertions");
    shutdown.join().expect("shutdown thread");
    let error = result
        .expect("shutdown responds while persistence is broken")
        .expect_err("shutdown must report its unpersisted completion");
    assert!(error.to_string().contains("completion"));
    assert!(
        health
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("injected terminal failure")
    );
    assert_eq!(
        health.retry_delay_ms, None,
        "a stopped runtime cannot promise retries"
    );
}

#[test]
fn failed_claim_is_visible_and_retried_without_another_command() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let _sent = started.send(task.queue_item_id);
            completed_agent_execution()
        }),
    )
    .expect("runtime");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_claim BEFORE INSERT ON queue_claims
             BEGIN SELECT RAISE(FAIL, 'injected claim failure'); END;",
        )
        .expect("install claim fault");

    runtime.ingest(draft(0)).expect("ingress remains durable");
    let health = wait_for_runtime_health(&runtime, |health| health.error.is_some());
    assert!(
        health
            .error
            .as_deref()
            .unwrap()
            .contains("injected claim failure")
    );
    assert_eq!(health.retry_delay_ms, Some(1_000));
    assert!(
        received.try_recv().is_err(),
        "failed claim must not execute"
    );

    connection
        .execute_batch("DROP TRIGGER reject_claim")
        .expect("repair claim fault");
    let item = received
        .recv_timeout(Duration::from_secs(5))
        .expect("accepted work retries without a mailbox command");
    let health = wait_for_runtime_health(&runtime, |health| health.error.is_none());
    assert_eq!(health.retry_delay_ms, None);
    runtime.shutdown().expect("runtime shutdown");
    assert!(
        received.try_recv().is_err(),
        "one accepted item executes once"
    );
    let dispatch = Dispatch::open_read_only(&database).expect("journal reader");
    let item = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item.attempt_count(), 1);
}

#[test]
fn failed_deadline_lookup_recovers_while_idle() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let runtime = Runtime::start_without_agents_for_test(&database, project(temporary.path()))
        .expect("runtime");
    runtime
        .tick_schedules(current_time_ms().expect("current time"))
        .expect("finish initial maintenance before injecting the deadline fault");
    let fault_database = database.clone();
    runtime
        .query(move |_dispatch| {
            rusqlite::Connection::open(fault_database)
                .expect("fault connection")
                .execute_batch("ALTER TABLE waits RENAME TO unavailable_waits")
                .expect("hide deadline table");
        })
        .expect("install deadline fault between maintenance passes");

    let health = wait_for_runtime_health(&runtime, |health| health.error.is_some());
    assert!(health.error.as_deref().unwrap().contains("waits"));
    assert!(
        health
            .error
            .as_deref()
            .unwrap()
            .contains("read maintenance deadline")
    );
    assert_eq!(health.retry_delay_ms, Some(1_000));
    let health = wait_for_runtime_health(&runtime, |health| health.retry_delay_ms == Some(2_000));
    assert!(
        health.error.is_some(),
        "failed idle retry keeps the error visible"
    );
    let (responded, response) = mpsc::channel();
    runtime
        .sender
        .send(RuntimeCommand::Query {
            query: Box::new(move |_dispatch| {
                let _sent = responded.send(());
            }),
        })
        .expect("queue a command during the retry delay");
    response
        .recv_timeout(Duration::from_millis(500))
        .expect("commands remain responsive while maintenance waits to retry");
    assert_eq!(runtime.health().retry_delay_ms, Some(2_000));

    rusqlite::Connection::open(&database)
        .expect("repair connection")
        .execute_batch("ALTER TABLE unavailable_waits RENAME TO waits")
        .expect("restore deadline table");
    let health = wait_for_runtime_health(&runtime, |health| health.error.is_none());
    assert_eq!(health.retry_delay_ms, None);
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn failed_lease_renewal_cancels_the_worker_without_replaying_it() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    let runtime = Runtime::start_with_test_lanes(
        &database,
        project(temporary.path()),
        Arc::new(move |task, cancellation| {
            let _sent = started.send((task.queue_item_id, cancellation));
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            completed_agent_execution()
        }),
        Lanes::server().with_heartbeat_ms(200),
    )
    .expect("runtime");
    runtime.ingest(draft(0)).expect("ingress");
    let (item, cancellation) = received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_renewal BEFORE UPDATE ON queue_claims
             BEGIN SELECT RAISE(FAIL, 'injected renewal failure'); END;",
        )
        .expect("install renewal fault");

    let health = wait_for_runtime_health(&runtime, |health| health.error.is_some());
    assert!(
        health
            .error
            .as_deref()
            .unwrap()
            .contains("injected renewal failure")
    );
    assert_eq!(health.retry_delay_ms, Some(1_000));
    assert_eq!(
        ansi_agent::AbortSignal::reason(&cancellation),
        Some(ansi_agent::AbortReason::Cancelled),
        "a worker must stop when the runtime cannot retain its lease"
    );

    connection
        .execute_batch("DROP TRIGGER reject_renewal")
        .expect("repair renewal fault");
    wait_for_runtime_health(&runtime, |health| health.error.is_none());
    assert!(
        received.try_recv().is_err(),
        "the cancelled worker must not be replayed"
    );
    let dispatch = Dispatch::open_read_only(&database).expect("journal reader");
    let retained = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retained.attempt_count(), 1);
    assert!(retained.cancellation_requested_event_id().is_some());
    release.send(()).expect("release worker");
    runtime.shutdown().expect("runtime shutdown");
    assert!(
        received.try_recv().is_err(),
        "completed cancellation must not retry"
    );
}

#[test]
fn cancelled_worker_completion_waits_until_cancellation_is_durable() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (exited, exiting) = mpsc::channel();
    let runtime = Runtime::start_with_test_lanes(
        &database,
        project(temporary.path()),
        Arc::new(move |task, cancellation| {
            let _sent = started.send(task.queue_item_id);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while ansi_agent::AbortSignal::reason(&cancellation).is_none()
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            let _sent = exited.send(());
            completed_agent_execution()
        }),
        Lanes::server().with_heartbeat_ms(200),
    )
    .expect("runtime");
    runtime.ingest(draft(0)).expect("ingress");
    let item = received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_renewal BEFORE UPDATE ON queue_claims
             BEGIN SELECT RAISE(FAIL, 'injected renewal failure'); END;
             CREATE TRIGGER reject_cancellation BEFORE INSERT ON journal_entries
             WHEN NEW.event_type = 'runtime.queue_item.cancel_requested'
             BEGIN SELECT RAISE(FAIL, 'injected cancellation failure'); END;",
        )
        .expect("install lease and cancellation faults");
    let exited = exiting.recv_timeout(Duration::from_secs(5));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let health = loop {
        let health = runtime.health();
        if health
            .error
            .as_deref()
            .is_some_and(|error| error.contains("injected cancellation failure"))
            || std::time::Instant::now() >= deadline
        {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let before = connection.query_row(
        "SELECT status, cancel_requested_event_id FROM queue_items WHERE queue_item_id = ?1",
        [&item],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
    );
    connection
        .execute_batch("DROP TRIGGER reject_renewal; DROP TRIGGER reject_cancellation;")
        .expect("repair lease and cancellation faults");

    exited.expect("worker exits immediately after cancellation");
    assert!(
        health
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("injected cancellation failure")
    );
    assert_eq!(
        before.expect("retained queue item"),
        ("claimed".to_owned(), None)
    );
    wait_for_runtime_health(&runtime, |health| health.error.is_none());
    runtime.shutdown().expect("runtime shutdown");
    let dispatch = Dispatch::open_read_only(&database).expect("journal reader");
    let retained = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retained.status(), ansi_dispatch::QueueItemStatus::Cancelled);
    assert_eq!(retained.attempt_count(), 1);
    assert!(retained.cancellation_requested_event_id().is_some());
    assert!(
        received.try_recv().is_err(),
        "finished worker must not be replayed"
    );
}

#[test]
fn shutdown_reports_unpersisted_cancellation_without_waiting_for_database_repair() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (exited, exiting) = mpsc::channel();
    let runtime = Arc::new(
        Runtime::start_with_test_lanes(
            &database,
            project(temporary.path()),
            Arc::new(move |_task, cancellation| {
                let _sent = started.send(());
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while ansi_agent::AbortSignal::reason(&cancellation).is_none()
                    && std::time::Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(5));
                }
                let _sent = exited.send(());
                completed_agent_execution()
            }),
            Lanes::server().with_heartbeat_ms(200),
        )
        .expect("runtime"),
    );
    runtime.ingest(draft(0)).expect("ingress");
    received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_renewal BEFORE UPDATE ON queue_claims
         BEGIN SELECT RAISE(FAIL, 'injected renewal failure'); END;
         CREATE TRIGGER reject_cancellation BEFORE INSERT ON journal_entries
         WHEN NEW.event_type = 'runtime.queue_item.cancel_requested'
         BEGIN SELECT RAISE(FAIL, 'injected cancellation failure'); END;",
        )
        .expect("install lease and cancellation faults");
    let exited = exiting.recv_timeout(Duration::from_secs(5));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let health = loop {
        let health = runtime.health();
        if health
            .error
            .as_deref()
            .is_some_and(|error| error.contains("injected cancellation failure"))
            || std::time::Instant::now() >= deadline
        {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let (stopped, stopping) = mpsc::channel();
    let shutdown = {
        let runtime = Arc::clone(&runtime);
        thread::spawn(move || {
            let _sent = stopped.send(runtime.shutdown());
        })
    };
    let result = stopping.recv_timeout(Duration::from_millis(500));
    let stopped_health = runtime.health();
    connection
        .execute_batch("DROP TRIGGER reject_renewal; DROP TRIGGER reject_cancellation;")
        .expect("repair faults before any assertion can unwind");
    shutdown.join().expect("shutdown thread");

    exited.expect("worker exits after cancellation");
    assert!(
        health
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("injected cancellation failure")
    );
    let error = result
        .expect("shutdown responds while persistence is broken")
        .expect_err("shutdown must report the unpersisted cancellation");
    assert!(error.to_string().contains("cancellation"));
    assert!(
        stopped_health.error.is_some(),
        "shutdown preserves the failure diagnostic"
    );
}

fn wait_for_runtime_health(
    runtime: &Runtime,
    predicate: impl Fn(&RuntimeHealth) -> bool,
) -> RuntimeHealth {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let health = runtime.health();
        if predicate(&health) {
            return health;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "runtime health did not recover: {health:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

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
fn a_reply_that_arrives_while_the_turn_runs_resumes_it_when_the_turn_commits() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (ran_tx, ran_rx) = mpsc::channel();
    let (commit_tx, commit_rx) = mpsc::channel::<()>();
    let commit_rx = Mutex::new(commit_rx);
    let ticket = || {
        let mut payload = Map::new();
        payload.insert("ticket".to_owned(), Value::String("T-1".to_owned()));
        payload
    };
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let event_type = task.event.event_type.clone();
            ran_tx
                .send((event_type.clone(), task.event.payload.clone()))
                .unwrap();
            if event_type != "example.created" {
                return completed_agent_execution();
            }
            // The turn asks its question and is still running when the
            // answer comes in.
            commit_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let qid: QueueItemId = task.queue_item_id.parse().unwrap();
            AgentExecution::Completed(AttemptCompletion::new(
                "2026-08-13T00:00:00Z",
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                vec![ansi_dispatch::AttemptControl::wait(
                    ansi_dispatch::wait_handle(&qid, 0).to_string(),
                    "approval.granted",
                    ticket(),
                    None,
                    0,
                )],
            ))
        }),
    )
    .expect("runtime");

    runtime.ingest(draft(1)).expect("ingest trigger");
    let (first_type, _payload) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(first_type, "example.created");
    let reply = runtime
        .ingest(DraftEvent {
            event_type: "approval.granted".to_owned(),
            source: "external".to_owned(),
            payload: ticket(),
            idempotency_key: Some("approval:T-1".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        })
        .expect("ingest the reply");
    assert!(ran_rx.recv_timeout(Duration::from_millis(150)).is_err());

    // The wait is created after the reply, and is satisfied by it at once.
    commit_tx.send(()).unwrap();
    let (resumed_type, resumed) = ran_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(resumed_type, "runtime.wait.matched");
    assert_eq!(resumed["matched_event_id"], reply.event_id.as_str());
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

#[test]
fn only_mutation_wakes_observers() {
    let temporary = TempDir::new().unwrap();
    let runtime = Runtime::start_without_agents_for_test(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
    )
    .unwrap();
    let epochs = runtime.subscribe();
    // Query replies run in the mailbox. Status fences the previous batch.
    runtime.status().unwrap();
    let before = *epochs.borrow();
    runtime.query(|db| db.list_sessions().unwrap()).unwrap();
    runtime.status().unwrap();
    assert_eq!(*epochs.borrow(), before);
    runtime.mutate(|_| ()).unwrap();
    runtime.status().unwrap();
    assert!(*epochs.borrow() > before);
    runtime.shutdown().unwrap();
}
