use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt as _;

use rusqlite::Connection;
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
        Self::delayed(responses, Duration::ZERO)
    }

    fn delayed(responses: Vec<String>, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            for body in responses {
                let (mut stream, _address) = listener.accept().unwrap();
                sender
                    .send(read_request(&mut stream))
                    .expect("the test should retain its request receiver");
                thread::sleep(delay);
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

    fn wait_for_request(&self) -> RecordedRequest {
        self.requests
            .recv_timeout(Duration::from_secs(5))
            .expect("the agent should send its request")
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

fn write_cli_skill(root: &Path, name: &str, description: &str) {
    let directory = root.join(name);
    fs::create_dir_all(directory.join("references")).unwrap();
    fs::write(
        directory.join("SKILL.md"),
        format!(
            "---\nname: {name}\ndescription: {description}\nlicense: MIT\n---\nFollow this skill.\n"
        ),
    )
    .unwrap();
    fs::write(directory.join("references/guide.md"), "Guide\n").unwrap();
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

fn streamed_assistant(fragments: &[&str]) -> String {
    let mut stream = String::new();
    for (index, fragment) in fragments.iter().enumerate() {
        let finish_reason = if index + 1 == fragments.len() {
            Value::from("stop")
        } else {
            Value::Null
        };
        let chunk = json!({
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": fragment},
                "finish_reason": finish_reason
            }]
        });
        stream.push_str(&format!("data: {chunk}\n\n"));
    }
    stream.push_str("data: [DONE]\n\n");
    stream
}

fn tool_call_stream(content: &str, name: &str, arguments: &str) -> String {
    tool_call_stream_with_id("call_1", content, name, arguments)
}

fn tool_call_stream_with_id(id: &str, content: &str, name: &str, arguments: &str) -> String {
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "content": content,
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

fn codex_stream(content: &str) -> String {
    let item = json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": content}],
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "delta": content,
    });
    let completed = json!({
        "type": "response.completed",
        "response": {"output": [item]}
    });
    format!("data: {delta}\n\ndata: {completed}\n\ndata: [DONE]\n\n")
}

#[test]
fn help_exposes_one_session_surface() {
    let output = command().arg("--help").output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("  run"));
    assert!(!stdout.contains("  repl"));
    assert!(stdout.contains("completions"));
    assert!(stdout.contains("sessions"));
    assert!(stdout.contains("skills"));
    assert!(stdout.contains("store"));
    assert!(stdout.contains("--ephemeral"));
    assert!(stdout.contains("--resume <SESSION>"));
    assert!(stdout.contains("--choose-session"));
    assert!(stdout.contains("--continue"));
    assert!(stdout.contains("--name <NAME>"));
    assert!(stdout.contains("--max-steps"));
    assert!(stdout.contains("--trim-historical-tool-results-over <CHARS>"));
    assert!(stdout.contains("--max-prompt-tokens <TOKENS>"));
    assert!(stdout.contains("--no-environment-discovery"));
    assert!(stdout.contains("--skills <SELECTOR>"));
    assert!(stdout.contains("--skill-dir <PATH>"));
    assert!(stdout.contains("$HOME/.ansi/sessions.sqlite"));
    assert!(stdout.contains("PARALLEL_API_KEY"));
    assert!(stdout.contains("XDG_STATE_HOME"));
    assert!(stdout.contains("Pass `-` to read the prompt from stdin"));
    assert!(!stdout.contains("--max-turns"));
    assert!(!stdout.contains("--repo"));
    assert!(!stdout.contains("--policy"));
}

