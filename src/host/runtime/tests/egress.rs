//! Outbound deliveries: a published event delivered once its effect
//! starts, and the status that reports what is running and ready.

use super::*;

fn publishing_agent_runner(_task: AgentTask, _cancellation: CancellationToken) -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        "2026-08-13T00:00:00Z",
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        vec![ansi_dispatch::AttemptControl::publish(
            "publish-message",
            "message.send",
            serde_json::json!({"text": "hello"})
                .as_object()
                .expect("message payload")
                .clone(),
            None,
            0,
        )],
    ))
}

#[test]
fn egress_lane_delivers_a_published_event_after_its_effect_starts() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\npublishes:\n  - event: message.send\n    with: {channel: test}\n    idempotency_key: 'message:{id}'\n---\nWork.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let (sender, receiver) = mpsc::channel();
    let connector = EgressTarget::new(
        "messages",
        "message.send",
        EffectDeliverySemantics::IdempotentWithKey,
    )
    .expect("connector egress");
    let runtime = Runtime::start_with_test_agent_and_egress_runners(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(publishing_agent_runner),
        Arc::new(move |task, _cancellation| {
            let _sent = sender.send(task);
            EgressExecution::Completed(Map::new())
        }),
        BTreeMap::from([("message.send".to_owned(), connector)]),
    )
    .expect("reactive runtime");
    let _ingress = runtime.ingest(draft(1)).expect("ingress");
    let task = match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(task) => task,
        Err(error) => panic!(
            "connector delivery: {error}; status: {:?}",
            runtime.status().expect("runtime status")
        ),
    };
    assert_eq!(task.connector_id, "messages");
    assert_eq!(task.operation, "message.send");
    assert_eq!(task.payload["text"], "hello");
    assert_eq!(task.options["channel"], "test");
    assert!(task.idempotency_key.starts_with("message:runtime_"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.pending_egress == 0 && status.active_egress == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "connector work must complete"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn egress_status_reports_active_and_ready_deliveries() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\npublishes:\n  - event: message.send\n    with: {channel: test}\n---\nWork.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let (task_sender, task_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let release_receiver = Arc::new(Mutex::new(release_receiver));
    let connector = EgressTarget::new(
        "messages",
        "message.send",
        EffectDeliverySemantics::IdempotentWithKey,
    )
    .expect("connector egress");
    let runtime = Runtime::start_with_test_agent_and_egress_runners(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(publishing_agent_runner),
        Arc::new({
            let release_receiver = Arc::clone(&release_receiver);
            move |task, _cancellation| {
                let _sent = task_sender.send(task);
                let release = release_receiver
                    .lock()
                    .expect("egress release state")
                    .recv();
                if release.is_err() {
                    return EgressExecution::Failed("the egress test stopped".to_owned());
                }
                EgressExecution::Completed(Map::new())
            }
        }),
        BTreeMap::from([("message.send".to_owned(), connector)]),
    )
    .expect("reactive runtime");
    for id in 0..5 {
        runtime.ingest(draft(id)).expect("ingress");
    }
    for _ in 0..4 {
        task_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("active connector delivery");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.active_egress == 4 && status.pending_egress == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "egress status must show four active and one ready delivery: {status:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..5 {
        release_sender.send(()).expect("release connector delivery");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.active_egress == 0 && status.pending_egress == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "connector deliveries must complete: {status:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");
}
