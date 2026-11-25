//! Exercises `ansi acp` end to end over stdio JSON-RPC 2.0 against a scripted
//! model server and the host-side test shell controller.

use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

struct ScriptedModel {
    endpoint: String,
    thread: Option<JoinHandle<()>>,
}

impl ScriptedModel {
    fn start(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model");
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().expect("model addr")
        );
        let thread = thread::spawn(move || {
            for body in responses {
                let (mut stream, _addr) = listener.accept().expect("accept model request");
                let _request = read_http_request(&mut stream);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).expect("write sse");
            }
        });
        Self {
            endpoint,
            thread: Some(thread),
        }
    }

    fn join(mut self) {
        if let Some(handle) = self.thread.take() {
            handle.join().expect("mock model thread finished");
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set timeout");
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0_u8; 4_096];
        let count = stream.read(&mut chunk).expect("read http");
        assert!(count > 0, "unexpected EOF reading model request");
        bytes.extend_from_slice(&chunk[..count]);
        let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let header = std::str::from_utf8(&bytes[..header_end]).expect("utf8 header");
        let content_length = header
            .split("\r\n")
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().expect("content length"))
            })
            .unwrap_or(0);
        let body_start = header_end + 4;
        if bytes.len() >= body_start + content_length {
            return serde_json::from_slice(&bytes[body_start..body_start + content_length])
                .expect("json request body");
        }
    }
}

fn sse_frames(frames: &[Value]) -> String {
    let mut body = String::new();
    for frame in frames {
        body.push_str("data: ");
        body.push_str(&frame.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

struct AcpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl AcpClient {
    fn spawn(home: &std::path::Path, workspace: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ansi"))
            .env("HOME", home)
            .env("ZDOTDIR", home)
            .env(
                "ANSI_SHELL_CONTROLLER",
                env!("CARGO_BIN_EXE_ansi-test-shell-controller"),
            )
            .env_remove("ANSI_SESSION")
            .arg("-C")
            .arg(workspace)
            .args(["acp", "--ephemeral"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn ansi acp");
        let stdin = child.stdin.take().expect("acp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("acp stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{value}").expect("write jsonrpc");
        stdin.flush().expect("flush jsonrpc");
    }

    /// Reads messages until the response with `id` arrives, collecting any
    /// interleaved notifications along the way.
    fn request(&mut self, id: u64, method: &str, params: Value) -> (Value, Vec<Value>) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let mut notifications = Vec::new();
        loop {
            let mut line = String::new();
            let count = self.stdout.read_line(&mut line).expect("read jsonrpc line");
            assert!(count > 0, "ansi acp exited before replying to id={id}");
            let message: Value = serde_json::from_str(line.trim()).expect("valid jsonrpc");
            if message.get("id") == Some(&json!(id)) {
                return (message, notifications);
            }
            notifications.push(message);
        }
    }

    fn finish(mut self) {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait ansi acp");
        assert!(status.success(), "ansi acp exited with {status}");
    }
}

#[test]
fn acp_lifecycle_streams_thoughts_tools_and_replays_history() {
    let model = ScriptedModel::start(vec![
        sse_frames(&[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"Inspecting directory."}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"printf hello-acp\"}"}}]},"finish_reason":"tool_calls"}]}),
        ]),
        sse_frames(&[
            json!({"choices":[{"index":0,"delta":{"content":"Output was "}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"hello-acp."},"finish_reason":"stop"}]}),
        ]),
    ]);

    let home = TempDir::new().expect("home tempdir");
    let root = TempDir::new().expect("workspace tempdir");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).expect("create workspace");
    fs::write(
        workspace.join("ansi.toml"),
        format!(
            "[[models]]\nname = \"default\"\nmodel = \"mock\"\nurl = \"{}\"\ndefault = true\n",
            model.endpoint
        ),
    )
    .expect("write ansi.toml");

    let mut client = AcpClient::spawn(home.path(), &workspace);

    // 1. initialize
    let (init, _) = client.request(
        1,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientInfo": {"name": "test-client", "version": "0.1.0"},
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
    assert_eq!(init["result"]["agentInfo"]["name"], "ansi");

    // 2. session/new
    let (created, _) = client.request(
        2,
        "session/new",
        json!({ "cwd": workspace.to_str().expect("utf8 workspace") }),
    );
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_owned();
    assert!(!session_id.is_empty());

    // 3. session/prompt with streaming thoughts, tool call, and text chunks
    let (prompt_reply, updates) = client.request(
        3,
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": "Run hello-acp"}],
        }),
    );
    assert_eq!(prompt_reply["result"]["stopReason"], "end_turn");

    let kinds: Vec<&str> = updates
        .iter()
        .filter_map(|n| n["params"]["update"]["sessionUpdate"].as_str())
        .collect();
    assert!(
        kinds.contains(&"agent_thought_chunk"),
        "expected thought chunk in {kinds:?}"
    );
    assert!(
        kinds.contains(&"tool_call"),
        "expected tool_call in {kinds:?}"
    );
    assert!(
        kinds.contains(&"tool_call_update"),
        "expected tool_call_update in {kinds:?}"
    );
    let answer: String = updates
        .iter()
        .filter(|n| n["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|n| n["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(answer, "Output was hello-acp.");

    // 4. session/list finds the session
    let (listed, _) = client.request(
        4,
        "session/list",
        json!({ "cwd": workspace.to_str().expect("utf8 workspace") }),
    );
    let sessions = listed["result"]["sessions"]
        .as_array()
        .expect("sessions array");
    assert!(
        sessions
            .iter()
            .any(|entry| entry["sessionId"] == session_id),
        "expected {session_id} in {sessions:?}"
    );

    // 5. session/load replays durable history before returning {}
    let (loaded, replay) = client.request(
        5,
        "session/load",
        json!({
            "sessionId": session_id,
            "cwd": workspace.to_str().expect("utf8 workspace"),
        }),
    );
    assert!(loaded["result"].is_object());
    let replay_kinds: Vec<&str> = replay
        .iter()
        .filter_map(|n| n["params"]["update"]["sessionUpdate"].as_str())
        .collect();
    assert!(
        replay_kinds.contains(&"user_message_chunk"),
        "expected user_message_chunk in {replay_kinds:?}"
    );
    assert!(
        replay_kinds.contains(&"tool_call"),
        "expected tool_call in {replay_kinds:?}"
    );
    assert!(
        replay_kinds.contains(&"agent_message_chunk"),
        "expected agent_message_chunk in {replay_kinds:?}"
    );

    // 6. Unknown method returns JSON-RPC Method Not Found (-32601)
    let (unknown, _) = client.request(6, "ansi/nonexistent", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);

    client.finish();
    model.join();
}
