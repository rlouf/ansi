//! End-to-end integration tests for the unified Plugins + Events + HTTP/SSE
//! + Steer + Structured Output RFC.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ansi::host::runtime_services::RuntimePaths;
use ansi_dispatch::Dispatch;
use ansi_journal::EventFilter;
use ansi_ninep::Client;
use serde_json::{Value, json};
use tempfile::TempDir;

struct FakeModelServer {
    endpoint: String,
    requests: Arc<Mutex<Vec<Value>>>,
    _thread: thread::JoinHandle<()>,
}

impl FakeModelServer {
    fn start(replies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&requests);
        let thread = thread::spawn(move || {
            let mut replies = replies.into_iter();
            loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let (_head, body) = read_http_req(&mut stream);
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let is_verify_probe = parsed.get("max_tokens").and_then(Value::as_u64) == Some(16)
                    && parsed
                        .get("messages")
                        .and_then(Value::as_array)
                        .is_some_and(|msgs| {
                            msgs.len() == 1
                                && msgs[0].get("content").and_then(Value::as_str)
                                    == Some("Reply with ready.")
                        });
                let reply = if is_verify_probe {
                    assistant_sse("ready")
                } else {
                    reqs_clone.lock().unwrap().push(parsed);
                    match replies.next() {
                        Some(r) => r,
                        None => break,
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            endpoint: format!("http://{addr}/v1/chat/completions"),
            requests,
            _thread: thread,
        }
    }
}

fn assistant_sse(text: &str) -> String {
    let chunk = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": text},
            "finish_reason": null
        }]
    });
    let done = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }]
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

fn tool_call_sse(id: &str, command: &str) -> String {
    let args = json!({"command": command}).to_string();
    let chunk = json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {"name": "bash", "arguments": args}
                }]
            },
            "finish_reason": null
        }]
    });
    let done = json!({
        "id": "chatcmpl-tool",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }]
    });
    format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
}

fn read_http_req(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            return (String::from_utf8_lossy(&raw).into_owned(), Vec::new());
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let header = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let content_len = header
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    body.truncate(content_len);
    (header, body)
}

fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, resp_body) = response.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<u16>()
        .unwrap();
    (status, resp_body.to_owned())
}

fn pick_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct ServedEnv {
    home: TempDir,
    root: TempDir,
    database: PathBuf,
    http_addr: String,
    token: String,
    child: Option<Child>,
}

impl ServedEnv {
    fn new(model_url: &str) -> Self {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let database = home.path().join(".ansi/ansi.sqlite");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        let port = pick_free_port();
        let http_addr = format!("127.0.0.1:{port}");
        let token = "test-http-secret-token".to_owned();
        fs::write(
            root.path().join("ansi.toml"),
            format!(
                "[[models]]\nname = \"default\"\nmodel = \"test-model\"\nurl = \"{model_url}\"\ndefault = true\n\n[http]\nbind = \"{http_addr}\"\ntoken_env = \"TEST_ANSI_HTTP_TOKEN\"\n"
            ),
        )
        .unwrap();
        Self {
            home,
            root,
            database,
            http_addr,
            token,
            child: None,
        }
    }

    fn cmd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ansi"));
        command
            .current_dir(self.root.path())
            .arg("--session-store")
            .arg(&self.database)
            .env("HOME", self.home.path())
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            .env("TEST_ANSI_HTTP_TOKEN", &self.token)
            .env(
                "ANSI_SHELL_CONTROLLER",
                env!("CARGO_BIN_EXE_ansi-test-shell-controller"),
            )
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null());
        command
    }

    fn plugins_cmd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ansi"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.home.path())
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null());
        command
    }

    fn start_server(&mut self) {
        let child = self
            .cmd()
            .args(["runtime", "serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let started = Instant::now();
        while !self
            .cmd()
            .args(["runtime", "status"])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "ansi runtime serve timed out"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn socket(&self) -> PathBuf {
        RuntimePaths::for_database(&self.database)
            .unwrap()
            .socket()
            .to_path_buf()
    }
}

impl Drop for ServedEnv {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = self.cmd().args(["runtime", "stop"]).output();
            let _ = child.wait();
        }
    }
}

