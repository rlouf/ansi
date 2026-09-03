//! Drives the `ansi` binary end to end against a scripted model server.
//!
//! Every test gets its own HOME, so the runtime database lands in a temporary
//! `.ansi` directory, and its own workspace with a `zeta.toml` that points the
//! default model profile at the fixture server.

use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

struct FakeServer {
    endpoint: String,
    requests: Receiver<Value>,
    thread: Option<JoinHandle<()>>,
}

impl FakeServer {
    fn new(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            for body in responses {
                let (mut stream, _address) = listener.accept().unwrap();
                sender
                    .send(read_request(&mut stream))
                    .expect("the test retains its request receiver");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

    fn finish(mut self, count: usize) -> Vec<Value> {
        let requests = (0..count)
            .map(|_index| {
                self.requests
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the agent sends every request")
            })
            .collect();
        self.thread
            .take()
            .expect("the server thread is present")
            .join()
            .expect("the server thread finishes");
        requests
    }
}

fn read_request(stream: &mut TcpStream) -> Value {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = Vec::new();
    loop {
        let mut chunk = [0_u8; 4_096];
        let count = stream.read(&mut chunk).unwrap();
        assert!(count > 0, "client disconnected before completing request");
        bytes.extend_from_slice(&chunk[..count]);
        let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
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
            .expect("request includes content-length");
        if bytes.len() >= header_end + 4 + content_length {
            return serde_json::from_slice(&bytes[header_end + 4..header_end + 4 + content_length])
                .unwrap();
        }
    }
}

/// A workspace with a model profile pointing at the fixture, and a HOME of its own.
struct Workspace {
    home: TempDir,
    root: TempDir,
}

impl Workspace {
    fn new(server: &FakeServer) -> Self {
        let workspace = Self {
            home: TempDir::new().unwrap(),
            root: TempDir::new().unwrap(),
        };
        workspace.point_model_at(&server.endpoint);
        workspace
    }

    fn without_model() -> Self {
        Self {
            home: TempDir::new().unwrap(),
            root: TempDir::new().unwrap(),
        }
    }

    fn point_model_at(&self, endpoint: &str) {
        fs::write(
            self.root.path().join("zeta.toml"),
            format!(
                "[[models]]\nname = \"scripted\"\nmodel = \"test-model\"\nurl = \"{endpoint}\"\ndefault = true\n"
            ),
        )
        .unwrap();
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ansi"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.home.path())
            .stdin(Stdio::null());
        command
    }
}

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ansi"))
}

fn assistant_stream(content: &str) -> String {
    let chunk = json!({
        "id": "chat-answer",
        "choices": [{
            "index": 0,
            "delta": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn tool_call_stream(id: &str, name: &str, arguments: Value) -> String {
    let arguments = serde_json::to_string(&arguments).unwrap();
    let chunk = json!({
        "id": "chat-tool",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn user_contents(request: &Value) -> Vec<String> {
    let mut contents = Vec::new();
    for message in request["messages"].as_array().unwrap() {
        if message["role"] != "user" {
            continue;
        }
        if let Some(content) = message["content"].as_str() {
            contents.push(content.to_owned());
        }
    }
    contents
}

fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

#[test]
fn help_exposes_one_session_surface() {
    let output = command().arg("--help").output().unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let stdout = stdout_of(&output);
    assert!(stdout.contains("completions"));
    assert!(!stdout.contains("  sessions"));
    assert!(!stdout.contains("  skills"));
    assert!(!stdout.contains("  store"));
    assert!(stdout.contains("--resume <SESSION>"));
    assert!(stdout.contains("--continue"));
    assert!(stdout.contains("--ephemeral"));
    assert!(stdout.contains("--max-steps"));
    assert!(stdout.contains("--agent <SLUG>"));
    assert!(stdout.contains("--instructions <PATH>"));
    assert!(stdout.contains("--jsonl"));
    assert!(stdout.contains("$HOME/.ansi/ansi.sqlite"));
    assert!(stdout.contains("Pass `-` to read the prompt from stdin"));
    assert!(stdout.contains("zeta.toml"));
}

#[test]
fn rendered_help_tree_is_complete_and_scoped() {
    for args in [&["--help"][..], &["completions", "--help"][..]] {
        let output = command().args(args).output().unwrap();
        assert!(output.status.success(), "args: {args:?}");
        assert!(stdout_of(&output).contains("Usage: ansi"), "args: {args:?}");
    }
    let long = stdout_of(&command().arg("--help").output().unwrap());
    assert!(long.contains("ansi [OPTIONS]\n       ansi [OPTIONS] 'PROMPT'"));
    assert!(long.contains("ansi <COMMAND> [OPTIONS]"));
    assert!(long.contains("Examples:\n  ansi\n"));
    for heading in ["Agent behavior:", "Sessions:", "Output:", "Environment:"] {
        assert!(long.contains(heading), "missing {heading}\n{long}");
    }
    let short = stdout_of(&command().arg("-h").output().unwrap());
    assert!(!short.contains("Examples:"));
    let completions = stdout_of(&command().args(["completions", "--help"]).output().unwrap());
    assert!(!completions.contains("--workspace"));
    assert!(completions.contains("source <(ansi completions bash)"));
}

#[test]
fn near_miss_commands_require_the_literal_prompt_escape() {
    let output = command()
        .arg("completons")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr_of(&output),
        "error: Did you mean `ansi completions`?\nTo send the text as a literal prompt, run `ansi -- completons`.\n"
    );
    let server = FakeServer::new(vec![assistant_stream("Literal answer.")]);
    let workspace = Workspace::new(&server);
    let output = workspace
        .command()
        .args(["--ephemeral", "--", "completons"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let requests = server.finish(1);
    assert!(user_contents(&requests[0])[0].contains("completons"));
}

#[test]
fn administrative_commands_reject_session_options() {
    let output = command()
        .args(["--max-steps", "3", "completions", "bash"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr_of(&output).contains("session options"));
}

#[test]
fn completion_subcommand_generates_a_script() {
    let output = command().args(["completions", "bash"]).output().unwrap();
    assert!(output.status.success());
    assert!(stdout_of(&output).contains("_ansi"));
}

#[test]
fn missing_workspace_is_reported_before_the_session_starts() {
    let output = command()
        .args(["--workspace", "/nope", "--ephemeral", "hello"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr_of(&output),
        "error: --workspace /nope does not exist\n"
    );
}

#[test]
fn empty_stdin_without_a_prompt_is_a_usage_error() {
    let workspace = Workspace::without_model();
    let output = workspace.command().arg("--ephemeral").output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr_of(&output),
        "error: no prompt given and stdin is empty\n"
    );
}

#[test]
fn ephemeral_conflicts_with_an_explicit_session_store() {
    let output = command()
        .args(["--ephemeral", "--session-store", "/tmp/x.sqlite", "hello"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn direct_invocation_runs_a_one_shot_prompt() {
    let server = FakeServer::new(vec![assistant_stream("Direct answer.")]);
    let workspace = Workspace::new(&server);
    let output = workspace
        .command()
        .args(["direct prompt", "--ephemeral"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout_of(&output),
        stderr_of(&output)
    );
    assert_eq!(stdout_of(&output), "Direct answer.\n");
    let requests = server.finish(1);
    assert_eq!(requests[0]["stream"], true);
    assert!(user_contents(&requests[0])[0].starts_with("direct prompt"));
}

#[test]
fn piped_stdin_is_one_prompt_and_only_the_answer_reaches_stdout() {
    let server = FakeServer::new(vec![assistant_stream("Hello.")]);
    let workspace = Workspace::new(&server);
    let mut child = workspace
        .command()
        .arg("--ephemeral")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello\n/history\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Hello.\n");
    let requests = server.finish(1);
    assert!(user_contents(&requests[0])[0].starts_with("hello\n/history\n"));
}

#[test]
fn positional_prompt_never_reads_stdin() {
    let server = FakeServer::new(vec![assistant_stream("Summary.")]);
    let workspace = Workspace::new(&server);
    let mut child = workspace
        .command()
        .args(["--ephemeral", "summarize this log"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"build failed\n").unwrap();
    let output = child.wait_with_output().unwrap();
    drop(stdin);
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Summary.\n");
    let requests = server.finish(1);
    assert!(user_contents(&requests[0])[0].starts_with("summarize this log"));
}

#[test]
fn dash_prompt_reads_stdin_as_the_prompt() {
    let server = FakeServer::new(vec![assistant_stream("Reviewed.")]);
    let workspace = Workspace::new(&server);
    let mut child = workspace
        .command()
        .args(["--ephemeral", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"review this diff\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Reviewed.\n");
    let requests = server.finish(1);
    assert!(user_contents(&requests[0])[0].starts_with("review this diff\n"));
}

#[test]
fn json_mode_emits_structured_events_for_tool_calls() {
    let server = FakeServer::new(vec![
        tool_call_stream("call_1", "read", json!({"path": "input.txt"})),
        tool_call_stream("call_2", "bash", json!({"command": "true"})),
        assistant_stream("Hello."),
    ]);
    let workspace = Workspace::new(&server);
    fs::write(workspace.path().join("input.txt"), "context").unwrap();
    let output = workspace
        .command()
        .args(["--ephemeral", "--jsonl", "read input.txt then run true"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let mut kinds = Vec::new();
    let mut finished = None;
    for line in stdout_of(&output).lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        assert_eq!(event["schema"], "ansi.runtime_event.v1");
        let event = event["event"].clone();
        let kind = event["kind"].as_str().unwrap().to_owned();
        if kind == "turn_finished" {
            finished = Some(event.clone());
        }
        kinds.push((kind, event));
    }
    assert_eq!(
        kinds[0].1,
        json!({"kind": "turn_started", "turn": 1, "input": "read input.txt then run true"})
    );
    assert!(kinds.iter().any(|(kind, event)| {
        kind == "action_started" && event["action"] == json!({"kind": "read", "path": "input.txt"})
    }));
    assert!(
        kinds
            .iter()
            .any(|(kind, event)| kind == "shell_command" && event["command"] == "true")
    );
    assert!(
        kinds
            .iter()
            .any(|(kind, event)| kind == "command_result" && event["outcome"] == "succeeded")
    );
    assert!(
        kinds
            .iter()
            .any(|(kind, event)| kind == "assistant_delta" && event["text"] == "Hello.")
    );
    let finished = finished.expect("the turn closes");
    assert_eq!(finished["outcome"], "succeeded");
    assert_eq!(finished["steps"], 3);
    server.finish(3);
}

#[test]
fn sessions_persist_in_home_and_continue_resumes_the_latest() {
    let server = FakeServer::new(vec![
        assistant_stream("Remembered."),
        assistant_stream("Still remembered."),
    ]);
    let workspace = Workspace::new(&server);
    let first = workspace
        .command()
        .arg("remember the word pelican")
        .output()
        .unwrap();
    assert!(first.status.success(), "stderr: {}", stderr_of(&first));
    assert!(workspace.home.path().join(".ansi/ansi.sqlite").exists());
    let second = workspace
        .command()
        .args(["--continue", "what was the word?"])
        .output()
        .unwrap();
    assert!(second.status.success(), "stderr: {}", stderr_of(&second));
    assert_eq!(stdout_of(&second), "Still remembered.\n");
    let requests = server.finish(2);
    let contents: Vec<String> = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str().map(str::to_owned))
        .collect();
    assert!(
        contents.iter().any(|content| content == "Remembered."),
        "{contents:?}"
    );
}

#[test]
fn continue_reports_when_the_workspace_has_no_sessions() {
    let workspace = Workspace::without_model();
    let output = workspace
        .command()
        .args(["--continue", "hello"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        stderr_of(&output)
    );
    assert!(stderr_of(&output).contains("no sessions exist"));
}

#[test]
fn resume_flag_rejects_an_unknown_session() {
    let workspace = Workspace::without_model();
    let output = workspace
        .command()
        .args(["--resume", "session-missing", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr_of(&output).contains("session-missing"),
        "{}",
        stderr_of(&output)
    );
}

#[test]
fn declared_agents_run_with_their_own_instructions() {
    let server = FakeServer::new(vec![assistant_stream("Mapped.")]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(
        workspace.path().join("agents/map.md"),
        "---\nname: Map\ndescription: Maps the workspace.\ntools: [read]\n---\nYou draw maps.\n",
    )
    .unwrap();
    let output = workspace
        .command()
        .args(["--ephemeral", "--agent", "map", "draw"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let requests = server.finish(1);
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("You draw maps."), "{system}");
    let tools: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(tools.contains(&"read"), "{tools:?}");
    assert!(!tools.contains(&"bash"), "{tools:?}");
}
