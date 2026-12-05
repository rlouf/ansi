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
