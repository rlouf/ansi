//! Exercises `ansi acp` end to end over stdio JSON-RPC 2.0 against a scripted
//! model server and the host-side test shell controller.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

mod support;
use support::{scripted_model, sse_frames};

struct AcpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl AcpClient {
    fn spawn(home: &std::path::Path, workspace: &std::path::Path, standalone: bool) -> Self {
        let cli = std::path::Path::new(env!("CARGO_BIN_EXE_ansi"));
        let mut command = if standalone {
            Command::new(cli.with_file_name("ansi-acp"))
        } else {
            Command::new(cli)
        };
        command.arg("-C").arg(workspace);
        if !standalone {
            command.arg("acp");
        }
        let mut child = command
            .env("HOME", home)
            .env("ZDOTDIR", home)
            .env(
                "ANSI_SHELL_CONTROLLER",
                env!("CARGO_BIN_EXE_ansi-test-shell-controller"),
            )
            .env_remove("ANSI_SESSION")
            .arg("--ephemeral")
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
    exercise_lifecycle(false);
}

#[test]
fn standalone_acp_streams_tools_and_replays_history() {
    exercise_lifecycle(true);
}

fn exercise_lifecycle(standalone: bool) {
    let (endpoint, model) = scripted_model(
        vec![
            sse_frames(&[
                json!({"choices":[{"index":0,"delta":{"reasoning_content":"Inspecting directory."}}]}),
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"printf hello-acp\"}"}}]},"finish_reason":"tool_calls"}]}),
            ]),
            sse_frames(&[
                json!({"choices":[{"index":0,"delta":{"content":"Output was "}}]}),
                json!({"choices":[{"index":0,"delta":{"content":"hello-acp."},"finish_reason":"stop"}]}),
            ]),
        ],
        Duration::ZERO,
    );

    let home = TempDir::new().expect("home tempdir");
    let root = TempDir::new().expect("workspace tempdir");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).expect("create workspace");
    fs::write(
        workspace.join("ansi.toml"),
        format!(
            "[[models]]\nname = \"default\"\nmodel = \"mock\"\nurl = \"{endpoint}\"\ndefault = true\n"
        ),
    )
    .expect("write ansi.toml");

    let mut client = AcpClient::spawn(home.path(), &workspace, standalone);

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
    model.join().expect("mock model thread finished");
}
