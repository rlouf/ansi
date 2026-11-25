//! End-to-end tests exercising the three zero-dependency reference adapters in
//! `examples/adapters/` (`inbox-py`, `webhook-ts`, and `echo-sh`) against
//! `ansi-adapter`'s `--describe` discovery, `AdapterSupervisor`, and optional
//! `WebhookServer`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ansi_adapter::{
    AdapterConfig, AdapterSupervisor, DeliveryRequest, IngressReceipt, IngressSink, WebhookConfig,
    describe_adapter,
};
use ansi_journal::DraftEvent;
use ansi_manifest::DeliverySemantics;
use serde_json::{Map, json};
use tempfile::tempdir;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

struct RecordingSink {
    prefix: &'static str,
    events: Mutex<Vec<DraftEvent>>,
}

impl RecordingSink {
    fn new(prefix: &'static str) -> Arc<Self> {
        Arc::new(Self {
            prefix,
            events: Mutex::new(Vec::new()),
        })
    }

    fn snapshot(&self) -> Vec<DraftEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl IngressSink for RecordingSink {
    fn ingest(&self, draft: DraftEvent) -> Result<IngressReceipt, String> {
        let mut events = self.events.lock().unwrap();
        events.push(draft);
        Ok(IngressReceipt {
            event_id: format!("{}_{}", self.prefix, events.len()),
            inserted: true,
        })
    }
}

fn post_http(
    addr: std::net::SocketAddr,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect webhook server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, resp_body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("HTTP status code");
    (status, resp_body.to_owned())
}

#[test]
fn example_inbox_py_polls_files_and_writes_replies() {
    let script = workspace_root().join("examples/adapters/inbox-py/inbox_adapter.py");
    let temp = tempdir().unwrap();
    let inbox = temp.path().join("inbox");
    let outbox = temp.path().join("outbox");
    fs::create_dir_all(&inbox).unwrap();

    let mut extra_env = BTreeMap::new();
    extra_env.insert(
        "ANSI_INBOX_DIR".to_owned(),
        inbox.to_str().unwrap().to_owned(),
    );
    extra_env.insert(
        "ANSI_INBOX_OUTBOX_DIR".to_owned(),
        outbox.to_str().unwrap().to_owned(),
    );
    let config = AdapterConfig {
        id: "inbox".to_owned(),
        command: vec![
            "python3".to_owned(),
            script.to_str().expect("utf8 path").to_owned(),
        ],
        env: Vec::new(),
        extra_env,
        cwd: None,
    };

    let spec = describe_adapter(&config).expect("describe inbox-py");
    assert_eq!(spec.id, "inbox");
    assert!(spec.ingress_event("inbox.message.received"));
    assert!(spec.operations.contains_key("inbox.reply.write"));

    let sink = RecordingSink::new("evt_inbox");
    let supervisor = AdapterSupervisor::start(vec![config], None, sink.clone())
        .expect("start inbox-py supervisor");

    fs::write(inbox.join("hello.md"), "Please summarize.\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !sink.snapshot().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "inbox-py did not emit ingress event"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let event = sink.snapshot().remove(0);
    assert_eq!(event.event_type, "inbox.message.received");
    assert_eq!(event.idempotency_key.as_deref(), Some("inbox:hello.md"));
    assert_eq!(event.payload["file"], "hello.md");
    assert_eq!(event.payload["body"], "Please summarize.\n");

    let result = supervisor
        .deliver(
            DeliveryRequest {
                effect_key: "eff_inbox_1".to_owned(),
                adapter_id: "inbox".to_owned(),
                operation: "inbox.reply.write".to_owned(),
                idempotency_key: "reply:1".to_owned(),
                payload: json!({"file": "reply.md", "body": "Summary ready.\n"})
                    .as_object()
                    .unwrap()
                    .clone(),
                options: Map::new(),
                semantics: DeliverySemantics::IdempotentWithKey,
            },
            || false,
        )
        .expect("deliver inbox.reply.write");
    assert!(result.contains_key("written"));
    assert_eq!(
        fs::read_to_string(outbox.join("reply.md")).unwrap(),
        "Summary ready.\n"
    );

    supervisor.shutdown();
}

#[test]
fn example_echo_sh_delivers_effects_over_ndjson() {
    let script = workspace_root().join("examples/adapters/echo-sh/echo.sh");
    let config = AdapterConfig {
        id: "echo".to_owned(),
        command: vec![
            "sh".to_owned(),
            script.to_str().expect("utf8 path").to_owned(),
        ],
        env: Vec::new(),
        extra_env: BTreeMap::new(),
        cwd: None,
    };

    let spec = describe_adapter(&config).expect("describe echo-sh");
    assert_eq!(spec.id, "echo");
    assert!(spec.operations.contains_key("echo.deliver"));

    let sink = RecordingSink::new("evt_echo");
    let supervisor =
        AdapterSupervisor::start(vec![config], None, sink).expect("start echo-sh supervisor");

    let result = supervisor
        .deliver(
            DeliveryRequest {
                effect_key: "eff_echo_1".to_owned(),
                adapter_id: "echo".to_owned(),
                operation: "echo.deliver".to_owned(),
                idempotency_key: "echo:1".to_owned(),
                payload: json!({"ping": "pong"}).as_object().unwrap().clone(),
                options: Map::new(),
                semantics: DeliverySemantics::IdempotentWithKey,
            },
            || false,
        )
        .expect("deliver echo.deliver");
    assert_eq!(result["echoed"], true);

    supervisor.shutdown();
}

#[test]
fn example_webhook_ts_verifies_hmac_and_delivers_effects() {
    let script = workspace_root().join("examples/adapters/webhook-ts/index.ts");
    // Skip cleanly only if `node` is absent or too old to strip TypeScript natively.
    let probe = Command::new("node").arg(&script).arg("--describe").output();
    let Ok(probe) = probe else {
        return;
    };
    if !probe.status.success() {
        return;
    }

    let mut extra_env = BTreeMap::new();
    extra_env.insert("WEBHOOK_SECRET".to_owned(), "top-secret".to_owned());
    let config = AdapterConfig {
        id: "webhook".to_owned(),
        command: vec![
            "node".to_owned(),
            script.to_str().expect("utf8 path").to_owned(),
        ],
        env: Vec::new(),
        extra_env,
        cwd: None,
    };

    let spec = describe_adapter(&config).expect("describe webhook-ts");
    assert_eq!(spec.id, "webhook");
    assert!(spec.http);
    assert!(spec.ingress_event("webhook.received"));
    assert!(spec.operations.contains_key("webhook.notify"));

    let sink = RecordingSink::new("evt_wh");
    let supervisor = AdapterSupervisor::start(
        vec![config],
        Some(WebhookConfig {
            bind: "127.0.0.1:0".to_owned(),
            route_prefix: "/adapters".to_owned(),
            max_body_bytes: 1024 * 1024,
            request_timeout_ms: 5_000,
        }),
        sink.clone(),
    )
    .expect("start webhook-ts supervisor");

    let addr = supervisor.webhook_addr().expect("webhook server bound");
    let body = r#"{"action":"opened","number":42}"#;

    // Unsigned request is rejected with 401.
    let (status, _) = post_http(addr, "/adapters/webhook/github", &[], body);
    assert_eq!(status, 401);

    // Compute exact HMAC-SHA256 using Node crypto so the test has zero extra Rust deps.
    let sig_out = Command::new("node")
        .args([
            "-e",
            "const c=require('node:crypto'); process.stdout.write('sha256='+c.createHmac('sha256','top-secret').update(process.argv[1]).digest('hex'));",
            body,
        ])
        .output()
        .unwrap();
    assert!(sig_out.status.success());
    let signature = String::from_utf8(sig_out.stdout).unwrap();

    let (status, resp_body) = post_http(
        addr,
        "/adapters/webhook/github",
        &[
            ("X-Signature-256", &signature),
            ("X-Delivery-Id", "deliv-42"),
        ],
        body,
    );
    assert_eq!(status, 202, "unexpected webhook response: {resp_body}");
    assert!(resp_body.contains("evt_wh_1"));

    let events = sink.snapshot();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "webhook.received");
    assert_eq!(events[0].idempotency_key.as_deref(), Some("deliv-42"));
    assert_eq!(events[0].payload["path"], "/github");
    assert_eq!(events[0].payload["body"]["number"], 42);

    let result = supervisor
        .deliver(
            DeliveryRequest {
                effect_key: "eff_wh_1".to_owned(),
                adapter_id: "webhook".to_owned(),
                operation: "webhook.notify".to_owned(),
                idempotency_key: "notify:1".to_owned(),
                payload: json!({"message": "deployed"}).as_object().unwrap().clone(),
                options: Map::new(),
                semantics: DeliverySemantics::AtLeastOnce,
            },
            || false,
        )
        .expect("deliver webhook.notify");
    assert_eq!(result["notified"], true);

    supervisor.shutdown();
}
