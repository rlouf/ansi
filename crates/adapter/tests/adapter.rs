//! Conformance vector and live-subprocess integration tests for `ansi-adapter`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ansi_adapter::{
    AdapterConfig, AdapterSupervisor, DeliveryRequest, IngressReceipt, IngressSink,
    SupervisionPolicy, WebhookConfig, decode_adapter_message, decode_host_message, encode_line,
};
use ansi_journal::DraftEvent;
use ansi_manifest::DeliverySemantics;
use serde_json::{Map, Value};
use tempfile::tempdir;

#[derive(Default)]
struct MemoryIngress {
    events: Mutex<Vec<DraftEvent>>,
}

impl IngressSink for MemoryIngress {
    fn ingest(&self, draft: DraftEvent) -> Result<IngressReceipt, String> {
        let mut guard = self.events.lock().unwrap();
        let id = format!("evt_{}", guard.len() + 1);
        guard.push(draft);
        Ok(IngressReceipt {
            event_id: id,
            inserted: true,
        })
    }
}

#[test]
fn adapter_v0_wire_vectors_round_trip_and_reject_invalid_frames() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let vectors: Value = serde_json::from_slice(
        &fs::read(workspace.join("spec/vectors/adapter/messages.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(vectors["format"], "adapter-v0");

    for entry in vectors["adapter_messages"]["valid"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let raw = serde_json::to_string(&entry["json"]).unwrap();
        let parsed = decode_adapter_message(&raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        let reencoded = encode_line(&parsed).unwrap();
        let reparsed = decode_adapter_message(reencoded.trim()).unwrap();
        assert_eq!(parsed, reparsed, "{name}");
    }

    for entry in vectors["adapter_messages"]["invalid"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let raw = serde_json::to_string(&entry["json"]).unwrap();
        assert!(decode_adapter_message(&raw).is_err(), "{name}");
    }

    for entry in vectors["host_messages"]["valid"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let raw = serde_json::to_string(&entry["json"]).unwrap();
        let parsed = decode_host_message(&raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        let reencoded = encode_line(&parsed).unwrap();
        let reparsed = decode_host_message(reencoded.trim()).unwrap();
        assert_eq!(parsed, reparsed, "{name}");
    }
}

fn write_script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    path.to_str().unwrap().to_owned()
}

fn http_post(addr: std::net::SocketAddr, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Test-Sig: sha256=abc\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, resp_body) = response.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, resp_body.to_owned())
}

#[test]
fn supervised_python_adapter_handles_ingress_egress_webhooks_and_crash_restart() {
    let dir = tempdir().unwrap();
    let marker = dir.path().join("crashed_once");
    let script = write_script(
        dir.path(),
        "mock_adapter.py",
        r#"
import base64, json, os, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

if "--describe" in sys.argv:
    send({
        "id": "mock",
        "protocol_versions": [0],
        "http": True,
        "events": {
            "mock.hook": {
                "type": "object",
                "properties": {"hello": {"type": "string"}},
                "required": ["hello"],
                "additionalProperties": False,
            },
            "mock.reply": None,
        },
        "operations": [
            {"name": "mock.reply", "semantics": "idempotent_with_key"}
        ],
        "settings": ["MOCK_SECRET"],
    })
    sys.exit(0)

secret = os.environ.get("MOCK_SECRET", "")
marker = os.environ["CRASH_MARKER"]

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
        send({
            "op": "publish",
            "req": "pub-" + msg["req"],
            "event_type": "mock.hook",
            "idempotency_key": "hook:" + msg.get("query", ""),
            "payload": body,
        })
        ack = json.loads(sys.stdin.readline())
        if ack["op"] == "ack":
            send({
                "op": "http_response",
                "req": msg["req"],
                "status": 202,
                "headers": {"content-type": "application/json"},
                "body": json.dumps({"event_id": ack["event_id"], "path": msg["path"], "sig": msg["headers"].get("x-test-sig")}),
            })
        else:
            send({
                "op": "http_response",
                "req": msg["req"],
                "status": 400,
                "body": ack["error"],
            })
    elif op == "deliver":
        if msg["payload"].get("crash_once") and not os.path.exists(marker):
            with open(marker, "w") as f:
                f.write("1")
            sys.exit(42)
        send({"op": "heartbeat", "effect_key": msg["effect_key"]})
        if msg["payload"].get("fail"):
            send({
                "op": "result",
                "effect_key": msg["effect_key"],
                "status": "failed",
                "error": "upstream rejected",
            })
        else:
            send({
                "op": "result",
                "effect_key": msg["effect_key"],
                "status": "completed",
                "result": {
                    "echo": msg["payload"].get("text"),
                    "secret": secret,
                    "channel": msg["options"].get("channel"),
                    "key": msg["idempotency_key"],
                },
            })
"#,
    );

    let ingress = Arc::new(MemoryIngress::default());
    let mut extra_env = BTreeMap::new();
    extra_env.insert("MOCK_SECRET".to_owned(), "top-secret".to_owned());
    extra_env.insert(
        "CRASH_MARKER".to_owned(),
        marker.to_str().unwrap().to_owned(),
    );

    let supervisor = AdapterSupervisor::start_with_policy(
        vec![AdapterConfig {
            id: "mock".to_owned(),
            command: vec!["python3".to_owned(), script],
            env: Vec::new(),
            extra_env,
            cwd: None,
        }],
        Some(WebhookConfig {
            bind: "127.0.0.1:0".to_owned(),
            route_prefix: "/adapters".to_owned(),
            max_body_bytes: 1024,
            request_timeout_ms: 5_000,
        }),
        ingress.clone(),
        SupervisionPolicy {
            initial_backoff: Duration::from_millis(25),
            max_backoff: Duration::from_millis(100),
            shutdown_grace: Duration::from_secs(1),
        },
    )
    .unwrap();

    assert_eq!(supervisor.owner_of("mock.hook"), Some("mock"));
    assert_eq!(supervisor.owner_of("mock.reply"), Some("mock"));
    let addr = supervisor.webhook_addr().unwrap();

    // 1. Valid webhook -> schema passes -> ingested -> 202 response with header & path.
    let (status, body) = http_post(addr, "/adapters/mock/events?id=1", r#"{"hello":"world"}"#);
    assert_eq!(status, 202, "body: {body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["event_id"], "evt_1");
    assert_eq!(parsed["path"], "/events");
    assert_eq!(parsed["sig"], "sha256=abc");
    assert_eq!(ingress.events.lock().unwrap().len(), 1);

    // 2. Schema-invalid webhook payload -> host replies `error` -> adapter returns 400.
    let (status, body) = http_post(addr, "/adapters/mock/events?id=2", r#"{"wrong":1}"#);
    assert_eq!(status, 400, "body: {body}");
    assert!(body.contains("schema validation"), "{body}");
    assert_eq!(ingress.events.lock().unwrap().len(), 1);

    // 3. Unknown adapter route -> 404; oversized body -> 413.
    let (status, _) = http_post(addr, "/adapters/missing/events", r#"{}"#);
    assert_eq!(status, 404);
    let big = "x".repeat(2048);
    let (status, _) = http_post(addr, "/adapters/mock/events", &big);
    assert_eq!(status, 413);

    // 4. Successful egress delivery with heartbeat + secret + options + idempotency_key.
    let mut payload = Map::new();
    payload.insert("text".to_owned(), Value::String("shipped".to_owned()));
    let mut options = Map::new();
    options.insert("channel".to_owned(), Value::String("#ops".to_owned()));
    let result = supervisor
        .deliver(
            DeliveryRequest {
                effect_key: "eff_1".to_owned(),
                adapter_id: "mock".to_owned(),
                operation: "mock.reply".to_owned(),
                idempotency_key: "mock:evt_1".to_owned(),
                payload,
                options,
                semantics: DeliverySemantics::IdempotentWithKey,
            },
            || false,
        )
        .unwrap();
    assert_eq!(result["echo"], "shipped");
    assert_eq!(result["secret"], "top-secret");
    assert_eq!(result["channel"], "#ops");
    assert_eq!(result["key"], "mock:evt_1");

    // 5. Explicit adapter failure propagates error message.
    let mut fail_payload = Map::new();
    fail_payload.insert("fail".to_owned(), Value::Bool(true));
    let err = supervisor
        .deliver(
            DeliveryRequest {
                effect_key: "eff_2".to_owned(),
                adapter_id: "mock".to_owned(),
                operation: "mock.reply".to_owned(),
                idempotency_key: "mock:evt_2".to_owned(),
                payload: fail_payload,
                options: Map::new(),
                semantics: DeliverySemantics::IdempotentWithKey,
            },
            || false,
        )
        .unwrap_err();
    assert_eq!(err, "upstream rejected");

    // 6. Crash mid-delivery fails the in-flight call, then supervisor restarts
    //    the adapter automatically so the next delivery succeeds.
    let mut crash_payload = Map::new();
    crash_payload.insert("crash_once".to_owned(), Value::Bool(true));
    let crash_err = supervisor
        .deliver(
            DeliveryRequest {
                effect_key: "eff_3".to_owned(),
                adapter_id: "mock".to_owned(),
                operation: "mock.reply".to_owned(),
                idempotency_key: "mock:evt_3".to_owned(),
                payload: crash_payload,
                options: Map::new(),
                semantics: DeliverySemantics::IdempotentWithKey,
            },
            || false,
        )
        .unwrap_err();
    assert!(crash_err.contains("exited"), "{crash_err}");

    let mut recovered = None;
    for _ in 0..40 {
        let mut ok_payload = Map::new();
        ok_payload.insert("text".to_owned(), Value::String("after-restart".to_owned()));
        match supervisor.deliver(
            DeliveryRequest {
                effect_key: "eff_4".to_owned(),
                adapter_id: "mock".to_owned(),
                operation: "mock.reply".to_owned(),
                idempotency_key: "mock:evt_4".to_owned(),
                payload: ok_payload,
                options: Map::new(),
                semantics: DeliverySemantics::IdempotentWithKey,
            },
            || false,
        ) {
            Ok(res) => {
                recovered = Some(res);
                break;
            }
            Err(_) => thread::sleep(Duration::from_millis(25)),
        }
    }
    assert_eq!(
        recovered.expect("adapter restarts after crash")["echo"],
        "after-restart"
    );

    supervisor.shutdown();
}
