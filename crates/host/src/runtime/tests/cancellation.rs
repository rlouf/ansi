//! Cancelling sessions and subtrees, and what a restarted runtime does
//! with the cancellations and claimed children the last one left behind.

use super::*;

#[test]
fn shutdown_routes_publications_from_workers_that_finish_while_stopping() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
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
            AgentExecution::Completed(AttemptCompletion::new(
                format_timestamp_now(),
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                vec![ansi_dispatch::AttemptControl::publish(
                    "publication-at-shutdown",
                    "example.finished",
                    Map::new(),
                    None,
                    0,
                )],
            ))
        }),
    )
    .expect("runtime");
    runtime.ingest(draft(0)).expect("ingress");
    let item = received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");

    runtime.shutdown().expect("runtime shutdown");

    let dispatch = Dispatch::open_read_only(&database).expect("journal reader");
    let retained = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retained.status(), ansi_dispatch::QueueItemStatus::Completed);
    let publications = dispatch
        .list_events(&EventFilter {
            event_type: Some("example.finished".to_owned()),
            ..EventFilter::default()
        })
        .expect("published completion controls");
    assert_eq!(publications.len(), 1);
    assert!(
        dispatch.unrouted_ingress_events().unwrap().is_empty(),
        "shutdown must route committed publications under the current project revision"
    );
    assert!(
        received.try_recv().is_err(),
        "shutdown must not start downstream work"
    );
}