#[test]
fn rendered_help_tree_is_complete_and_scoped() {
    let help_cases: &[&[&str]] = &[
        &["--help"],
        &["completions", "--help"],
        &["sessions", "--help"],
        &["sessions", "list", "--help"],
        &["sessions", "show", "--help"],
        &["sessions", "rename", "--help"],
        &["sessions", "delete", "--help"],
        &["skills", "--help"],
        &["skills", "list", "--help"],
        &["skills", "show", "--help"],
        &["skills", "validate", "--help"],
        &["store", "--help"],
        &["store", "verify", "--help"],
        &["store", "rebuild", "--help"],
    ];
    for args in help_cases {
        let output = command().args(*args).output().unwrap();
        assert!(
            output.status.success(),
            "args: {args:?}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Usage: ansi"), "args: {args:?}\n{stdout}");
    }

    let long = command().arg("--help").output().unwrap();
    let long = String::from_utf8(long.stdout).unwrap();
    assert!(long.contains("ansi [OPTIONS]\n       ansi [OPTIONS] 'PROMPT'"));
    assert!(long.contains("ansi <COMMAND> [OPTIONS]"));
    assert!(!long.contains("[PROMPT] [COMMAND]"));
    assert!(long.contains("Examples:\n  ansi\n"));
    assert!(long.contains("Model selection:"));
    assert!(long.contains("Agent behavior:"));
    assert!(long.contains("Environment and integrations:"));
    assert!(long.contains("Skills:"));
    assert!(long.contains("Sessions:"));
    assert!(long.contains("Output:"));

    let short = command().arg("-h").output().unwrap();
    let short = String::from_utf8(short.stdout).unwrap();
    assert!(!short.contains("Examples:"));

    let completions = command().args(["completions", "--help"]).output().unwrap();
    let completions = String::from_utf8(completions.stdout).unwrap();
    assert!(!completions.contains("--workspace"));
    assert!(!completions.contains("--session-store"));
    assert!(completions.contains("source <(ansi completions bash)"));

    let skills = command().args(["skills", "--help"]).output().unwrap();
    let skills = String::from_utf8(skills.stdout).unwrap();
    assert!(skills.contains("Discovery order:"));
    assert!(skills.contains("$skill-name"));
    assert!(!skills.contains("--session-store"));

    let store = command().args(["store", "--help"]).output().unwrap();
    let store = String::from_utf8(store.stdout).unwrap();
    assert!(store.contains("Verification is read-only"));
    assert!(!store.contains("--workspace"));

    let show = command()
        .args(["sessions", "show", "--help"])
        .output()
        .unwrap();
    let show = String::from_utf8(show.stdout).unwrap();
    for description in [
        "Show one numbered submitted turn",
        "Select the most recent submitted turn",
        "Show captured shell-command output",
        "Show the last prepared model request",
        "List recorded events",
        "strictly after this event number",
        "Limit the number of returned events",
    ] {
        assert!(
            show.contains(description),
            "missing {description:?}\n{show}"
        );
    }
}

#[test]
fn near_miss_commands_require_the_literal_prompt_escape() {
    let output = command()
        .arg("skils")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "error: Did you mean `ansi skills`?\nTo send the text as a literal prompt, run `ansi -- skils`.\n"
    );

    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Literal typo answer.")]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--",
            "skils",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "skils");
}

#[test]
fn command_names_can_be_literal_prompts_and_admin_commands_reject_run_options() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Literal answer.")]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--",
            "sessions",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "sessions");

    let output = command()
        .args(["--model", "ignored", "sessions"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("interpreter options")
    );

    for option in ["--trim-historical-tool-results-over", "--max-prompt-tokens"] {
        let output = command()
            .args([option, "128", "sessions"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "option: {option}");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("interpreter options"),
            "option: {option}"
        );
    }
}

#[test]
fn skills_command_lists_and_shows_the_effective_catalog() {
    let workspace = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let skills = workspace.path().join(".ansi/skills");
    write_cli_skill(&skills, "review", "Review code carefully");

    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .arg("skills")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let help = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(help.contains("Usage: ansi skills"));
    assert!(help.contains("list"));
    assert!(help.contains("show"));
    assert!(help.contains("validate"));

    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["skills", "list"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("$review [project] Review code carefully"));
    assert!(stdout.contains(".ansi/skills/review/SKILL.md"));

    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["skills", "show", "review"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("name: review"));
    assert!(stdout.contains("license: MIT"));
    assert!(stdout.contains("digest: skill:"));
    assert!(stdout.contains("references/guide.md"));
    assert!(!stdout.contains("Follow this skill."));
}

#[test]
fn skills_command_honors_selection_roots_and_json_output() {
    let workspace = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let external = TempDir::new().unwrap();
    write_cli_skill(external.path(), "review", "External review");

    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["skills", "list"])
        .arg("--skill-dir")
        .arg(external.path())
        .args(["--skills", "only:review", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["effective"][0]["name"], "review");
    assert_eq!(catalog["effective"][0]["scope"], "explicit");

    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["skills", "list", "--skills", "none"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "no selected skills\n"
    );
}

#[test]
fn skills_validate_accepts_valid_packages_and_rejects_invalid_manifests() {
    let workspace = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let packages = workspace.path().join("packages");
    write_cli_skill(&packages, "review", "Review code carefully");
    let valid = packages.join("review");

    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["skills", "validate"])
        .arg(&valid)
        .arg("--json")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["valid"], true);
    assert_eq!(report["skill"]["name"], "review");

    let invalid = packages.join("invalid");
    fs::create_dir_all(&invalid).unwrap();
    fs::write(
        invalid.join("SKILL.md"),
        "---\nname: invalid\n---\nMissing a description.\n",
    )
    .unwrap();
    let output = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["skills", "validate"])
        .arg(&invalid)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("invalid skill"));
    assert!(stdout.contains("error [required_field]"));
}

