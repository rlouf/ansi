use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Debug)]
struct RecordedRequest {
    body: String,
}

struct FakeServer {
    endpoint: String,
    requests: Receiver<RecordedRequest>,
    thread: Option<JoinHandle<()>>,
}

impl FakeServer {
    fn new(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            for body in responses {
                let (mut stream, _address) = listener.accept().unwrap();
                sender
                    .send(read_request(&mut stream))
                    .expect("the test should retain its request receiver");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    fn finish(mut self, count: usize) -> Vec<RecordedRequest> {
        let requests = (0..count)
            .map(|_index| {
                self.requests
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the agent should send every request")
            })
            .collect();
        self.thread
            .take()
            .expect("the server thread should be present")
            .join()
            .expect("the server thread should finish");
        requests
    }
}

fn read_request(stream: &mut TcpStream) -> RecordedRequest {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = Vec::new();
    let (header_end, content_length) = loop {
        let mut chunk = [0_u8; 4_096];
        let count = stream.read(&mut chunk).unwrap();
        assert!(count > 0, "client disconnected before completing request");
        bytes.extend_from_slice(&chunk[..count]);
        let Some(header_end) = find_header_end(&bytes) else {
            continue;
        };
        let header = std::str::from_utf8(&bytes[..header_end]).unwrap();
        let content_length = header
            .split("\r\n")
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().unwrap())
            })
            .expect("request should include content-length");
        if bytes.len() >= header_end + 4 + content_length {
            break (header_end, content_length);
        }
    };
    let body =
        String::from_utf8(bytes[header_end + 4..header_end + 4 + content_length].to_vec()).unwrap();
    RecordedRequest { body }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ansi"))
}

fn assistant_text(content: &str) -> String {
    json!({
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    })
    .to_string()
}

fn tool_call(name: &str, arguments: &str) -> String {
    json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    })
    .to_string()
}

fn assistant_stream(content: &str) -> String {
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

#[test]
fn help_exposes_run_and_repl_commands() {
    let output = command().arg("--help").output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("run"));
    assert!(stdout.contains("repl"));
    assert!(!stdout.contains("--repo"));
    assert!(!stdout.contains("--policy"));
}

#[test]
fn repl_streams_a_model_response_and_accepts_quit() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Hello.")]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "repl",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello\n%quit\n")
        .unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("test-model · main"));
    assert!(stdout.contains("Hello."));
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][1]["content"], "hello");
}

#[test]
fn run_help_exposes_the_packaged_profiles() {
    let output = command().args(["run", "--help"]).output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("--profile <PROFILE>"));
    assert!(stdout.contains("--reasoning-effort <REASONING_EFFORT>"));
    assert!(stdout.contains("--constraints <CONSTRAINTS>"));
    for mode in ["unconstrained", "static", "dynamic"] {
        assert!(stdout.contains(mode));
    }
    for effort in ["none", "minimal", "low", "medium", "high", "xhigh"] {
        assert!(stdout.contains(effort));
    }
    assert!(stdout.contains("pi"));
    assert!(stdout.contains("claude-code"));
    assert!(stdout.contains("shell-command"));
    assert!(!stdout.contains("run-tests"));
    assert!(!stdout.contains("finish"));
}

#[test]
fn terminal_turn_defaults_to_the_exact_pi_tool_surface() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_text("Done.")]);
    let output = command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Inspect this repository.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Done.\n");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "turn 1: complete\n"
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "Inspect this repository.");
    assert!(
        body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains(root.path().to_str().unwrap())
    );
    let names = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["read", "bash", "edit", "write"]);
    assert_eq!(body["tool_choice"], "auto");
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn explicit_reasoning_effort_is_forwarded_to_the_api() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_text("Done.")]);
    let output = command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Inspect this repository.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--reasoning-effort",
            "high",
        ])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["reasoning_effort"], "high");
}

#[test]
fn unsupported_reasoning_effort_is_rejected_before_generation() {
    let output = command()
        .args([
            "run",
            "--task",
            "Inspect.",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
            "--reasoning-effort",
            "ultra",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("invalid value 'ultra'"));
    assert!(stderr.contains("xhigh"));
}

#[test]
fn second_request_contains_call_and_correlated_result() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("input.txt"), "alpha\nbeta\n").unwrap();
    let server = FakeServer::new(vec![
        tool_call("read", r#"{"path":"input.txt"}"#),
        assistant_text("Read completed."),
    ]);
    let output = command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Read input.txt.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "turn 1: 1 tool result (0 errors)\nturn 2: complete\n"
    );
    let requests = server.finish(2);
    let second: Value = serde_json::from_str(&requests[1].body).unwrap();
    let roles = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert_eq!(second["messages"][2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(second["messages"][3]["tool_call_id"], "call_1");
    assert!(
        second["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("alpha")
    );
}

#[test]
fn shell_command_profile_executes_command_text_without_exposing_read_or_search_tools() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("input.txt"), "alpha\nbeta\n").unwrap();
    let server = FakeServer::new(vec![
        assistant_text("cat input.txt"),
        assistant_text("Inspected."),
    ]);
    let output = command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Inspect input.txt.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--profile",
            "shell-command",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Inspected.\n");
    let requests = server.finish(2);
    let first: Value = serde_json::from_str(&requests[0].body).unwrap();
    let names = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Edit", "Write", "Bash"]);
    let second: Value = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(second["messages"][2]["content"], "cat input.txt");
    assert_eq!(
        second["messages"][2]["tool_calls"][0]["function"]["name"],
        "shell_command"
    );
    assert!(
        second["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("alpha")
    );
}

#[test]
fn tool_turn_respects_the_generation_limit() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
    let server = FakeServer::new(vec![tool_call(
        "Grep",
        r#"{"pattern":"package","path":"Cargo.toml"}"#,
    )]);
    let output = command()
        .current_dir(root.path())
        .args([
            "run",
            "--task",
            "Find the package declaration.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--profile",
            "claude-code",
            "--max-turns",
            "1",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "turn 1: 1 tool result (0 errors)\nturn limit reached after 1 turn\n"
    );
    server.finish(1);
}

#[test]
fn zero_turns_are_rejected_before_generation() {
    let output = command()
        .args([
            "run",
            "--task",
            "Inspect.",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
            "--max-turns",
            "0",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("invalid value '0'")
    );
}