#[test]
fn expired_claim_with_pending_completion_is_cancelled_without_replaying_work() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    let runtime = Runtime::start_with_test_lanes(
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
        Lanes::server().with_heartbeat_ms(200),
    )
    .expect("runtime");
    runtime.ingest(draft(0)).expect("ingress");
    let item = received
        .recv_timeout(Duration::from_secs(5))
        .expect("worker");
    let connection = rusqlite::Connection::open(&database).expect("fault connection");
    connection
        .busy_timeout(Duration::from_secs(2))
        .expect("fault timeout");
    connection
        .execute_batch(
            "CREATE TRIGGER reject_terminal_result BEFORE INSERT ON journal_entries
             WHEN NEW.event_type IN ('runtime.attempt.completed', 'runtime.attempt.failed')
             BEGIN SELECT RAISE(FAIL, 'injected terminal persistence failure'); END;",
        )
        .expect("reject both completion and fallback failure");
    release.send(()).expect("finish worker");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let failure = loop {
        let health = runtime.health();
        if health.error.is_some() || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    connection
        .execute(
            "UPDATE queue_claims SET claimed_until = claimed_at + 1 WHERE queue_item_id = ?1",
            [&item],
        )
        .expect("expire the retained worker's claim before retry");
    connection
        .execute_batch("DROP TRIGGER reject_terminal_result")
        .expect("repair persistence without waking the actor");

    assert!(
        failure
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("injected terminal persistence failure"),
        "both failed terminal writes must remain visible: {failure:?}"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let health = runtime.health();
        let cancelled = connection
            .query_row(
                "SELECT status = 'cancelled' FROM queue_items WHERE queue_item_id = ?1",
                [&item],
                |row| row.get::<_, bool>(0),
            )
            .expect("read retained disposition");
        if health.error.is_none() && cancelled {
            assert_eq!(health.retry_delay_ms, None);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a fenced completion must yield to cancellation recovery: {health:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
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
        "finished work must not be replayed"
    );
}

#[test]
fn session_cancellation_preserves_children_and_accepts_followups_after_restart() {
    let (temporary, runtime, request) = child_runtime();
    let parent = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = parent["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("session-"));
    let binding = id.clone();
    let cwd = PathBuf::from(parent["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event(&binding, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child_request = request.clone();
    child_request["parent"] = id.clone().into();
    child_request["cwd"] = parent["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child_request.as_object().unwrap().clone())
        .unwrap();
    let cancelled = runtime
        .session_control(
            serde_json::json!({"action":"cancel", "id":id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    let shown = runtime
        .session_control(
            serde_json::json!({"action":"show", "id":child["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["status"], "queued");
    let sent = runtime
        .session_control(
            serde_json::json!({"action":"send", "id":id, "text":"Try again"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["id"], id);
    assert_eq!(sent["status"], "queued");
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    let turns = crate::Projection::new(&dispatch).turns(&id).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    assert_ne!(turns[1].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    let child_turns = crate::Projection::new(&dispatch)
        .turns(child["id"].as_str().unwrap())
        .unwrap();
    assert_ne!(
        child_turns[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled
    );
}

#[test]
fn session_tree_cancellation_is_explicit_and_followups_remain_possible() {
    let (_temporary, runtime, request) = child_runtime();
    let parent = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = parent["id"].as_str().unwrap().to_owned();
    let binding = id.clone();
    let cwd = PathBuf::from(parent["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event(&binding, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child_request = request.clone();
    child_request["parent"] = id.clone().into();
    child_request["cwd"] = parent["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child_request.as_object().unwrap().clone())
        .unwrap();
    runtime
        .session_control(
            serde_json::json!({"action":"cancel", "id":id, "cascade":true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    let shown = runtime
        .session_control(
            serde_json::json!({"action":"show", "id":child["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["status"], "cancelled");
    let sent = runtime
        .session_control(
            serde_json::json!({"action":"send", "id":child["id"], "text":"Try again"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["status"], "queued");
    runtime.shutdown().unwrap();
}

#[test]
fn recovery_finishes_a_durable_subtree_cancellation_without_cancelling_other_children() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child = request.clone();
    child["parent"] = Value::String(id.clone());
    child["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child.as_object().unwrap().clone())
        .unwrap();
    let mut other = request.clone();
    other["key"] = Value::String("independent".to_owned());
    let other = runtime
        .session_control(other.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    append_child_fact(
        &mut dispatch,
        "cancelled",
        &id,
        &id,
        serde_json::json!({"reason": "explicit subtree cancellation"}),
        Some(format!("job-cancel:{id}")),
    )
    .unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    for session in [&first["id"], &child["id"]] {
        let turns = crate::Projection::new(&dispatch)
            .turns(session.as_str().unwrap())
            .unwrap();
        assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    }
    let turns = crate::Projection::new(&dispatch)
        .turns(other["id"].as_str().unwrap())
        .unwrap();
    assert_ne!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
}

#[test]
fn recovery_interrupts_claimed_children_and_cancels_their_orphaned_children() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child = request.clone();
    child["parent"] = Value::String(id.clone());
    child["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child.as_object().unwrap().clone())
        .unwrap();
    let mut other = request.clone();
    other["key"] = Value::String("independent".to_owned());
    let other = runtime
        .session_control(other.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    // The lost runtime had claimed the parent's turn but recorded no
    // running attempt, which is what a crash mid-claim leaves behind.
    let claim = dispatch
        .claim_next_queue_item_in_lane(
            AGENT_WORKER_NAME,
            ClaimToken::new("claim-lost").unwrap(),
            AGENT_LEASE_MS,
            current_time_ms().unwrap(),
            QueueLane::Any,
        )
        .unwrap()
        .expect("the parent's turn is claimable");
    let claimed = dispatch
        .queue_item(claim.queue_item_id())
        .unwrap()
        .expect("claimed item");
    assert_eq!(
        claimed.session_id().map(|session| session.as_str()),
        Some(id.as_str())
    );
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    let projection = crate::Projection::new(&dispatch);
    assert_eq!(
        projection.turns(&id).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled
    );
    assert_eq!(
        projection.turns(child["id"].as_str().unwrap()).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled,
        "a child of an interrupted parent never starts"
    );
    assert_ne!(
        projection.turns(other["id"].as_str().unwrap()).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled,
        "an unrelated queued job is left to run"
    );
    let events = dispatch.list_events(&EventFilter::default()).unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "ansi.job.interrupted"
                && event.session_id.as_deref() == Some(id.as_str()))
    );
    assert!(events.iter().any(|event| {
        event.event_type == "ansi.job.cancelled"
            && event.session_id.as_deref() == child["id"].as_str()
            && event.payload["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("runtime loss"))
    }));
}

#[test]
fn named_run_takes_precedence_over_cascade_and_keeps_later_turns() {
    for cascade in [false, true] {
        let (_temporary, runtime, _) = child_runtime();
        let control = |v: Value| {
            runtime
                .session_control(v.as_object().unwrap().clone())
                .unwrap()
        };
        let first =
            control(serde_json::json!({"action":"send","id":"solo","agent":"worker","text":"one"}));
        control(serde_json::json!({"action":"send","id":"solo","text":"two"}));
        for _ in 0..2 {
            control(serde_json::json!({
                "action":"cancel","id":"solo","run":first["queued"]["run_id"],"cascade":cascade
            }));
        }
        let turns = runtime
            .query(|db| crate::Projection::new(db).turns("solo").unwrap())
            .unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
        assert_ne!(turns[1].status(), ansi_dispatch::QueueItemStatus::Cancelled);
        runtime.shutdown().unwrap();
    }
}

#[test]
fn recovery_only_pairs_tool_calls_with_later_results_in_the_same_session() {
    use crate::projection::{TOOL_COMPLETED_EVENT, TOOL_FAILED_EVENT, TOOL_STARTED_EVENT};
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    // Two sessions share an id, and one session uses it again after completing a call.
    for (index, (session, kind)) in [
        ("other", TOOL_STARTED_EVENT),
        ("again", TOOL_STARTED_EVENT),
        ("again", TOOL_COMPLETED_EVENT),
        ("again", TOOL_STARTED_EVENT),
        ("done", TOOL_STARTED_EVENT),
        ("done", TOOL_COMPLETED_EVENT),
    ]
    .into_iter()
    .enumerate()
    {
        let mut call = draft(index);
        call.session_id = Some(session.to_owned());
        call.event_type = kind.to_owned();
        call.payload
            .insert("tool_call_id".to_owned(), Value::from("shared"));
        dispatch
            .append_trusted_event(Event::from_draft(&format!("call-{index}"), 100, call))
            .unwrap();
    }
    for _ in 0..2 {
        session_control::recover_open_calls(&mut dispatch).unwrap();
    }
    let failures = dispatch
        .list_events(&EventFilter {
            event_type: Some(TOOL_FAILED_EVENT.to_owned()),
            ..EventFilter::default()
        })
        .unwrap();
    let mut causes: Vec<_> = failures
        .iter()
        .map(|event| event.caused_by.as_deref().unwrap())
        .collect();
    causes.sort_unstable();
    assert_eq!(causes, ["call-0", "call-3"]);
}
