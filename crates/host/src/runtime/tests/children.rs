//! Admitting children: tree limits, idempotent admission, questions and
//! their answers, and setups interrupted before they finished.

use super::*;

#[test]
fn a_question_has_one_live_input_owner_and_one_durable_answer() {
    let temporary = TempDir::new().unwrap();
    let revision = project(temporary.path());
    let runtime =
        Runtime::start_without_agents_for_test(temporary.path().join("ansi.sqlite"), revision)
            .unwrap();
    runtime.mutate(|dispatch| append_child_fact(dispatch, "question", "session", "session",
        serde_json::json!({"question_id": "question", "run": "run", "text": "Proceed?", "answer": null, "owner": null}), None)).unwrap().unwrap();
    let call = |params: Value| runtime.session_control(params.as_object().unwrap().clone());
    let claim = serde_json::json!({"action": "claim_input", "id": "session", "question_id": "question", "pid": std::process::id(), "owner": "first"});
    call(claim.clone()).unwrap();
    let mut other = claim;
    other["owner"] = Value::String("second".to_owned());
    assert!(
        call(other)
            .unwrap_err()
            .to_string()
            .contains("another live client")
    );
    let answer = serde_json::json!({"action": "answer", "id": "session", "question_id": "question", "owner": "first", "text": ""});
    assert_eq!(call(answer.clone()).unwrap()["text"], "");
    call(answer).unwrap();
    assert_eq!(
        runtime
            .query(|dispatch| dispatch.list_events(&EventFilter {
                event_type: Some("ansi.job.answer".to_owned()),
                ..EventFilter::default()
            }))
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    runtime.shutdown().unwrap();
}

#[test]
fn admission_observes_durable_cancellation_before_the_worker_receives_its_signal() {
    let temporary = TempDir::new().unwrap();
    let (opened, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = std::sync::Mutex::new(released);
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let sink = task.event_sink.unwrap();
            let lease = sink
                .executor_open(&task.session_id, &task.run_id, &task.project_root)
                .unwrap();
            opened
                .send((lease.token.clone(), task.queue_item_id))
                .unwrap();
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            sink.session_control(
                serde_json::json!({"action": "_executor_close", "lease": lease.token}),
            )
            .unwrap();
            completed_agent_execution()
        }),
    )
    .unwrap();
    runtime.ingest(draft(1)).unwrap();
    let (lease, item) = received.recv_timeout(Duration::from_secs(5)).unwrap();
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
    let error = runtime.session_control(serde_json::json!({"action": "admit", "lease": lease, "objective": "must not start", "key": "racing-child"}).as_object().unwrap().clone()).unwrap_err();
    release.send(()).unwrap();
    assert!(error.to_string().contains("durable cancellation request"));
    runtime.shutdown().unwrap();
}

#[test]
fn child_admission_is_idempotent_and_retains_isolated_inputs_before_queueing() {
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
    let mut forged = request.as_object().unwrap().clone();
    forged.insert("key".to_owned(), Value::String("request-2".to_owned()));
    forged.insert("lease".to_owned(), Value::String("forged".to_owned()));
    assert!(
        runtime
            .session_control(forged)
            .unwrap_err()
            .to_string()
            .contains("lease")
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
    assert!(list["setups"].as_array().unwrap().is_empty());
    runtime.shutdown().unwrap();
}

#[test]
fn interrupted_setup_remains_inspectable_and_the_same_key_cannot_replay_it() {
    let (temporary, runtime, request) = child_runtime();
    let failed_id = "session-setup-failed";
    let directory = temporary.path().join("repository");
    runtime
        .mutate(move |dispatch| {
            append_child_fact(
                dispatch,
                "preparing",
                failed_id,
                "parent",
                serde_json::json!({"id": failed_id, "key": "request-1", "directory": directory}),
                Some("job-prepare:parent:request-1".to_owned()),
            )?;
            append_child_fact(
                dispatch,
                "setup_failed",
                failed_id,
                "parent",
                serde_json::json!({"id": failed_id, "error": "interrupted", "directory": directory}),
                None,
            )
        })
        .unwrap()
        .unwrap();
    assert!(
        runtime
            .session_control(request.as_object().unwrap().clone())
            .unwrap_err()
            .to_string()
            .contains("did not finish")
    );
    let list = runtime
        .session_control(
            serde_json::json!({"action": "list"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert!(list["sessions"].as_array().unwrap().is_empty());
    assert_eq!(list["setups"].as_array().unwrap().len(), 1);
    let setup = &list["setups"][0];
    assert_eq!(setup["status"], "setup_failed");
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": setup["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown, *setup);
    runtime.shutdown().unwrap();
}
