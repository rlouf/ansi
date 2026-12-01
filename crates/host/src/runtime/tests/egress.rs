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

#[test]
fn configured_adapter_bridges_http_webhook_ingress_and_inferred_egress_end_to_end() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    let delivered_file = temporary.path().join("delivered.json");

    // Agent uses the simplified syntax: plain strings, no `connector:` field.
    fs::write(
        agents.join("responder.md"),
        "---\naccepts: hook.received\npublishes: hook.reply\n---\nReply to hooks.\n",
    )
    .expect("agent source");

    let adapter_script = temporary.path().join("adapter.py");
    fs::write(
        &adapter_script,
        format!(
            r#"
import base64, json, sys

DELIVERED = {delivered:?}

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

if "--describe" in sys.argv:
    send({{
        "id": "hook",
        "protocol_versions": [0],
        "http": True,
        "events": {{
            "hook.received": None,
            "hook.reply": None,
        }},
        "operations": [
            {{"name": "hook.reply", "semantics": "idempotent_with_key"}}
        ],
    }})
    sys.exit(0)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    op = msg.get("op")
    if op == "shutdown":
        sys.exit(0)
    if op == "http":
        body = json.loads(base64.b64decode(msg["body_b64"]).decode("utf-8"))
        send({{
            "op": "publish",
            "req": "pub-" + msg["req"],
            "event_type": "hook.received",
            "idempotency_key": "hook:" + body["id"],
            "payload": body,
        }})
        ack = json.loads(sys.stdin.readline())
        send({{
            "op": "http_response",
            "req": msg["req"],
            "status": 202 if ack["op"] == "ack" else 400,
            "body": json.dumps(ack),
        }})
    elif op == "deliver":
        import os
        tmp = DELIVERED + ".tmp"
        with open(tmp, "w") as handle:
            json.dump(msg, handle)
        os.replace(tmp, DELIVERED)
        send({{
            "op": "result",
            "effect_key": msg["effect_key"],
            "status": "completed",
            "result": {{"delivered": True}},
        }})
"#,
            delivered = delivered_file.to_str().expect("utf8 path")
        ),
    )
    .expect("adapter script");

    fs::write(
        temporary.path().join("ansi.toml"),
        format!(
            "[webhooks]\nbind = \"127.0.0.1:0\"\n\n[[adapters]]\nid = \"hook\"\ncommand = [\"python3\", {:?}]\n",
            adapter_script.to_str().expect("utf8 script path")
        ),
    )
    .expect("ansi.toml");

    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let runtime = Runtime::start_with_test_agent_and_built_in_egress(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(|task, _cancellation| {
            let text = task.event.payload["text"].as_str().unwrap_or_default();
            AgentExecution::Completed(AttemptCompletion::new(
                "2026-11-25T00:00:00Z",
                ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                Map::new(),
                vec![ansi_dispatch::AttemptControl::publish(
                    "reply-1",
                    "hook.reply",
                    serde_json::json!({"reply": format!("echo:{text}")})
                        .as_object()
                        .expect("reply payload")
                        .clone(),
                    None,
                    0,
                )],
            ))
        }),
    )
    .expect("runtime with built-in adapters");

    let addr = runtime
        .webhook_addr()
        .expect("query webhook addr")
        .expect("webhook listener bound");
    let body = r#"{"id":"m-1","text":"ping"}"#;
    let mut stream = TcpStream::connect(addr).expect("connect webhook");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let req = format!(
        "POST /adapters/hook/events HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");
    assert!(response.starts_with("HTTP/1.1 202"), "{response}");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !delivered_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "egress delivery never reached adapter; status: {:?}",
            runtime.status().expect("status")
        );
        thread::sleep(Duration::from_millis(20));
    }
    let delivered: Value =
        serde_json::from_slice(&fs::read(&delivered_file).expect("read delivered")).expect("json");
    assert_eq!(delivered["operation"], "hook.reply");
    assert_eq!(delivered["payload"]["reply"], "echo:ping");
    assert_eq!(delivered["semantics"], "idempotent_with_key");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("status");
        if status.pending_egress == 0 && status.active_egress == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "egress did not settle"
        );
        thread::sleep(Duration::from_millis(15));
    }
    runtime.shutdown().expect("runtime shutdown");
}