#[test]
fn store_prune_reports_what_it_removed_and_leaves_a_verifiable_store() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let store = home.path().join("sessions.sqlite");
    let server = FakeServer::new(vec![assistant_stream("answer")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .arg("prune test")
        .arg("--session-store")
        .arg(&store)
        .args(["--base-url", server.endpoint(), "--model", "test-model"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let output = command()
        .current_dir(root.path())
        .args(["store", "--json", "--session-store"])
        .arg(&store)
        .arg("prune")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema"], "ansi.store_prune.v1");
    assert_eq!(report["workspaces"], 1);
    assert!(report["index_entries"].is_u64(), "{report}");
    assert!(report["objects"].is_u64(), "{report}");
    assert!(report["derivations"].is_u64(), "{report}");

    let output = command()
        .current_dir(root.path())
        .args(["store", "--session-store"])
        .arg(&store)
        .arg("prune")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("pruned 0 objects and 0 derivations"),
        "{stdout}"
    );

    let output = command()
        .current_dir(root.path())
        .args(["store", "--session-store"])
        .arg(&store)
        .arg("verify")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn store_verify_detects_and_rebuild_repairs_event_indexes() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let store = home.path().join("sessions.sqlite");
    let server = FakeServer::new(vec![assistant_stream("answer")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .arg("store test")
        .arg("--session-store")
        .arg(&store)
        .args(["--base-url", server.endpoint(), "--model", "test-model"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let output = command()
        .current_dir(root.path())
        .args(["store", "--json", "--session-store"])
        .arg(&store)
        .arg("verify")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schema"], "ansi.store_verification.v1");
    assert_eq!(report["workspaces"], 1);
    assert_eq!(report["sessions"], 1);

    let connection = Connection::open(&store).unwrap();
    connection
        .execute("DELETE FROM object_indexes", [])
        .unwrap();
    drop(connection);
    let output = command()
        .current_dir(root.path())
        .args(["store", "--session-store"])
        .arg(&store)
        .arg("verify")
        .output()
        .unwrap();
    assert!(!output.status.success());

    let output = command()
        .current_dir(root.path())
        .args(["store", "--session-store"])
        .arg(&store)
        .arg("rebuild")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = command()
        .current_dir(root.path())
        .args(["store", "--session-store"])
        .arg(&store)
        .arg("verify")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_second_process_cannot_write_the_same_session_while_a_model_call_is_in_flight() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let store = home.path().join("sessions.sqlite");
    let initial = FakeServer::new(vec![assistant_stream("seeded")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .arg("seed")
        .arg("--session-store")
        .arg(&store)
        .args(["--base-url", initial.endpoint(), "--model", "test-model"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    initial.finish(1);

    let blocked = FakeServer::delayed(vec![assistant_stream("finished")], Duration::from_secs(2));
    let writer = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .arg("hold the writer")
        .arg("--continue")
        .arg("--session-store")
        .arg(&store)
        .args(["--base-url", blocked.endpoint(), "--model", "test-model"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _request = blocked.wait_for_request();

    let contender = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .arg("contend")
        .arg("--continue")
        .arg("--session-store")
        .arg(&store)
        .args([
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!contender.status.success());
    let stderr = String::from_utf8_lossy(&contender.stderr);
    assert!(
        stderr.contains("already in use by another writer"),
        "{stderr}"
    );

    let output = writer.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    blocked.finish(0);
}

#[test]
fn default_starts_fresh_and_resume_flag_restores_the_requested_session() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("First answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "first prompt",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let store = home.path().join(".ansi/sessions.sqlite");
    assert!(store.is_file());
    let connection = Connection::open(&store).unwrap();
    let session = connection
        .query_row(
            "SELECT name FROM refs WHERE name LIKE 'session/%/session-%'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let Some((_prefix, session)) = session.rsplit_once('/') else {
        panic!("the stored session ref should contain its session id");
    };
    let session = session.to_owned();
    drop(connection);

    let server = FakeServer::new(vec![assistant_stream("Second answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "second prompt",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(body["messages"][1]["content"], "second prompt");

    let server = FakeServer::new(vec![assistant_stream("Resumed answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "resumed prompt",
            "--resume",
            &session,
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "first prompt");
    assert_eq!(body["messages"][2]["content"], "First answer.");
    assert_eq!(body["messages"][3]["content"], "resumed prompt");

    let other_root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Other answer.")]);
    let output = command()
        .current_dir(other_root.path())
        .env("HOME", home.path())
        .args([
            "other workspace prompt",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
    assert_eq!(body["messages"][1]["content"], "other workspace prompt");
}

#[test]
fn named_sessions_can_be_listed_renamed_resumed_and_continued() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("First answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "first named prompt",
            "--name",
            "alpha",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args(["sessions", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let sessions: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sessions["schema"], "ansi.session_catalog.v1");
    assert_eq!(
        sessions["workspace_root"],
        root.path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    let sessions = sessions["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["name"], "alpha");
    assert_eq!(sessions[0]["preview"], "first named prompt");
    let session = sessions[0]["id"].as_str().unwrap().to_owned();

    let output = command().args(["--resume"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));

    let server = FakeServer::new(vec![assistant_stream("Other answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "other prompt",
            "--name",
            "gamma",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let server = FakeServer::new(vec![assistant_stream("Second answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "second prompt",
            "--resume",
            "alpha",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "first named prompt");
    assert_eq!(body["messages"][3]["content"], "second prompt");

    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args(["sessions", "rename", "alpha", "beta"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout).unwrap().contains("beta"));

    let server = FakeServer::new(vec![assistant_stream("Continued answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "continued prompt",
            "--continue",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "first named prompt");
    assert_eq!(body["messages"][3]["content"], "second prompt");
    assert_eq!(body["messages"][5]["content"], "continued prompt");

    let short = session.strip_prefix("session-").unwrap();
    let short = &short[..6];
    let server = FakeServer::new(vec![assistant_stream("Short answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "short prompt",
            "--resume",
            short,
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "duplicate prompt",
            "--name",
            "BETA",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("session name BETA is already used")
    );
}

#[test]
fn sessions_cli_inspects_renames_and_deletes_without_running_a_model() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let caller = TempDir::new().unwrap();
    let server = FakeServer::new(vec![streamed_assistant(&["Stored ", "answer."])]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "stored prompt",
            "--name",
            "inspect-me",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "list", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(catalog["schema"], "ansi.session_catalog.v1");
    assert_eq!(catalog["sessions"][0]["snapshot_state"], "settled");
    assert_eq!(catalog["sessions"][0]["checkpoint_count"], 0);
    let session = catalog["sessions"][0]["id"].as_str().unwrap().to_owned();

    let store = home.path().join(".ansi/sessions.sqlite");
    let before = fs::read(&store).unwrap();
    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("--workspace")
        .arg(root.path())
        .args(["sessions", "show", "inspect-me", "--turn", "1", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inspection: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(inspection["schema"], "ansi.session_inspection.v3");
    assert_eq!(inspection["session"]["id"], session);
    assert_eq!(inspection["view"]["kind"], "turn");
    assert_eq!(inspection["view"]["data"]["turn"], 1);
    assert_eq!(inspection["view"]["data"]["input"], "stored prompt");
    assert_eq!(
        inspection["view"]["data"]["output"],
        json!([{"AssistantDelta": "Stored "}, {"AssistantDelta": "answer."}]),
        "{inspection}"
    );
    assert_eq!(fs::read(&store).unwrap(), before);

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "show", "inspect-me", "--last"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let replay = String::from_utf8(output.stdout).unwrap();
    assert!(
        replay.contains("1 │ stored prompt\nStored answer.\n"),
        "{replay}"
    );

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "show", "inspect-me", "--last", "--request"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let request = String::from_utf8(output.stdout).unwrap();
    assert!(request.contains("exact provider payload:\n"), "{request}");
    assert!(!request.contains("tool definitions:"), "{request}");
    assert!(
        request.contains("action domain:\n{\n  \"workspace_revision\""),
        "{request}"
    );
    assert!(!request.contains("FileRef {"), "{request}");

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "show", "inspect-me", "--request", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let request: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(request["view"]["kind"], "request");
    assert_eq!(
        request["view"]["data"]["request"]["metadata"]["model"],
        "test-model"
    );

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "rename", "inspect-me", "inspect-me"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("session ") && stdout.contains(" is already named inspect-me\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("renamed"));

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args([
            "sessions",
            "show",
            "inspect-me",
            "--events",
            "--limit",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let events: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(events["view"]["kind"], "events");
    assert_eq!(
        events["view"]["data"]["events"].as_array().unwrap().len(),
        1
    );

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "rename", "inspect-me", "renamed", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let rename: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rename["schema"], "ansi.session_rename.v1");
    assert_eq!(rename["old_name"], "inspect-me");
    assert_eq!(rename["name"], "renamed");

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "delete", "renamed"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "delete", "renamed", "--yes", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let deletion: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(deletion["schema"], "ansi.session_deletion.v1");
    assert_eq!(deletion["objects_deleted"], 0);

    let output = command()
        .current_dir(caller.path())
        .env("HOME", home.path())
        .arg("-C")
        .arg(root.path())
        .args(["sessions", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let catalog: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(catalog["sessions"].as_array().unwrap().is_empty());
}

#[test]
fn continue_reports_when_workspace_has_no_sessions() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args(["--continue", "hello"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("no stored sessions exist"),
        "stderr: {stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn terminal_empty_states_offer_guidance_without_changing_json() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let store = home.path().join("sessions.sqlite");
    let binary = shell_words::quote(env!("CARGO_BIN_EXE_ansi"));
    let store = store.to_string_lossy().into_owned();
    let store = shell_words::quote(&store).into_owned();

    let invocation = format!("{binary} sessions list --session-store {store}");
    let output = Command::new("script")
        .current_dir(root.path())
        .args(["-qec", &invocation, "/dev/null"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("No sessions in this workspace."));
    assert!(stdout.contains("Next steps:"));
    assert!(stdout.contains("ansi --name NAME"));

    let invocation = format!("{binary} sessions list --session-store {store} --json");
    let output = Command::new("script")
        .current_dir(root.path())
        .args(["-qec", &invocation, "/dev/null"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("ansi.session_catalog.v1"));
    assert!(!stdout.contains("Next steps:"));
}

#[cfg(target_os = "linux")]
#[test]
fn choose_session_opens_a_terminal_picker() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let state = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Saved.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "picker prompt",
            "--name",
            "picker-session",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    server.finish(1);

    let binary = shell_words::quote(env!("CARGO_BIN_EXE_ansi"));
    let invocation =
        format!("{binary} --choose-session --base-url http://127.0.0.1:1/v1 --model test-model");
    let mut child = Command::new("script")
        .current_dir(root.path())
        .args(["-qec", &invocation, "/dev/null"])
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", state.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"1\n").unwrap();
    input.flush().unwrap();
    thread::sleep(Duration::from_millis(200));
    input.write_all(b"\x1b[1;1R/quit\n").unwrap();
    drop(input);

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Select a session:"), "stdout: {stdout}");
    assert!(stdout.contains("picker-session"), "stdout: {stdout}");
}

#[test]
fn ephemeral_conflicts_with_an_explicit_session_store() {
    let output = command()
        .args(["--ephemeral", "--session-store", "sessions.sqlite"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("cannot be used with"), "stderr: {stderr}");

    let output = command()
        .args(["--ephemeral", "--resume", "main"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("cannot be used with"), "stderr: {stderr}");
}

#[test]
fn resume_flag_rejects_an_unknown_session() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let store = home.path().join(".ansi/sessions.sqlite");
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "prompt",
            "--resume",
            "missing",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("no stored sessions exist")
    );
    assert!(!store.exists());
}

#[test]
fn piped_repl_streams_and_emits_only_the_raw_answer() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Hello.")]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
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
    child.stdin.take().unwrap().write_all(b"hello").unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, "Hello.\n");
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][1]["content"], "hello");
}

#[test]
fn raw_mode_discards_intermediate_assistant_tool_text() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("input.txt"), "context").unwrap();
    let server = FakeServer::new(vec![
        tool_call_stream("I will inspect it.", "read", r#"{"path":"input.txt"}"#),
        assistant_stream("Final only."),
    ]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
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
        .write_all(b"read input.txt")
        .unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(output.status.success());
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Final only.\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("reading"), "stderr: {stderr}");
    assert!(!stderr.contains("I will inspect it."));
    server.finish(2);
}

#[test]
fn piped_repl_treats_all_stdin_as_one_prompt() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Reviewed.")]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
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
        .write_all(b"diff --git a/a b/a\n-old\n+new\n")
        .unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Reviewed.\n",
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(
        body["messages"][1]["content"],
        "diff --git a/a b/a\n-old\n+new\n"
    );
}

#[test]
fn piped_payload_does_not_parse_repl_prefixes() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Treated as text.")]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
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
        .write_all(b"!!this is payload, not a shell command\n")
        .unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Treated as text.\n"
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(
        body["messages"][1]["content"],
        "!!this is payload, not a shell command\n"
    );
}

#[test]
fn positional_prompt_never_reads_stdin() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Summary.")]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "summarize this log",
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
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"build failed\nline 2\n").unwrap();

    let output = child.wait_with_output().unwrap();
    drop(stdin);

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Summary.\n");
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "summarize this log");
}

#[test]
fn dash_prompt_reads_stdin_as_the_prompt() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Reviewed.")]);
    let mut child = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "-",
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
        .write_all(b"review this diff\n")
        .unwrap();

    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "Reviewed.\n");
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "review this diff\n");
}

#[test]
fn empty_stdin_without_a_prompt_is_a_usage_error() {
    let root = TempDir::new().unwrap();
    let output = command()
        .current_dir(root.path())
        .args(["--ephemeral", "--model", "foo"])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "error: no prompt given and stdin is empty\n"
    );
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
        String::from_utf8(output.stderr).unwrap(),
        "error: --workspace /nope does not exist\n"
    );
}

#[test]
fn sessions_list_reports_a_missing_explicit_store() {
    let root = TempDir::new().unwrap();
    let store = root.path().join("missing/sessions.sqlite");
    let output = command()
        .current_dir(root.path())
        .arg("--session-store")
        .arg(&store)
        .args(["sessions", "list"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("error: session store {} does not exist\n", store.display())
    );
}

#[test]
fn direct_invocation_runs_a_one_shot_prompt() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Direct answer.")]);
    let output = command()
        .current_dir(root.path())
        .args([
            "direct prompt",
            "--ephemeral",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Direct answer.\n"
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["messages"][1]["content"], "direct prompt");
}

#[test]
fn codex_provider_reuses_cli_login_and_responses_protocol() {
    let root = TempDir::new().unwrap();
    let codex_home = TempDir::new().unwrap();
    fs::write(
        codex_home.path().join("auth.json"),
        json!({
            "tokens": {
                "access_token": "fake-access-token",
                "refresh_token": "fake-refresh-token",
                "account_id": "account-123"
            }
        })
        .to_string(),
    )
    .unwrap();
    let server = FakeServer::new(vec![codex_stream("Subscription answer.")]);
    let output = command()
        .current_dir(root.path())
        .env("CODEX_HOME", codex_home.path())
        .args([
            "subscription prompt",
            "--ephemeral",
            "--provider",
            "codex",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-codex-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Subscription answer.\n"
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(body["model"], "test-codex-model");
    assert_eq!(body["store"], false);
    assert_eq!(
        body["input"][0]["content"][0]["text"],
        "subscription prompt"
    );
    assert_eq!(body["include"][0], "reasoning.encrypted_content");
}

#[test]
fn json_mode_emits_structured_events() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("input.txt"), "context").unwrap();
    let server = FakeServer::new(vec![
        tool_call_stream("", "read", r#"{"path":"input.txt"}"#),
        tool_call_stream_with_id("call_2", "", "bash", r#"{"command":"true"}"#),
        assistant_stream("Hello."),
    ]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "read input.txt then run true",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--jsonl",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut events = Vec::new();
    for line in stdout.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        assert_eq!(event["schema"], "ansi.runtime_event.v1");
        events.push(event["event"].clone());
    }
    let mut run = Vec::new();
    for event in &events {
        match event["kind"].as_str().unwrap() {
            "activity" | "activity_finished" => {}
            kind => run.push((kind.to_owned(), event.clone())),
        }
    }

    assert_eq!(
        run[0].1,
        json!({"kind": "turn_started", "turn": 1, "input": "read input.txt then run true"})
    );
    assert_eq!(
        run[1].1,
        json!({"kind": "action_started", "action": {"kind": "read", "path": "input.txt"}})
    );
    assert_eq!(
        run[2].1,
        json!({"kind": "action_finished", "action": {"kind": "read", "path": "input.txt"}})
    );
    assert_eq!(
        run[3].1,
        json!({"kind": "shell_command", "command": "true"})
    );
    assert_eq!(run[4].0, "command_result");
    assert_eq!(run[4].1["outcome"], "succeeded");
    assert_eq!(
        run[5].1,
        json!({"kind": "assistant_delta", "text": "Hello."})
    );
    let finished = run.last().unwrap();
    assert_eq!(finished.1["kind"], "turn_finished");
    assert_eq!(finished.1["turn"], 1);
    assert_eq!(finished.1["outcome"], "succeeded");
    assert_eq!(finished.1["steps"], 3);
    assert!(finished.1["elapsed_millis"].is_u64());
    assert_eq!(run.len(), 7, "{run:#?}");
    assert!(events.iter().any(|event| event["kind"] == "activity"));
    server.finish(3);
}

#[test]
fn json_mode_closes_a_failed_turn_after_its_error() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
    let server = FakeServer::new(vec![tool_call_stream(
        "",
        "read",
        r#"{"path":"Cargo.toml"}"#,
    )]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "Read the manifest.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--max-steps",
            "1",
            "--jsonl",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut kinds = Vec::new();
    for line in stdout.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        kinds.push(event["event"].clone());
    }
    let error = kinds
        .iter()
        .position(|event| event["kind"] == "error")
        .unwrap();
    let finished = kinds
        .iter()
        .position(|event| event["kind"] == "turn_finished")
        .unwrap();
    assert!(error < finished, "{kinds:#?}");
    assert_eq!(finished + 1, kinds.len());
    assert_eq!(kinds[finished]["outcome"], "failed");
    assert_eq!(kinds[finished]["steps"], 1);
    assert_eq!(
        kinds[error]["message"],
        "model step limit reached after 1 step (--max-steps 1)"
    );
    server.finish(1);
}

#[test]
fn completion_subcommand_generates_a_script() {
    let output = command().args(["completions", "bash"]).output().unwrap();

    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().contains("_ansi"));
}

#[cfg(target_os = "linux")]
#[test]
fn terminal_shell_uses_shell_pager_and_persistent_history() {
    let root = TempDir::new().unwrap();
    let shell = root.path().join("user-shell");
    let pager = root.path().join("user-pager");
    let pager_capture = root.path().join("pager-input");
    let state = root.path().join("state");
    fs::write(
        &shell,
        "#!/bin/sh\nprintf selected > configured-shell-used\nexec /bin/bash \"$@\"\n",
    )
    .unwrap();
    fs::write(&pager, "#!/bin/sh\ncat > \"$PAGER_CAPTURE\"\n").unwrap();
    let mut permissions = fs::metadata(&shell).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&shell, permissions.clone()).unwrap();
    fs::set_permissions(&pager, permissions).unwrap();
    let binary = shell_words::quote(env!("CARGO_BIN_EXE_ansi"));
    let invocation =
        format!("{binary} --ephemeral --base-url http://127.0.0.1:1/v1 --model test-model");
    let mut child = Command::new("script")
        .current_dir(root.path())
        .args(["-qec", &invocation, "/dev/null"])
        .env("SHELL", &shell)
        .env("PAGER", &pager)
        .env("PAGER_CAPTURE", &pager_capture)
        .env("XDG_STATE_HOME", &state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(b"\x1b[1;1R!printf 'live-only-output\\n'\n")
        .unwrap();
    input.flush().unwrap();
    thread::sleep(Duration::from_millis(200));
    input.write_all(b"\x1b[1;1R/history\n").unwrap();
    input.flush().unwrap();
    thread::sleep(Duration::from_millis(200));
    input.write_all(b"\x1b[1;1R/quit\n").unwrap();
    drop(input);

    let output = child.wait_with_output().unwrap();

    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.matches("live-only-output").count() >= 2);
    assert_eq!(
        fs::read_to_string(root.path().join("configured-shell-used")).unwrap(),
        "selected"
    );
    assert!(pager_capture.exists(), "stdout: {stdout}");
    assert!(
        fs::read_to_string(pager_capture)
            .unwrap()
            .contains("1  !printf 'live-only-output\\n'")
    );
    assert!(
        fs::read_to_string(state.join("ansi/history"))
            .unwrap()
            .contains("/history")
    );
}

#[test]
fn help_exposes_the_packaged_profiles() {
    let output = command().arg("--help").output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("--profile <PROFILE>"));
    assert!(stdout.contains("--reasoning-effort <REASONING_EFFORT>"));
    assert!(stdout.contains("--constraints <CONSTRAINTS>"));
    for mode in ["baseline", "static", "dynamic"] {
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
    let server = FakeServer::new(vec![assistant_stream("Done.")]);
    let home = TempDir::new().unwrap();
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "--ephemeral",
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
    assert_eq!(
        names,
        ["read", "bash", "edit", "write", "search_web", "fetch_url"]
    );
    assert_eq!(body["tool_choice"], "auto");
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("parallel_tool_calls").is_none());
}

#[test]
fn dynamic_constraints_narrow_the_provider_tool_surface() {
    let root = TempDir::new().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(
        root.path().join("src/lib.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    )
    .unwrap();
    let server = FakeServer::new(vec![assistant_stream("Done.")]);
    let home = TempDir::new().unwrap();
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "--ephemeral",
            "Inspect this repository.",
            "--constraints",
            "dynamic",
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
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    let tools = body["tools"].as_array().unwrap();
    let names = tools
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["read", "bash", "write", "search_web", "fetch_url"]);
    let read = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "read")
        .unwrap();
    let parameters = &read["function"]["parameters"];
    assert_eq!(
        parameters["properties"]["path"]["enum"],
        json!(["src/lib.rs"]),
        "read parameters: {parameters:#}"
    );
}

#[test]
fn explicit_reasoning_effort_is_forwarded_to_the_api() {
    let root = TempDir::new().unwrap();
    let server = FakeServer::new(vec![assistant_stream("Done.")]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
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
            "--ephemeral",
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
        tool_call_stream("", "read", r#"{"path":"input.txt"}"#),
        assistant_stream("Read completed."),
    ]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "Read input.txt.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());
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
fn shell_command_profile_executes_command_text_without_exposing_file_read_or_search_tools() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("input.txt"), "alpha\nbeta\n").unwrap();
    let server = FakeServer::new(vec![
        assistant_stream("cat input.txt"),
        assistant_stream("Inspected."),
    ]);
    let home = TempDir::new().unwrap();
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "--ephemeral",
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
    assert_eq!(names, ["Edit", "Write", "Bash", "search_web", "fetch_url"]);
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
fn tool_step_respects_the_explicit_step_limit() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("Cargo.toml"), "[package]\n").unwrap();
    let server = FakeServer::new(vec![tool_call_stream(
        "",
        "Grep",
        r#"{"pattern":"package","path":"Cargo.toml"}"#,
    )]);
    let output = command()
        .current_dir(root.path())
        .args([
            "--ephemeral",
            "Find the package declaration.",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--profile",
            "claude-code",
            "--max-steps",
            "1",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("model step limit reached after 1 step (--max-steps 1)")
    );
    server.finish(1);
}

#[test]
fn zero_steps_are_rejected_before_generation() {
    let output = command()
        .args([
            "--ephemeral",
            "Inspect.",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
            "--max-steps",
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

#[test]
fn prompt_transform_options_are_mutually_exclusive() {
    let output = command()
        .args([
            "--ephemeral",
            "Inspect.",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "test-model",
            "--trim-historical-tool-results-over",
            "128",
            "--max-prompt-tokens",
            "4096",
        ])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("cannot be used with"));
    assert!(stderr.contains("--trim-historical-tool-results-over"));
    assert!(stderr.contains("--max-prompt-tokens"));
}

#[test]
fn zero_prompt_transform_limits_are_rejected_before_generation() {
    for option in ["--trim-historical-tool-results-over", "--max-prompt-tokens"] {
        let output = command()
            .args([
                "--ephemeral",
                "Inspect.",
                "--base-url",
                "http://127.0.0.1:1/v1",
                "--model",
                "test-model",
                option,
                "0",
            ])
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(2), "option: {option}");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("invalid value '0'"),
            "option: {option}"
        );
    }
}

#[test]
fn structural_trim_option_reaches_the_dispatched_prompt() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let historical_contents = "historical read contents that must not reach the next prompt";
    fs::write(root.path().join("input.txt"), historical_contents).unwrap();
    let server = FakeServer::new(vec![
        tool_call_stream("", "read", r#"{"path":"input.txt"}"#),
        assistant_stream("Read completed."),
    ]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "Read input.txt.",
            "--name",
            "trimmed",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(2);

    let server = FakeServer::new(vec![assistant_stream("Done.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "Continue.",
            "--resume",
            "trimmed",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--trim-historical-tool-results-over",
            "16",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    let result = body["messages"][3]["content"].as_str().unwrap();
    assert!(!result.contains(historical_contents));
    assert!(result.contains("read"));
    assert!(result.contains("recover"));
    assert_eq!(body["messages"][5]["content"], "Continue.");
}

#[test]
fn drop_oldest_option_reaches_the_dispatched_prompt() {
    let home = TempDir::new().unwrap();
    let root = TempDir::new().unwrap();
    let historical_answer = "x".repeat(120_000);
    let server = FakeServer::new(vec![assistant_stream(&historical_answer)]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "Historical prompt.",
            "--name",
            "budgeted",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.finish(1);

    let server = FakeServer::new(vec![assistant_stream("Done.")]);
    let output = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .args([
            "Current prompt.",
            "--resume",
            "budgeted",
            "--base-url",
            server.endpoint(),
            "--model",
            "test-model",
            "--max-prompt-tokens",
            "20000",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.finish(1);
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "Current prompt.");
}
