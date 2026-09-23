//! How a child is named from outside: exact ids first, unique prefixes
//! resolved to canonical ids, and authorization kept to direct children.

use super::*;

#[test]
fn public_child_selectors_prefer_exact_ids_and_include_incomplete_setups() {
    let (_temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = child["id"].as_str().unwrap().to_owned();
    let setup = format!("{id}-unfinished");
    let setup_id = setup.clone();
    runtime
        .mutate(move |dispatch| {
            append_child_fact(
                dispatch,
                "preparing",
                &setup_id,
                "parent",
                serde_json::json!({"id": setup_id, "key": "unfinished"}),
                None,
            )
        })
        .unwrap()
        .unwrap();
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], id);
    assert_eq!(shown["status"], "queued");
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": format!("{id}-un")})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], setup);
    assert_eq!(shown["status"], "setup_failed");

    let before = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    for action in ["show", "send", "cancel", "answer"] {
        for (selector, diagnostic) in [
            (&id[..id.len() - 1], "ambiguous session ID"),
            ("missing-session", "unknown session ID"),
        ] {
            let error = runtime
                .session_control(
                    serde_json::json!({"action": action, "id": selector,
                        "text": "must not be submitted", "lease": "inactive-executor"})
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{action}: {error}");
        }
    }
    let after = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
    runtime.shutdown().unwrap();
}

#[test]
fn public_child_prefixes_persist_canonical_ids_and_leave_question_ids_exact() {
    let (_temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = child["id"].as_str().unwrap().to_owned();
    let prefix = &id[..12];
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": prefix})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], id);
    let session = id.clone();
    runtime
        .mutate(move |dispatch| {
            append_child_fact(
                dispatch,
                "question",
                &session,
                &session,
                serde_json::json!({"question_id": "question-full", "run": "run",
                    "text": "Proceed?", "answer": null, "owner": null}),
                None,
            )
        })
        .unwrap()
        .unwrap();
    let error = runtime
        .session_control(
            serde_json::json!({"action": "answer", "id": prefix,
                "question_id": "question-", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("no matching pending question"));
    let answer = runtime
        .session_control(
            serde_json::json!({"action": "answer", "id": prefix,
                "question_id": "question-full", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
    assert_eq!(answer["text"], "yes");
    for action in ["send", "cancel"] {
        let result = runtime
            .session_control(
                serde_json::json!({"action": action, "id": prefix, "text": "follow up"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        assert_eq!(result["id"], id);
    }
    let events = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    let mut answers = 0;
    let mut messages = 0;
    let mut cancellations = 0;
    for event in events {
        match event.event_type.as_str() {
            "ansi.job.answer" => {
                answers += 1;
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
            }
            "session.message.requested" => {
                messages += 1;
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
                assert_eq!(event.payload["context"]["delegation"]["session_id"], id);
            }
            "ansi.job.cancelled" => {
                cancellations += 1;
                assert_eq!(event.payload["session_id"], id);
            }
            _event_type => {}
        }
    }
    assert_eq!(answers, 1);
    assert_eq!(messages, 2);
    assert_eq!(cancellations, 1);
    runtime.shutdown().unwrap();
}

#[test]
fn public_child_prefixes_preserve_direct_child_authorization() {
    let (temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let id = child["id"].as_str().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    append_child_fact(
        &mut dispatch,
        "question",
        id,
        id,
        serde_json::json!({"question_id": "question", "run": "run",
            "text": "Proceed?", "answer": null, "owner": null}),
        None,
    )
    .unwrap();
    let revision = ProjectRevision::load(&temporary.path().join("repository")).unwrap();
    let lease = ExecutorLease {
        token: "executor".to_owned(),
        session: "unrelated-parent".to_owned(),
        run: "run".to_owned(),
        cwd: temporary.path().join("repository"),
        revision: revision.revision_id().to_owned(),
        agent: "worker".to_owned(),
        cancellation: CancellationToken::new(),
        waiting: Arc::default(),
        source_active: Arc::default(),
        waiters: BTreeSet::new(),
        parent_cursor: 0,
        brief: Vec::new(),
        strict_filter: false,
    };
    let mut state = ActorState {
        project: ServedProject {
            routes: revision.routes().unwrap(),
            scheduler: Scheduler::from_agents(revision.agents()).unwrap(),
            revision,
            next_schedule_tick_ms: 0,
            archive: ProjectRevisionStore::new(temporary.path().join("revisions")),
        },
        egress: EgressLane {
            services: None,
            active: BTreeMap::new(),
        },
        active_agents: BTreeMap::new(),
        lanes: Lanes::server(),
        plugins: Arc::new(LazyPluginService::new(ServiceConfig {
            plugins_dir: None,
            credentials: None,
            runtime_dir: temporary.path().join("run"),
            shim_executable: std::env::current_exe().unwrap(),
        })),
        executors: BTreeMap::from([(lease.token.clone(), lease)]),
        index: std::cell::RefCell::default(),
        stopping: None,
    };
    let before = dispatch.list_events(&EventFilter::default()).unwrap();
    for (action, diagnostic) in [
        ("send", "only to its direct children"),
        ("answer", "only its direct children's questions"),
        ("cancel", "only itself or its direct children"),
    ] {
        let error = session_control(
            &mut dispatch,
            &mut state,
            serde_json::json!({"action": action, "id": &id[..12],
                "lease": "executor", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{action}: {error}");
    }
    assert_eq!(
        dispatch.list_events(&EventFilter::default()).unwrap(),
        before
    );
    state.executors.get_mut("executor").unwrap().session = "parent".to_owned();
    for action in ["send", "answer", "cancel"] {
        session_control(
            &mut dispatch,
            &mut state,
            serde_json::json!({"action": action, "id": &id[..12],
                "lease": "executor", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
    }
}
