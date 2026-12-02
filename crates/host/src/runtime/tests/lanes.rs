//! Which work each lane claims, how many run at once, and what a queued
//! turn keeps across a restart or a retry.

use super::*;

#[test]
fn an_interactive_runtime_claims_user_turns_but_never_routed_work() {
    let temporary = TempDir::new().expect("temporary directory");
    let revision = project(temporary.path());
    let (ran_sender, ran) = mpsc::channel();
    let runtime = Runtime::start_interactive_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
        Arc::new(move |task, _cancellation| {
            let _sent = ran_sender.send(task.event.event_type.clone());
            completed_agent_execution()
        }),
    )
    .expect("interactive runtime");
    runtime.ingest(draft(1)).expect("routed ingress");
    assert!(
        ran.recv_timeout(Duration::from_millis(400)).is_err(),
        "routed work must stay queued for a server"
    );
    let status = runtime.status().expect("runtime status");
    assert_eq!(status.queue.get("available"), Some(&1));

    let request = ansi_dispatch::SessionMessageRequest::new(
        "hello",
        "worker",
        "session-lane".parse().expect("session id"),
        revision.revision_id(),
        "run-lane".parse().expect("run id"),
    );
    let now = current_time_ms().expect("clock");
    let identities = ansi_dispatch::SessionMessageIdentities::new(
        runtime_identity(now),
        runtime_identity(now),
        runtime_identity(now),
    );
    runtime
        .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
        .expect("actor")
        .expect("session message");
    assert_eq!(
        ran.recv_timeout(Duration::from_secs(5))
            .expect("the user turn runs"),
        "session.message.requested"
    );
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn a_server_runtime_fires_schedules_on_its_own_deadline() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Runs every minute.\nschedules:\n  - cron: '* * * * *'\n    timezone: UTC\n---\nWork.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let (ran_sender, ran) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            let _sent = ran_sender.send(task.event.event_type.clone());
            completed_agent_execution()
        }),
    )
    .expect("server runtime");
    assert_eq!(
        ran.recv_timeout(Duration::from_secs(5))
            .expect("the schedule fires without a command"),
        "agent.worker.scheduled"
    );
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn ingress_wakes_and_routes_without_a_poll_interval() {
    let temporary = TempDir::new().expect("temporary directory");
    let runtime = Runtime::start_without_agents_for_test(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
    )
    .expect("reactive runtime");
    let wake = runtime.subscribe();
    let result = runtime.ingest(draft(1)).expect("ingress");
    assert!(result.inserted);
    assert_eq!(result.route_count, 1);
    assert!(wake.has_changed().expect("ingress wake"));
    let status = runtime.status().expect("runtime status");
    assert_eq!(status.queue.get("available"), Some(&1));
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn agent_steps_receive_journal_identity_and_live_progress() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (recorded_sender, recorded_receiver) = mpsc::channel();
    let trace_object = ansi_substrate::Object {
        kind: "test.agent_step".to_owned(),
        schema: "test.agent_step.v1".to_owned(),
        data: serde_json::from_value(serde_json::json!({"text": "Hello"})).expect("trace data"),
        links: Vec::new(),
    };
    let trace_object_id = trace_object
        .content_address()
        .expect("trace address")
        .to_string();
    let trace = ansi_agent::TraceBatch {
        objects: vec![ansi_agent::AddressedObject {
            id: trace_object_id.clone(),
            object: trace_object,
        }],
        derivations: Vec::new(),
    };
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let sink = task
                .event_sink
                .expect("the runtime injects an agent event sink");
            sink.record_trace(&trace)
                .expect("the actor stores the agent trace");
            sink.observe(AgentProgress {
                queue_item_id: task.queue_item_id.clone(),
                agent_slug: task.agent.slug.clone(),
                session_id: task.session_id.clone(),
                run_id: task.run_id.clone(),
                observation: ansi_agent::Observation::TextDelta {
                    text: "Hello".to_owned(),
                },
            });
            let event_id = sink
                .record(
                    "agent-model-1",
                    &DraftEvent {
                        event_type: "ansi.model_call.completed".to_owned(),
                        source: format!("agent:{}", task.agent.slug),
                        payload: Map::new(),
                        idempotency_key: Some("model:1".to_owned()),
                        caused_by: Some(task.event.id),
                        session_id: Some(task.session_id),
                        run_id: Some(task.run_id),
                        turn_id: None,
                    },
                )
                .expect("the actor stores the agent step");
            let _sent = recorded_sender.send(event_id);
            completed_agent_execution()
        }),
    )
    .expect("reactive runtime");
    let mut progress = runtime.subscribe_progress();

    runtime.ingest(draft(1)).expect("ingress");
    assert_eq!(
        recorded_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("recorded agent step"),
        "agent-model-1"
    );
    let update = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("progress runtime")
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), progress.recv())
                .await
                .expect("agent progress arrives")
                .expect("agent progress channel remains open")
        });
    assert_eq!(
        update.observation,
        ansi_agent::Observation::TextDelta {
            text: "Hello".to_owned()
        }
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runtime.status().expect("runtime status").active_agents != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "agent completion timed out"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");

    let dispatch = Dispatch::open(&database).expect("read dispatch journal");
    let events = dispatch
        .list_events(&EventFilter {
            event_type: Some("ansi.model_call.completed".to_owned()),
            ..EventFilter::default()
        })
        .expect("agent step events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, "agent-model-1");
    assert!(events[0].cursor.is_some());
    assert_eq!(events[0].idempotency_key.as_deref(), Some("model:1"));
    assert!(
        dispatch
            .trace_object(&trace_object_id)
            .expect("agent trace object")
            .is_some()
    );
}

#[test]
fn subagent_slots_reserve_capacity_for_human_turns() {
    let (temporary, runtime, mut request) = child_runtime();
    for index in 0..9 {
        request["key"] = serde_json::json!(format!("slots-{index}"));
        runtime
            .session_control(request.as_object().unwrap().clone())
            .unwrap();
    }
    let revision = project(&temporary.path().join("repository"));
    for index in 0..3 {
        let request = ansi_dispatch::SessionMessageRequest::new(
            "hello",
            "worker",
            format!("human-{index}").parse().unwrap(),
            revision.revision_id(),
            format!("human-run-{index}").parse().unwrap(),
        );
        let now = current_time_ms().unwrap();
        let identities = ansi_dispatch::SessionMessageIdentities::new(
            runtime_identity(now),
            runtime_identity(now),
            runtime_identity(now),
        );
        runtime
            .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
            .unwrap()
            .unwrap();
    }
    runtime.shutdown().unwrap();
    let (sender, receiver) = mpsc::channel();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::clone(&released);
    let runtime = Runtime::start_interactive_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            sender.send(task.session_id.starts_with("human-")).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !release.load(std::sync::atomic::Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            completed_agent_execution()
        }),
    )
    .unwrap();
    let mut humans = 0;
    for _ in 0..10 {
        if receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            humans += 1;
        }
    }
    assert_eq!(humans, 2);
    assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
    released.store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..2 {
        receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    runtime.shutdown().unwrap();
}