#[test]
fn http_events_sse_consumers_declarative_webhook_and_listener_proxy_work_end_to_end() {
    let mut env = ServedEnv::new("http://127.0.0.1:1/v1/chat/completions");

    // 1. Install a declarative webhook plugin from a single YAML file and connect its secret.
    let webhook_yaml = env.root.path().join("github.yaml");
    fs::write(
        &webhook_yaml,
        r#"name: github
version: 1
description: GitHub webhooks.
webhook:
  verify: {hmac_sha256: X-Hub-Signature-256, prefix: "sha256="}
  event: "github.{header:x-github-event}"
  idempotency: "{header:x-github-delivery}"
"#,
    )
    .unwrap();
    let install_out = env
        .plugins_cmd()
        .args([
            "plugins",
            "install",
            webhook_yaml.to_str().unwrap(),
            "--no-connect",
        ])
        .output()
        .unwrap();
    assert!(
        install_out.status.success(),
        "{}",
        String::from_utf8_lossy(&install_out.stderr)
    );
    let connect_out = env
        .plugins_cmd()
        .args(["plugins", "connect", "github", "--webhook-secret", "Jefe"])
        .output()
        .unwrap();
    assert!(
        connect_out.status.success(),
        "{}",
        String::from_utf8_lossy(&connect_out.stderr)
    );

    // 2. Install a listener.http=true plugin (tiny Python HTTP-over-Unix-socket responder).
    let listener_script = env.root.path().join("slack_listener.py");
    fs::write(
        &listener_script,
        r#"import json, os, socket, struct, sys
sock_path = os.environ["ANSI_HOOK_SOCKET"]
ninep_path = os.environ["ANSI_9P_SOCKET"]
has_http_env = ("ANSI_URL" in os.environ) or ("ANSI_TOKEN" in os.environ)

# Verify the listener can speak 9P2000.L directly over ANSI_9P_SOCKET.
def ninep_version(path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(path)
    ver = b"9P2000.L"
    body = struct.pack("<BHIH", 100, 0xFFFF, 65536, len(ver)) + ver
    s.sendall(struct.pack("<I", len(body) + 4) + body)
    hdr = s.recv(4)
    size = struct.unpack("<I", hdr)[0]
    resp = b""
    while len(resp) < size - 4:
        resp += s.recv(size - 4 - len(resp))
    s.close()
    mtype, _tag, _msize, vlen = struct.unpack_from("<BHIH", resp, 0)
    return mtype == 101 and resp[9:9+vlen] == b"9P2000.L"

ninep_ok = ninep_version(ninep_path)

if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
srv.listen(8)
while True:
    conn, _ = srv.accept()
    data = conn.recv(65536).decode("utf-8", errors="replace")
    head, body = data.split("\r\n\r\n", 1) if "\r\n\r\n" in data else (data, "{}")
    cl_count = sum(1 for line in head.split("\r\n")[1:] if line.lower().startswith("content-length:"))
    doc = json.loads(body) if body.strip() else {}
    reply = json.dumps({
        "challenge": doc.get("challenge", "none"),
        "content_length_headers": cl_count,
        "ninep_ok": ninep_ok,
        "has_http_env": has_http_env,
    }).encode("utf-8")
    conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(reply)).encode() + b"\r\nConnection: close\r\n\r\n" + reply)
    conn.close()
"#,
    )
    .unwrap();
    let slack_yaml = env.root.path().join("slack.yaml");
    fs::write(
        &slack_yaml,
        format!(
            "name: slack\nversion: 1\ndescription: Slack listener.\nlistener:\n  command: [\"python3\", {:?}]\n  http: true\n",
            listener_script.to_str().unwrap()
        ),
    )
    .unwrap();
    let install_slack = env
        .plugins_cmd()
        .args([
            "plugins",
            "install",
            slack_yaml.to_str().unwrap(),
            "--no-connect",
        ])
        .output()
        .unwrap();
    assert!(
        install_slack.status.success(),
        "{}",
        String::from_utf8_lossy(&install_slack.stderr)
    );

    env.start_server();

    let auth_header = format!("Bearer {}", env.token);

    // Unauthorized POST /events/* is rejected.
    let (status, _) = http_request(
        &env.http_addr,
        "POST",
        "/events/custom.ping",
        &[],
        r#"{"n":1}"#,
    );
    assert_eq!(status, 401);

    // Open SSE stream filtered by `types=custom.*` before publishing so we verify
    // both live wake delivery and server-side glob filtering.
    let sse_addr = env.http_addr.clone();
    let sse_auth = auth_header.clone();
    let sse_thread = thread::spawn(move || {
        let mut stream = TcpStream::connect(&sse_addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "GET /events/stream?after=0&types=custom.* HTTP/1.1\r\nHost: {sse_addr}\r\nAuthorization: {sse_auth}\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let mut lines = Vec::new();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 {
            lines.push(line.clone());
            if line.contains("\"custom.ping\"") {
                break;
            }
            line.clear();
        }
        lines.join("")
    });

    // Publish an unrelated event first; the `types=custom.*` SSE stream must not deliver it.
    let (other_status, _) = http_request(
        &env.http_addr,
        "POST",
        "/events/other.ignored",
        &[("Authorization", &auth_header)],
        r#"{"skip":true}"#,
    );
    assert_eq!(other_status, 201);

    // Authorized POST /events/custom.ping with Idempotency-Key succeeds and deduplicates.
    let (status1, body1) = http_request(
        &env.http_addr,
        "POST",
        "/events/custom.ping",
        &[
            ("Authorization", &auth_header),
            ("Idempotency-Key", "ping-1"),
        ],
        r#"{"n":1}"#,
    );
    assert_eq!(status1, 201, "{body1}");
    let doc1: Value = serde_json::from_str(&body1).unwrap();
    assert_eq!(doc1["inserted"], true);
    let cursor1 = doc1["cursor"].as_u64().unwrap();
    assert!(cursor1 >= 1);

    let (status2, body2) = http_request(
        &env.http_addr,
        "POST",
        "/events/custom.ping",
        &[
            ("Authorization", &auth_header),
            ("Idempotency-Key", "ping-1"),
        ],
        r#"{"n":1}"#,
    );
    assert_eq!(status2, 200, "{body2}");
    let doc2: Value = serde_json::from_str(&body2).unwrap();
    assert_eq!(doc2["inserted"], false);
    assert_eq!(doc2["event_id"], doc1["event_id"]);

    let sse_output = sse_thread.join().unwrap();
    assert!(sse_output.contains("event: custom.ping"), "{sse_output}");
    assert!(
        !sse_output.contains("other.ignored"),
        "SSE types=custom.* should filter out other.ignored: {sse_output}"
    );

    // Chunked Transfer-Encoding POST + SSE reconnect via `Last-Event-ID`.
    {
        let mut chunk_stream = TcpStream::connect(&env.http_addr).unwrap();
        chunk_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /events/custom.chunked HTTP/1.1\r\nHost: {}\r\nAuthorization: {auth_header}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n7\r\n{{\"ok\": \r\n5\r\ntrue}}\r\n0\r\n\r\n",
            env.http_addr
        );
        chunk_stream.write_all(req.as_bytes()).unwrap();
        chunk_stream.flush().unwrap();
        let mut resp = String::new();
        chunk_stream.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 201 "), "{resp}");

        let mut reconnect = TcpStream::connect(&env.http_addr).unwrap();
        reconnect
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let sse_req = format!(
            "GET /events/stream?types=custom.* HTTP/1.1\r\nHost: {}\r\nAuthorization: {auth_header}\r\nLast-Event-ID: {cursor1}\r\n\r\n",
            env.http_addr
        );
        reconnect.write_all(sse_req.as_bytes()).unwrap();
        let mut reader = BufReader::new(reconnect);
        let mut buf = String::new();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() > 0 {
            buf.push_str(&line);
            if line.contains("\"custom.chunked\"") {
                break;
            }
            line.clear();
        }
        assert!(buf.contains("event: custom.chunked"), "{buf}");
        assert!(
            !buf.contains("event: custom.ping"),
            "Last-Event-ID should skip earlier custom.ping: {buf}"
        );
    }

    // Consumer cursor round-trip via HTTP AND 9P.
    let (status, body) = http_request(
        &env.http_addr,
        "GET",
        "/consumers/slack/cursor",
        &[("Authorization", &auth_header)],
        "",
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["cursor"], 0);

    let (status, body) = http_request(
        &env.http_addr,
        "PUT",
        "/consumers/slack/cursor",
        &[("Authorization", &auth_header)],
        &format!("{{\"cursor\":{cursor1}}}"),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["cursor"],
        cursor1
    );

    let mut ninep = Client::attach(&env.socket(), "").unwrap();
    let cursor_bytes = ninep.read("consumers/slack/cursor").unwrap();
    let cursor_doc: Value = serde_json::from_slice(&cursor_bytes).unwrap();
    assert_eq!(cursor_doc["cursor"], cursor1);

    // Declarative GitHub webhook: bad HMAC -> 401; valid RFC 4231 HMAC -> 200 + dedup.
    let webhook_body = "what do ya want for nothing?";
    // Wait: our declarative webhook expects JSON body; compute HMAC for `{"action":"opened"}`?
    // Actually use Python's hmac module or verify bad sig fails first, then compute valid HMAC for JSON.
    let (bad_status, _) = http_request(
        &env.http_addr,
        "POST",
        "/hooks/github",
        &[
            ("X-GitHub-Event", "pull_request"),
            ("X-GitHub-Delivery", "deliv-1"),
            ("X-Hub-Signature-256", "sha256=0000"),
        ],
        r#"{"action":"opened"}"#,
    );
    assert_eq!(bad_status, 401);
    let _ = webhook_body;

    let payload_json = r#"{"action":"opened"}"#;
    let sig_hex = String::from_utf8(
        Command::new("python3")
            .args([
                "-c",
                "import hmac, hashlib, sys; print(hmac.new(b'Jefe', sys.argv[1].encode(), hashlib.sha256).hexdigest())",
                payload_json,
            ])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let sig_header = format!("sha256={sig_hex}");
    let (ok_status, ok_body) = http_request(
        &env.http_addr,
        "POST",
        "/hooks/github",
        &[
            ("X-GitHub-Event", "pull_request"),
            ("X-GitHub-Delivery", "deliv-1"),
            ("X-Hub-Signature-256", &sig_header),
        ],
        payload_json,
    );
    assert_eq!(ok_status, 200, "{ok_body}");
    let hook_doc: Value = serde_json::from_str(&ok_body).unwrap();
    assert_eq!(hook_doc["inserted"], true);

    // Duplicate delivery ID deduplicates.
    let (dup_status, dup_body) = http_request(
        &env.http_addr,
        "POST",
        "/hooks/github",
        &[
            ("X-GitHub-Event", "pull_request"),
            ("X-GitHub-Delivery", "deliv-1"),
            ("X-Hub-Signature-256", &sig_header),
        ],
        payload_json,
    );
    assert_eq!(dup_status, 200, "{dup_body}");
    assert_eq!(
        serde_json::from_str::<Value>(&dup_body).unwrap()["inserted"],
        false
    );

    // Listener HTTP reverse-proxy (/hooks/slack/events -> Slack url_verification challenge).
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut challenge_ok = false;
    while Instant::now() < deadline {
        let (st, resp) = http_request(
            &env.http_addr,
            "POST",
            "/hooks/slack/events",
            &[("Content-Type", "application/json")],
            r#"{"type":"url_verification","challenge":"xyz-999"}"#,
        );
        if st == 200 {
            let parsed: Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(parsed["challenge"], "xyz-999");
            assert_eq!(parsed["content_length_headers"], 1);
            assert_eq!(parsed["ninep_ok"], true);
            assert_eq!(parsed["has_http_env"], false);
            challenge_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        challenge_ok,
        "listener reverse-proxy did not answer in time"
    );
}

#[test]
fn structured_output_validates_retries_and_publishes_event_automatically() {
    let model = FakeModelServer::start(vec![
        // First response violates schema (plain text instead of JSON)
        assistant_sse("I think we should reply."),
        // Second response satisfies schema -> auto-publishes `slack.decision`
        assistant_sse(r#"{"action":"reply","text":"All checks passed."}"#),
    ]);
    let mut env = ServedEnv::new(&model.endpoint);
    fs::create_dir_all(env.root.path().join("agents")).unwrap();
    fs::write(
        env.root.path().join("agents/triage.md"),
        r#"---
subscribes:
  - event: slack.*
    where:
      sender.type: {not: bot}
      text: {contains: "tests"}
output:
  event: slack.decision
  schema:
    type: object
    properties:
      action:
        enum: [noop, reply]
      text:
        type: string
    required: [action]
    additionalProperties: false
---
Decide whether to reply to the incoming Slack message.
"#,
    )
    .unwrap();
    env.start_server();

    let auth_header = format!("Bearer {}", env.token);
    // Filtered out by `where: sender.type: {not: bot}` — must NOT invoke the model.
    let (bot_status, bot_body) = http_request(
        &env.http_addr,
        "POST",
        "/events/slack.message",
        &[("Authorization", &auth_header)],
        r#"{"sender":{"type":"bot"},"text":"Are tests green?"}"#,
    );
    assert_eq!(bot_status, 201, "{bot_body}");

    // Matches `slack.*` + `where:` — invokes triage agent.
    let (status, body) = http_request(
        &env.http_addr,
        "POST",
        "/events/slack.message",
        &[("Authorization", &auth_header)],
        r#"{"sender":{"type":"human"},"text":"Are tests green?"}"#,
    );
    assert_eq!(status, 201, "{body}");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut decision_payload = None;
    while Instant::now() < deadline {
        if let Ok(dispatch) = Dispatch::open_read_only(&env.database)
            && let Ok(events) = dispatch.list_events(&EventFilter {
                event_type: Some("slack.decision".to_owned()),
                ..EventFilter::default()
            })
            && let Some(event) = events.first()
        {
            decision_payload = Some(event.payload.clone());
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let payload = decision_payload.expect("triage agent should auto-publish slack.decision");
    assert_eq!(payload["action"], "reply");
    assert_eq!(payload["text"], "All checks passed.");

    // Verify the model was retried with schema feedback after its invalid first answer.
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second_req = serde_json::to_string(&requests[1]).unwrap();
    assert!(
        second_req.contains("JSON output schema"),
        "expected validation feedback in second model request: {second_req}"
    );
}

#[test]
fn send_steer_injects_message_mid_turn_before_next_model_step() {
    let marker = tempfile::tempdir().unwrap();
    let gate = marker.path().join("release");
    let wait_cmd = format!(
        "while [ ! -f '{}' ]; do sleep 0.05; done; echo UNLOCKED",
        gate.display()
    );
    let model = FakeModelServer::start(vec![
        tool_call_sse("call_wait", &wait_cmd),
        assistant_sse("Acknowledged steer and finished."),
        assistant_sse("Idle fallback turn finished."),
    ]);
    let mut env = ServedEnv::new(&model.endpoint);
    env.start_server();

    // Start a background session that blocks in its bash tool call until we send --steer.
    let spawn = env
        .cmd()
        .args(["spawn", "--name", "steerable", "start work"])
        .output()
        .unwrap();
    assert!(
        spawn.status.success(),
        "{}",
        String::from_utf8_lossy(&spawn.stderr)
    );

    // Wait until the first model request has arrived (turn is active and running the bash tool).
    let deadline = Instant::now() + Duration::from_secs(10);
    while model.requests.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "first model call never arrived");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(150));

    // Send a mid-turn steer message via `ansi send --steer`, then unlock the bash command.
    let steer = env
        .cmd()
        .args(["send", "steerable", "--steer", "USE_SQLITE_INSTEAD"])
        .output()
        .unwrap();
    assert!(
        steer.status.success(),
        "{}",
        String::from_utf8_lossy(&steer.stderr)
    );
    fs::write(&gate, "go\n").unwrap();

    // Wait for the turn to complete.
    let wait = env.cmd().args(["wait", "steerable"]).output().unwrap();
    assert!(
        wait.status.success(),
        "{}",
        String::from_utf8_lossy(&wait.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&wait.stdout).trim(),
        "Acknowledged steer and finished."
    );

    // Verify step 2's prompt received the steered message mid-turn.
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let second_req = serde_json::to_string(&requests[1]).unwrap();
        assert!(
            second_req.contains("USE_SQLITE_INSTEAD"),
            "second model step should see mid-turn steer: {second_req}"
        );
    }

    // Sending `--steer` while the session is idle falls back to queuing a new turn.
    let idle_steer = env
        .cmd()
        .args(["send", "steerable", "--steer", "FOLLOWUP_WHEN_IDLE"])
        .output()
        .unwrap();
    assert!(
        idle_steer.status.success(),
        "{}",
        String::from_utf8_lossy(&idle_steer.stderr)
    );
    let wait2 = env.cmd().args(["wait", "steerable"]).output().unwrap();
    assert!(
        wait2.status.success(),
        "{}",
        String::from_utf8_lossy(&wait2.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&wait2.stdout).trim(),
        "Idle fallback turn finished."
    );
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        serde_json::to_string(&requests[2])
            .unwrap()
            .contains("FOLLOWUP_WHEN_IDLE")
    );
}