#[test]
fn slot_counts_require_positive_integers() {
    assert_eq!(parse_slot_count("slots", "8").unwrap(), 8);
    for value in ["0", "-1", "abc", "", "184467440737095516160"] {
        assert!(parse_slot_count("slots", value).is_err());
    }
}

#[test]
fn agent_lane_runs_four_independent_agents_in_parallel() {
    let temporary = TempDir::new().expect("temporary directory");
    let barrier = Arc::new(Barrier::new(5));
    let runner_barrier = Arc::clone(&barrier);
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
        Arc::new(move |_task, _cancellation| {
            runner_barrier.wait();
            completed_agent_execution()
        }),
    )
    .expect("reactive runtime");
    for id in 0..4 {
        runtime.ingest(draft(id)).expect("ingress");
    }
    barrier.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.queue.get("completed") == Some(&4) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent work must complete"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn queued_turns_keep_their_own_context_across_restart_and_retry() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let revision = project_with_retry_backoff(temporary.path(), 0.05);
    let runtime = Runtime::start_without_agents_for_test(&database, revision.clone()).unwrap();
    let contexts = [
        InvocationContext::Shell {
            cwd: temporary.path().join("first"),
            strict_filter: false,
            external_execution: None,
        },
        InvocationContext::Standalone {
            cwd: temporary.path().to_path_buf(),
        },
        InvocationContext::Shell {
            cwd: temporary.path().join("last"),
            strict_filter: false,
            external_execution: None,
        },
    ];
    for (index, context) in contexts.iter().enumerate() {
        let context = serde_json::to_value(context)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        let request = ansi_dispatch::SessionMessageRequest::new(
            format!("turn-{index}"),
            "worker",
            "session-context".parse().unwrap(),
            revision.revision_id(),
            format!("run-context-{index}").parse().unwrap(),
        )
        .with_context(context);
        let now = current_time_ms().unwrap();
        let identities = ansi_dispatch::SessionMessageIdentities::new(
            runtime_identity(now),
            runtime_identity(now),
            runtime_identity(now),
        );
        runtime
            .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
            .unwrap()
            .unwrap();
    }
    runtime.shutdown().unwrap();
    let (sender, receiver) = mpsc::channel();
    let failed = std::sync::atomic::AtomicBool::new(false);
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        revision,
        Arc::new(move |task, _cancellation| {
            let first = task.event.payload["message"] == "turn-0";
            sender
                .send((task.event.payload["message"].clone(), task.invocation))
                .unwrap();
            if first && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return AgentExecution::Failed(AgentExecutionError::new(
                    "retry this turn",
                    AttemptFailureCode::AgentExecutionFailed,
                ));
            }
            completed_agent_execution()
        }),
    )
    .unwrap();
    let mut seen = [0; 3];
    for _ in 0..4 {
        let (message, context) = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
        let index = match message.as_str().unwrap() {
            "turn-0" => 0,
            "turn-1" => 1,
            "turn-2" => 2,
            other => panic!("unexpected message {other}"),
        };
        assert_eq!(context, contexts[index]);
        seen[index] += 1;
    }
    assert_eq!(seen, [2, 1, 1]);
    runtime.shutdown().unwrap();
}

#[test]
fn queued_work_uses_its_recorded_revision_after_restart() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let initial = project(temporary.path());
    let runtime =
        Runtime::start_without_agents_for_test(&database, initial).expect("reactive runtime");
    runtime.ingest(draft(1)).expect("ingress");
    fs::write(
        temporary.path().join("agents/worker.md"),
        "---\nname: Worker\ndescription: Routes events.\nsubscribes: [example.created]\n---\nReplacement work.\n",
    )
    .expect("replacement agent source");
    let replacement = ProjectRevision::load(temporary.path()).expect("replacement project");
    runtime.reload(replacement.clone()).expect("reload");
    runtime.shutdown().expect("runtime shutdown");

    let (sender, receiver) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        replacement,
        Arc::new(move |task, _cancellation| {
            let _sent = sender.send(task.agent.instructions);
            completed_agent_execution()
        }),
    )
    .expect("reactive runtime");
    let instructions = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("queued work must execute");
    assert!(instructions.contains("Work."));
    assert!(!instructions.contains("Replacement work."));
    runtime.shutdown().expect("runtime shutdown");
}
