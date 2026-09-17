//! Drives the `ansi` binary end to end against a scripted model server.
//!
//! Every test gets its own HOME, so the runtime database lands in a temporary
//! `.ansi` directory, and its own workspace with an `ansi.toml` that points the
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
        let count = responses.len();
        let mut responses = responses.into_iter();
        Self::routed(count, move |_request| {
            responses.next().expect("one scripted response per request")
        })
    }

    fn routed(count: usize, mut response: impl FnMut(&Value) -> String + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            for _request in 0..count {
                let (mut stream, _address) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                let body = response(&request);
                sender
                    .send(request)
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
        let workspace = Self::without_model();
        workspace.point_model_at(&server.endpoint);
        workspace
    }

    fn without_model() -> Self {
        let workspace = Self {
            home: TempDir::new().unwrap(),
            root: TempDir::new().unwrap(),
        };
        workspace.install_host_shell_controller();
        workspace
    }

    /// The runtime executes agent commands only through a VM controller.
    /// Tests point it at a host-side stand-in that runs each session's
    /// commands in a persistent Bash on this machine instead.
    fn install_host_shell_controller(&self) {
        let controller = self.controller();
        fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/support/host_shell_controller.py"
            ),
            &controller,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&controller, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn controller(&self) -> std::path::PathBuf {
        self.home.path().join("host-shell-controller")
    }

    fn point_model_at(&self, endpoint: &str) {
        fs::write(self.home.path().join("native-fixture.zsh"), r#"
# Native job tests bind their own client explicitly; production has no prompt hooks.
typeset -g _ANSI_EXE=$ANSI_TEST_BINARY
export ANSI_SESSION_STORE=$HOME/.ansi/ansi.sqlite
# Agent commands run through the host-side controller stand-in, not a VM.
export ANSI_SHELL_CONTROLLER=$HOME/host-shell-controller
eval "$(command "$_ANSI_EXE" __shell-bind "$ANSI_SESSION_STORE" "$PWD" '')"
export ANSI_SESSION=$_ANSI_SESSION
typeset -g _ANSI_DATABASE=$ANSI_SESSION_STORE
sh -c '"$ANSI_TEST_BINARY" __shell-host "$PWD" "$ANSI_SESSION_STORE"; :' > "$HOME/runtime.log" 2>&1 &!
for attempt in {1..100}; do
  command "$_ANSI_EXE" status >/dev/null 2>&1 && break
  sleep 0.02
done
ansi() { command "$_ANSI_EXE" --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" "$@"; }
"#).unwrap();
        fs::write(
            self.root.path().join("ansi.toml"),
            format!(
                "[[models]]\nname = \"scripted\"\nmodel = \"test-model\"\nurl = \"{endpoint}\"\ndefault = true\n"
            ),
        )
        .unwrap();
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn init_git(&self) {
        for arguments in [
            vec!["init", "--quiet"],
            vec!["add", "."],
            vec!["commit", "--quiet", "-m", "initial"],
        ] {
            assert!(
                Command::new("git")
                    .args([
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "user.name=Test",
                        "-c",
                        "user.email=test@example.com",
                        "-c",
                        "commit.gpgsign=false"
                    ])
                    .args(arguments)
                    .current_dir(self.path())
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }

    fn native_command(&self) -> Command {
        if !self
            .command()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
        {
            let mut runtime = self
                .command()
                .arg("__shell-host")
                .arg(self.root.path())
                .arg(self.home.path().join(".ansi/ansi.sqlite"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            for _attempt in 0..100 {
                if self
                    .command()
                    .arg("status")
                    .output()
                    .unwrap()
                    .status
                    .success()
                {
                    thread::spawn(move || runtime.wait().unwrap());
                    return self.command();
                }
                assert!(runtime.try_wait().unwrap().is_none(), "test runtime exited");
                thread::sleep(Duration::from_millis(50));
            }
            runtime.kill().unwrap();
            runtime.wait().unwrap();
            panic!("test runtime did not become ready");
        }
        self.command()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ansi"));
        command
            .current_dir(self.root.path())
            .env("HOME", self.home.path())
            .env("ZDOTDIR", self.home.path())
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            .env("ANSI_SHELL_CONTROLLER", self.controller())
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null());
        command
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let mut directories = vec![
            self.home.path().to_path_buf(),
            self.root.path().to_path_buf(),
        ];
        while let Some(directory) = directories.pop() {
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    directories.push(path);
                    continue;
                }
                if path.extension() != Some(std::ffi::OsStr::new("sqlite")) {
                    continue;
                }
                let Ok(paths) = ansi::host::runtime_services::RuntimePaths::for_database(&path)
                else {
                    continue;
                };
                if paths.lock().exists() {
                    let _stopped = self
                        .command()
                        .arg("--session-store")
                        .arg(&path)
                        .arg("stop")
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
                if let Ok(dispatch) = ansi_dispatch::Dispatch::open(&path)
                    && let Ok(events) = dispatch.list_events(&ansi_journal::EventFilter {
                        event_type: Some("session.message.requested".to_owned()),
                        ..ansi_journal::EventFilter::default()
                    })
                {
                    let mut worktrees = std::collections::BTreeSet::new();
                    for event in events {
                        if event.payload["context"]["mode"] == "delegated"
                            && let Some(directory) =
                                event.payload["context"]["delegation"]["workspace"]["directory"]
                                    .as_str()
                        {
                            worktrees.insert(directory.to_owned());
                        }
                    }
                    for directory in worktrees {
                        let _removed = Command::new("git")
                            .args([
                                "-c",
                                "core.hooksPath=/dev/null",
                                "worktree",
                                "remove",
                                "--force",
                                &directory,
                            ])
                            .current_dir(self.path())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }
    }
}

fn command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ansi"))
}

#[test]
fn concurrent_shell_turns_start_one_detached_runtime() {
    let server = FakeServer::new(vec![
        shell_answer_stream("first answer"),
        shell_answer_stream("second answer"),
    ]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(workspace.path().join("agents/scheduled.md"), "---\nname: Scheduled\ndescription: Must stay dormant in the automatic host.\nschedules:\n  - cron: '* * * * *'\n    timezone: UTC\n    catchup: latest\n---\nReturn an answer.\n").unwrap();
    let mut clients = Vec::new();
    for client in 0..2 {
        let instructions = workspace.path().join(format!("instructions-{client}.md"));
        fs::write(&instructions, format!("CLIENT_REVISION_{client}")).unwrap();
        clients.push(Command::new("zsh")
            .args(["-fic", "source \"$HOME/native-fixture.zsh\"; ansi --instructions \"$ANSI_TEST_INSTRUCTIONS\" 'complete this foreground request'"])
            .current_dir(workspace.path())
            .env("HOME", workspace.home.path())
            .env("ZDOTDIR", workspace.home.path())
            .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
            .env("ANSI_TEST_INSTRUCTIONS", instructions)
            .env_remove("ANSI_SESSION").env_remove("ANSI_SESSION_STORE").env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap());
    }
    for client in clients {
        let output = client.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", stderr_of(&output));
        assert!(
            stdout_of(&output).ends_with("answer\n"),
            "{}",
            stdout_of(&output)
        );
    }
    let status = workspace
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{}", stdout_of(&status));
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["status"],
        "running"
    );
    let metadata: Value = serde_json::from_slice(
        &fs::read(workspace.home.path().join(".ansi/runtime.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["mode"], "detached");
    let dispatch =
        ansi_dispatch::Dispatch::open(workspace.home.path().join(".ansi/ansi.sqlite")).unwrap();
    for event in dispatch
        .list_events(&ansi_journal::EventFilter::default())
        .unwrap()
    {
        assert!(!event.event_type.starts_with("ansi.scheduler"), "{event:?}");
    }
    let requests = server.finish(2);
    for client in 0..2 {
        assert!(
            requests.iter().any(|request| request
                .to_string()
                .contains(&format!("CLIENT_REVISION_{client}"))),
            "{requests:?}"
        );
    }
    let before: Value = serde_json::from_slice(&status.stdout).unwrap();
    let served = workspace.command().arg("serve").output().unwrap();
    assert!(served.status.success(), "{}", stderr_of(&served));
    let after = workspace
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    let after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert!(
        after["runtime"]["agent_capacity"].as_u64().unwrap()
            > before["runtime"]["agent_capacity"].as_u64().unwrap(),
        "explicit serve must activate scheduled capacity: {after}"
    );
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

fn shell_answer_stream(content: &str) -> String {
    assistant_stream(&format!("{content}\n"))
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
    for command in [
        "completions",
        "serve",
        "status",
        "stop",
        "sessions",
        "agents",
        "events",
        "queue",
    ] {
        assert!(
            stdout.contains(&format!("  {command}")),
            "missing {command}\n{stdout}"
        );
    }
    assert!(!stdout.contains("  skills"));
    assert!(!stdout.contains("  store"));
    assert!(stdout.contains("--resume <SESSION>"));
    assert!(stdout.contains("--continue"));
    assert!(!stdout.contains("--choose"));
    assert!(stdout.contains("--ephemeral"));
    assert!(stdout.contains("--max-steps"));
    assert!(stdout.contains("--agent <SLUG>"));
    assert!(stdout.contains("--model <PROFILE>"));
    assert!(stdout.contains("--instructions <PATH>"));
    assert!(stdout.contains("--jsonl"));
    assert!(stdout.contains("$HOME/.ansi/ansi.sqlite"));
    assert!(stdout.contains("stdin"));
    assert!(stdout.contains("ansi.toml"));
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
    for session in [None, Some("session-validation-probe")] {
        let mut command = command();
        command.env_remove("ANSI_SESSION");
        if let Some(session) = session {
            command.env("ANSI_SESSION", session);
        }
        let output = command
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
}

#[test]
fn empty_stdin_without_a_prompt_is_a_usage_error() {
    let workspace = Workspace::without_model();
    let output = workspace.command().arg("--ephemeral").output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        stderr_of(&output),
        "error: stdin is empty; provide a prompt\n"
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
fn terminal_one_shot_prints_the_answer_without_repl_framing() {
    let server = FakeServer::new(vec![assistant_stream("Direct answer.")]);
    let workspace = Workspace::new(&server);
    let nix::pty::OpenptyResult { master, slave } = nix::pty::openpty(None, None).unwrap();
    let slave = fs::File::from(slave);
    let mut child = workspace
        .command()
        .args(["--ephemeral", "direct prompt"])
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);
    let terminal_output = thread::spawn(move || {
        let mut master = fs::File::from(master);
        let mut stdout = Vec::new();
        if let Err(error) = master.read_to_end(&mut stdout) {
            assert_eq!(error.raw_os_error(), Some(nix::libc::EIO));
        }
        stdout
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("one-shot invocation must exit without terminal input");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let stdout = terminal_output.join().unwrap();
    assert_eq!(stdout, b"Direct answer.\r\n");
    let stderr = stderr_of(&output);
    assert!(!stderr.contains("1 step"), "{stderr}");
    assert!(!stderr.contains("Resume it"), "{stderr}");
    server.finish(1);
}

#[test]
fn positional_prompt_inherits_stdin_as_separate_evidence() {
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
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Summary.\n");
    let requests = server.finish(1);
    let prompt = &user_contents(&requests[0])[0];
    assert!(prompt.contains("build failed"));
    assert!(prompt.contains("summarize this log"));
    assert!(prompt.find("build failed") < prompt.find("summarize this log"));
}

#[test]
fn inherited_lineage_and_recursive_calls_fail_before_model_work() {
    let workspace = Workspace::without_model();
    for marker in ["ANSI_SESSION", "ANSI_AGENT_EXECUTION"] {
        let output = workspace
            .command()
            .env(marker, "1")
            .arg("perform a task")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", stderr_of(&output));
        assert!(!workspace.home.path().join(".ansi/ansi.sqlite").exists());
    }
}

#[test]
fn a_bound_session_rejects_a_second_client_before_reading_input() {
    let workspace = Workspace::without_model();
    let database = workspace.home.path().join(".ansi/ansi.sqlite");
    let binding = workspace
        .command()
        .arg("__shell-bind")
        .arg(&database)
        .arg(workspace.path())
        .arg("")
        .output()
        .unwrap();
    assert!(binding.status.success(), "{}", stderr_of(&binding));
    let text = stdout_of(&binding);
    let session = text
        .split("_ANSI_SESSION=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let mut first = workspace
        .command()
        .args(["--shell-session", session, "first request"])
        .arg("--shell-workspace")
        .arg(workspace.path())
        .env("ANSI_SESSION", session)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let writer = first.stdin.take().unwrap();
    let lock_path = database.parent().unwrap().join(format!(
        "shell-{}.lock",
        blake3::hash(session.as_bytes()).to_hex()
    ));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !lock_path.exists() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(lock_path.exists());
    let second = workspace
        .command()
        .args(["--shell-session", session, "second request"])
        .arg("--shell-workspace")
        .arg(workspace.path())
        .env("ANSI_SESSION", session)
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(2), "{}", stderr_of(&second));
    assert!(
        stderr_of(&second).contains("already running"),
        "{}",
        stderr_of(&second)
    );
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(first.id()).unwrap()),
        nix::sys::signal::Signal::SIGINT,
    )
    .unwrap();
    let output = first.wait_with_output().unwrap();
    drop(writer);
    assert_eq!(output.status.code(), Some(130), "{}", stderr_of(&output));
    let queue = workspace
        .command()
        .args(["queue", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&queue.stdout).unwrap(),
        json!([])
    );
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
        tool_call_stream("call_1", "bash", json!({"command": "cat input.txt"})),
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
    assert!(
        kinds
            .iter()
            .any(|(kind, event)| kind == "shell_command" && event["command"] == "cat input.txt")
    );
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
fn a_model_shell_never_inherits_a_persons_plugin_lease() {
    let server = FakeServer::new(vec![
        tool_call_stream(
            "call_1",
            "bash",
            json!({"command": "test \"${ANSI_PLUGIN_SOCKET:-}\" != leaked && test \"${ANSI_PLUGIN_TOKEN:-}\" != leaked"}),
        ),
        assistant_stream("Clean."),
    ]);
    let workspace = Workspace::new(&server);
    let output = workspace
        .command()
        .env("ANSI_PLUGIN_SOCKET", "leaked")
        .env("ANSI_PLUGIN_TOKEN", "leaked")
        .args(["--ephemeral", "--jsonl", "check the environment"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let mut outcomes = Vec::new();
    for line in stdout_of(&output).lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        if event["event"]["kind"] == "command_result" {
            outcomes.push(event["event"]["outcome"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(outcomes, vec!["succeeded"]);
    server.finish(2);
}

#[test]
fn sessions_persist_in_home_and_continue_resumes_the_latest() {
    let server = FakeServer::new(vec![
        assistant_stream("Remembered."),
        assistant_stream("Still remembered."),
    ]);
    let workspace = Workspace::new(&server);
    let first = workspace
        .native_command()
        .arg("remember the word pelican")
        .output()
        .unwrap();
    assert!(first.status.success(), "stderr: {}", stderr_of(&first));
    assert!(workspace.home.path().join(".ansi/ansi.sqlite").exists());
    let second = workspace
        .native_command()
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
fn sessions_can_be_named_resumed_and_renamed_by_name() {
    let server = FakeServer::new(vec![
        assistant_stream("Named."),
        assistant_stream("Resumed."),
    ]);
    let workspace = Workspace::new(&server);
    let first = workspace
        .native_command()
        .args(["--name", "auth fix", "remember the word pelican"])
        .output()
        .unwrap();
    assert!(first.status.success(), "stderr: {}", stderr_of(&first));

    let list = workspace
        .command()
        .args(["sessions", "list", "--json"])
        .output()
        .unwrap();
    let sessions: Value = serde_json::from_str(&stdout_of(&list)).unwrap();
    assert_eq!(sessions[0]["name"], "auth fix");
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let text = workspace
        .command()
        .args(["sessions", "list"])
        .output()
        .unwrap();
    assert!(
        stdout_of(&text).starts_with(&format!("auth fix  {id}  interactive  1 turn")),
        "{}",
        stdout_of(&text)
    );

    let second = workspace
        .native_command()
        .args(["--resume", "auth fix", "what was the word?"])
        .output()
        .unwrap();
    assert!(second.status.success(), "stderr: {}", stderr_of(&second));
    assert_eq!(stdout_of(&second), "Resumed.\n");

    let renamed = workspace
        .command()
        .args(["sessions", "rename", "auth fix", "parser"])
        .output()
        .unwrap();
    assert!(renamed.status.success(), "stderr: {}", stderr_of(&renamed));
    assert_eq!(stdout_of(&renamed), format!("session {id} named parser\n"));
    let shown = workspace
        .command()
        .args(["sessions", "show", "parser", "--last"])
        .output()
        .unwrap();
    assert!(shown.status.success(), "stderr: {}", stderr_of(&shown));
    assert!(
        stdout_of(&shown).contains("Resumed."),
        "{}",
        stdout_of(&shown)
    );
    let stale = workspace
        .command()
        .args(["sessions", "show", "auth fix", "--last"])
        .output()
        .unwrap();
    assert!(!stale.status.success());
    let empty = workspace
        .command()
        .args(["sessions", "rename", "parser", "  "])
        .output()
        .unwrap();
    assert!(!empty.status.success());
    assert!(
        stderr_of(&empty).contains("cannot be empty"),
        "{}",
        stderr_of(&empty)
    );
    server.finish(2);
}

#[test]
fn continue_reports_when_the_workspace_has_no_sessions() {
    let workspace = Workspace::without_model();
    let output = workspace
        .native_command()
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
        .native_command()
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
        "---\nname: Map\ndescription: Maps the workspace.\n---\nYou draw maps.\n",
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
    assert_eq!(tools[0], "bash", "{tools:?}");
    assert!(!tools.contains(&"read"), "{tools:?}");
}

#[test]
fn explicit_model_profile_overrides_default_locally_and_through_the_daemon() {
    for shell in [false, true] {
        let server = FakeServer::new(vec![assistant_stream("Selected.")]);
        let workspace = Workspace::without_model();
        workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
        fs::create_dir_all(workspace.home.path().join(".ansi")).unwrap();
        fs::write(
            workspace.home.path().join(".ansi/models.toml"),
            format!(
                "[[models]]\nname = \"chosen\"\nmodel = \"selected-model\"\nurl = \"{}\"\n",
                server.endpoint
            ),
        )
        .unwrap();
        fs::write(
            workspace.path().join("instructions.md"),
            "KEEP_THESE_INSTRUCTIONS",
        )
        .unwrap();
        let output = if shell {
            Command::new("zsh")
                .args(["-fic", "source \"$HOME/native-fixture.zsh\"; ansi 'respond briefly' --model chosen --instructions instructions.md"])
                .current_dir(workspace.path())
                .env("HOME", workspace.home.path())
                .env("ZDOTDIR", workspace.home.path())
                .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
                .env_remove("ANSI_SESSION")
                .env_remove("ANSI_SESSION_STORE")
                .env_remove("ANSI_AGENT_EXECUTION")
                .env_remove("ANSI_EXECUTOR_LEASE")
                .stdin(Stdio::null())
                .output()
                .unwrap()
        } else {
            workspace
                .command()
                .args([
                    "--ephemeral",
                    "respond briefly",
                    "--model",
                    "chosen",
                    "--instructions",
                    "instructions.md",
                ])
                .output()
                .unwrap()
        };
        assert!(output.status.success(), "{}", stderr_of(&output));
        assert!(stdout_of(&output).contains("Selected."));
        let requests = server.finish(1);
        assert_eq!(requests[0]["model"], "selected-model");
        assert!(
            requests[0]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("KEEP_THESE_INSTRUCTIONS")
        );
    }
}

#[test]
fn explicit_model_profile_overrides_declared_agent_without_editing_its_file() {
    let server = FakeServer::new(vec![assistant_stream("Mapped.")]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    let source = "---\nname: Map\ndescription: Maps the workspace.\nmodel: unavailable\n---\nYou draw maps.\n";
    let path = workspace.path().join("agents/map.md");
    fs::write(&path, source).unwrap();
    let output = workspace
        .command()
        .args([
            "--ephemeral",
            "--agent",
            "map",
            "draw",
            "--model",
            "scripted",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let requests = server.finish(1);
    assert_eq!(requests[0]["model"], "test-model");
    assert!(
        requests[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("You draw maps.")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), source);
}

#[test]
fn explicit_model_profile_rejects_unknown_profiles_and_administrative_commands() {
    let workspace = Workspace::without_model();
    let output = workspace
        .command()
        .args(["--ephemeral", "respond briefly", "--model", "missing"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(stderr_of(&output).contains("missing"));
    assert!(stderr_of(&output).contains("not configured"));
    let output = workspace
        .command()
        .args(["--model", "missing", "agents"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr_of(&output).contains("administrative command"));
}

#[test]
fn sessions_agents_events_and_queue_read_the_shared_database() {
    let server = FakeServer::new(vec![
        tool_call_stream("call_1", "bash", json!({"command": "printf listed"})),
        assistant_stream("Listed."),
    ]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(
        workspace.path().join("agents/map.md"),
        "---\nname: Map\ndescription: Maps the workspace.\nschedules:\n  - cron: \"30 21 * * 0\"\n---\nYou draw maps.\n",
    )
    .unwrap();
    let run = workspace
        .native_command()
        .arg("list the files")
        .output()
        .unwrap();
    assert!(run.status.success(), "stderr: {}", stderr_of(&run));
    server.finish(2);

    let list = workspace
        .command()
        .args(["sessions", "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success(), "stderr: {}", stderr_of(&list));
    let sessions: Value = serde_json::from_str(&stdout_of(&list)).unwrap();
    assert_eq!(sessions.as_array().map(Vec::len), Some(1));
    assert_eq!(sessions[0]["agent"], "interactive");
    assert_eq!(sessions[0]["turns"], 1);
    assert_eq!(sessions[0]["preview"], "list the files");
    let session = sessions[0]["id"].as_str().unwrap().to_owned();

    let show = workspace
        .command()
        .args(["sessions", "show", &session[..12], "--last"])
        .output()
        .unwrap();
    assert!(show.status.success(), "stderr: {}", stderr_of(&show));
    let shown = stdout_of(&show);
    assert!(shown.contains("printf listed"), "{shown}");
    assert!(shown.contains("Listed."), "{shown}");

    let output = workspace
        .command()
        .args(["sessions", "show", &session, "--turn", "1", "--output"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert!(
        stdout_of(&output).contains("listed"),
        "{}",
        stdout_of(&output)
    );

    let request = workspace
        .command()
        .args([
            "sessions",
            "show",
            &session,
            "--turn",
            "1",
            "--request",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(request.status.success(), "stderr: {}", stderr_of(&request));
    let request: Value = serde_json::from_str(&stdout_of(&request)).unwrap();
    assert_eq!(request["view"]["kind"], "request");
    assert!(
        request["view"]["data"]["payload_address"]
            .as_str()
            .unwrap()
            .starts_with("b3:")
    );

    let agents = workspace
        .command()
        .args(["agents", "--json"])
        .output()
        .unwrap();
    assert!(agents.status.success(), "stderr: {}", stderr_of(&agents));
    let agents: Value = serde_json::from_str(&stdout_of(&agents)).unwrap();
    assert_eq!(agents["agents"][0]["slug"], "map");
    assert_eq!(agents["agents"][0]["schedule_count"], 1);

    let events = workspace
        .command()
        .args([
            "events",
            "--session",
            &session,
            "--type",
            "ansi.tool_call.started",
        ])
        .output()
        .unwrap();
    assert!(events.status.success(), "stderr: {}", stderr_of(&events));
    let lines: Vec<Value> = stdout_of(&events)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["payload"]["name"], "bash");

    let queue = workspace
        .command()
        .args(["queue", "--json"])
        .output()
        .unwrap();
    assert!(queue.status.success(), "stderr: {}", stderr_of(&queue));
    let queue: Value = serde_json::from_str(&stdout_of(&queue)).unwrap();
    assert_eq!(queue[0]["status"], "completed");
    assert_eq!(queue[0]["input"], "list the files");
}

#[test]
fn serve_owns_the_runtime_until_stopped() {
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(
        workspace.path().join("agents/map.md"),
        "---\nname: Map\ndescription: Maps the workspace.\nschedules:\n  - cron: \"30 21 * * 0\"\n---\nYou draw maps.\n",
    )
    .unwrap();
    let stopped = workspace.command().arg("status").output().unwrap();
    let restart = workspace.command().arg("restart").output().unwrap();
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    assert!(stdout_of(&restart).contains("no restart needed"));
    assert_eq!(stopped.status.code(), Some(1));
    assert!(
        stdout_of(&stopped).starts_with("Runtime: stopped\n"),
        "{}",
        stdout_of(&stopped)
    );

    let mut server = workspace
        .command()
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut running = None;
    for _attempt in 0..100 {
        let status = workspace.command().arg("status").output().unwrap();
        if status.status.success() {
            running = Some(stdout_of(&status));
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let running = running.expect("the server reports running within ten seconds");
    assert!(running.starts_with("Runtime: running\n"), "{running}");
    assert!(running.contains("map  Maps the workspace."), "{running}");

    let again = workspace.command().arg("serve").output().unwrap();
    assert!(again.status.success(), "stderr: {}", stderr_of(&again));
    assert!(stdout_of(&again).starts_with("Runtime is already running."));

    let before = workspace
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    let before: Value = serde_json::from_slice(&before.stdout).unwrap();
    let restart = workspace
        .command()
        .current_dir(workspace.home.path())
        .arg("restart")
        .output()
        .unwrap();
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    assert!(server.wait().unwrap().success());
    let after = workspace
        .command()
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(after.status.success(), "{}", stderr_of(&after));
    let after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_ne!(before["instance_id"], after["instance_id"]);
    assert_ne!(before["pid"], after["pid"]);
    assert_eq!(before["project_root"], after["project_root"]);
    assert_eq!(before["state_dir"], after["state_dir"]);
    assert_eq!(before["project"], after["project"]);

    let stop = workspace.command().arg("stop").output().unwrap();
    assert!(stop.status.success(), "stderr: {}", stderr_of(&stop));
    assert_eq!(stdout_of(&stop), "Runtime is stopped.\n");
    let exit = server.wait().unwrap();
    assert!(exit.success());
    let after = workspace.command().arg("status").output().unwrap();
    assert_eq!(after.status.code(), Some(1));
    assert!(
        stdout_of(&after).starts_with("Runtime: stopped\n"),
        "{}",
        stdout_of(&after)
    );
}

#[test]
fn a_repl_beside_a_server_attaches_to_it() {
    let server_model = FakeServer::new(vec![
        assistant_stream("Verified."),
        assistant_stream("Attached answer."),
    ]);
    let workspace = Workspace::new(&server_model);
    let mut server = workspace
        .command()
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    for _attempt in 0..100 {
        if workspace
            .command()
            .arg("status")
            .output()
            .unwrap()
            .status
            .success()
        {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let attached = workspace
        .command()
        .arg("hello from the side")
        .output()
        .unwrap();
    assert!(
        attached.status.success(),
        "stderr: {}",
        stderr_of(&attached)
    );
    assert_eq!(stdout_of(&attached), "Attached answer.\n");

    let list = workspace
        .command()
        .args(["sessions", "list", "--json"])
        .output()
        .unwrap();
    let sessions: Value = serde_json::from_str(&stdout_of(&list)).unwrap();
    assert_eq!(sessions.as_array().map(Vec::len), Some(1));
    assert_eq!(sessions[0]["preview"], "hello from the side");

    let stop = workspace.command().arg("stop").output().unwrap();
    assert!(stop.status.success(), "stderr: {}", stderr_of(&stop));
    assert!(server.wait().unwrap().success());
    server_model.finish(2);
}

#[test]
fn status_follows_a_symlinked_state_directory() {
    let home = TempDir::new().unwrap();
    let state = home.path().join("state");
    fs::create_dir(&state).unwrap();
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&state, &link).unwrap();

    let output = command()
        .env("HOME", home.path())
        .arg("--session-store")
        .arg(link.join("ansi.sqlite"))
        .arg("status")
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{}", stderr_of(&output));
    assert!(
        stdout_of(&output).starts_with("Runtime: stopped\n"),
        "{}",
        stdout_of(&output)
    );
}

#[test]
fn installer_preserves_zsh_configuration_and_rejects_incomplete_installations() {
    let root = TempDir::new().unwrap();
    let installer = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let script = r###"set -eu
installer=$1
probe_dir=$2
probe_zsh=$(command -v zsh)
case_count=0
fail() { printf 'FAIL %s\n' "$*" >&2; exit 1; }
pass() { case_count=$((case_count + 1)); printf 'PASS %s\n' "$*"; }
prepare() {
    case_dir="$probe_dir/$1"
    checkout="$case_dir/source checkout"
    caller="$case_dir/another directory"
    probe_home="$case_dir/user home"
    cargo_home="$case_dir/cargo home"
    stub_bin="$case_dir/stub bin"
    mkdir -p "$checkout" "$caller" "$probe_home" "$stub_bin"
    cp "$installer" "$checkout/install.sh"
    printf '[package]\nname="ansi"\n' > "$checkout/Cargo.toml"
    printf 'version = 4\n' > "$checkout/Cargo.lock"
    printf 'export KEEP=unchanged' > "$probe_home/.zshrc"
    cp "$probe_home/.zshrc" "$case_dir/original.zshrc"
    : > "$case_dir/cargo.log"
    : > "$case_dir/init.log"
    cat > "$stub_bin/rustc" <<'RUST'
#!/bin/sh
printf 'rustc %s (fixture)\n' "${STUB_RUST_VERSION:-1.91.0}"
RUST
    cat > "$stub_bin/cargo" <<'CARGO'
#!/bin/sh
set -eu
printf '%s\n' "$@" >> "$STUB_CARGO_LOG"
[ "${STUB_CARGO_FAIL:-0}" = 0 ] || exit 43
root=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --root ]; then root=$2; shift; fi
    shift
done
[ -n "$root" ] || exit 44
mkdir -p "$root/bin"
cp "$STUB_ANSI_TEMPLATE" "$root/bin/ansi"
chmod +x "$root/bin/ansi"
CARGO
    cat > "$case_dir/ansi-template" <<'ANSI'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$STUB_INIT_LOG"
if [ "$*" = restart ]; then exit "${STUB_RESTART_FAIL:-0}"; fi
[ "$#" = 2 ] && [ "$1" = completions ] && [ "$2" = zsh ] || exit 70
[ "${STUB_INIT_FAIL:-0}" = 0 ] || exit 71
[ "${STUB_INIT_EMPTY:-0}" = 0 ] || exit 0
if [ "${STUB_INIT_BROKEN:-0}" = 1 ]; then
    printf 'if then\n'
else
    printf '# installed integration fixture\nANSI_INSTALL_PROBE=ready\n'
fi
ANSI
    chmod +x "$stub_bin/cargo" "$stub_bin/rustc" "$case_dir/ansi-template"
}
run_installer() {
    (cd "$caller" && env \
        HOME="$probe_home" SHELL="$probe_zsh" CARGO_HOME="$cargo_home" \
        CARGO_INSTALL_ROOT= ZDOTDIR= PATH="$stub_bin:/usr/bin:/bin" \
        STUB_CARGO_LOG="$case_dir/cargo.log" STUB_INIT_LOG="$case_dir/init.log" \
        STUB_ANSI_TEMPLATE="$case_dir/ansi-template" \
        "$@" /bin/sh "$checkout/install.sh" --source) > "$case_dir/run.log" 2>&1
}
unchanged() { cmp -s "$probe_home/.zshrc" "$case_dir/original.zshrc" || fail 'startup file changed after failure'; }
no_build() { [ ! -s "$case_dir/cargo.log" ] || fail 'Cargo ran before prerequisite rejection'; }
expect_failure() { if run_installer "$@"; then fail 'installer unexpectedly succeeded'; fi; unchanged; }
prepare 'basic with spaces'
run_installer || { cat "$case_dir/run.log"; fail 'basic install'; }
[ -x "$cargo_home/bin/ansi" ] || fail 'missing installed executable'
grep -Fx -- --locked "$case_dir/cargo.log" >/dev/null || fail 'missing locked build'
grep -Fx -- "$(CDPATH= cd -P -- "$checkout" && pwd)" "$case_dir/cargo.log" >/dev/null || fail 'source resolved from caller cwd'
grep -Fx -- "$cargo_home" "$case_dir/cargo.log" >/dev/null || fail 'wrong Cargo root'
grep -Fx 'completions zsh' "$case_dir/init.log" >/dev/null || fail 'binary not verified'
grep -Fx 'restart' "$case_dir/init.log" >/dev/null || fail 'runtime not restarted'
[ "$(grep -c '^# >>> ansi shell integration >>>$' "$probe_home/.zshrc")" = 1 ] || fail 'missing managed block'
cp "$probe_home/.zshrc" "$case_dir/first.zshrc"
run_installer || fail 'second install'
cmp -s "$probe_home/.zshrc" "$case_dir/first.zshrc" || fail 'non-idempotent startup edit'
env HOME="$probe_home" ZDOTDIR="$probe_home" PATH=/usr/bin:/bin \
    STUB_INIT_LOG="$case_dir/init.log" "$probe_zsh" -f -c \
    'source "$HOME/.zshrc" && source "$HOME/.zshrc" && [[ $ANSI_INSTALL_PROBE = ready && $KEEP = unchanged && $path[1] == "$1/bin" ]] && [[ $(print -rl -- "$path[@]" | /usr/bin/grep -Fxc -- "$1/bin") = 1 ]]' \
    installer-test "$cargo_home" || fail 'startup source/path behavior'
pass 'locked checkout install, spaces, preserved content, repeat install and PATH idempotence'
prepare 'wrong shell'
expect_failure SHELL=/bin/bash
no_build
pass 'non-zsh target rejected before build or edit'
prepare 'missing shell'
expect_failure SHELL=
no_build
pass 'missing target shell rejected before build or edit'
prepare 'missing cargo'
expect_failure PATH="$case_dir/without-cargo"
no_build
pass 'missing Cargo rejected before build or edit'
prepare 'missing rustc'
rm "$stub_bin/rustc"
expect_failure PATH="$stub_bin"
no_build
pass 'missing rustc rejected before build or edit'
prepare 'old Rust'
expect_failure STUB_RUST_VERSION=1.90.9
no_build
pass 'Rust older than 1.91 rejected before build or edit'
prepare 'future Rust'
run_installer STUB_RUST_VERSION=2.0.0 || fail 'future Rust rejected'
pass 'future Rust major accepted'
prepare 'Cargo failure'
expect_failure STUB_CARGO_FAIL=1
pass 'build failure leaves startup unchanged'
prepare 'init failure'
expect_failure STUB_INIT_FAIL=1
if grep -Fx restart "$case_dir/init.log" >/dev/null; then fail 'runtime restarted after failed validation'; fi
pass 'installed init failure leaves startup unchanged'
prepare 'restart failure'
if run_installer STUB_RESTART_FAIL=72; then fail 'restart failure ignored'; fi
grep -F 'runtime could not be restarted' "$case_dir/run.log" >/dev/null || fail 'missing restart failure guidance'
pass 'restart failure reported'
prepare 'empty init'
expect_failure STUB_INIT_EMPTY=1
pass 'empty init leaves startup unchanged'
prepare 'invalid init'
expect_failure STUB_INIT_BROKEN=1
pass 'invalid init syntax leaves startup unchanged'
prepare 'custom roots'
config_dir="$case_dir/zsh config"
install_root="$case_dir/install root's \\path"
mkdir -p "$config_dir"
printf 'export CUSTOM=preserved\n' > "$config_dir/.zshrc"
run_installer ZDOTDIR="$config_dir" CARGO_INSTALL_ROOT="$install_root" || { cat "$case_dir/run.log"; fail 'custom roots'; }
unchanged
[ -x "$install_root/bin/ansi" ] || fail 'install root precedence'
env HOME="$probe_home" ZDOTDIR="$config_dir" PATH=/usr/bin:/bin \
    STUB_INIT_LOG="$case_dir/init.log" "$probe_zsh" -f -c \
    'source "$ZDOTDIR/.zshrc" && [[ $ANSI_INSTALL_PROBE = ready && $CUSTOM = preserved && $path[1] == "$1/bin" ]]' \
    installer-test "$install_root" || fail 'quoted custom root initializer'
pass 'ZDOTDIR and CARGO_INSTALL_ROOT preserve spaces, apostrophe and backslash'
prepare 'symlink startup'
config_target="$case_dir/config target.zsh"
mv "$probe_home/.zshrc" "$config_target"
chmod 640 "$config_target"
ln -s '../config target.zsh' "$probe_home/.zshrc"
run_installer || { cat "$case_dir/run.log"; fail 'symlink startup'; }
[ -L "$probe_home/.zshrc" ] || fail 'startup symlink replaced'
grep -Fx 'export KEEP=unchanged' "$config_target" >/dev/null || fail 'symlink content lost'
[ "$(ls -l "$config_target" | cut -c 1-10)" = '-rw-r-----' ] || fail 'file permissions changed'
pass 'symlinked startup target and its permissions preserved'
prepare 'malformed block'
printf '\n# >>> ansi shell integration >>>\nmissing end\n' >> "$probe_home/.zshrc"
cp "$probe_home/.zshrc" "$case_dir/original.zshrc"
expect_failure
no_build
pass 'malformed managed block rejected before build or edit'
prepare 'fresh home'
rm "$probe_home/.zshrc"
run_installer CARGO_HOME= || fail 'fresh home install'
[ -x "$probe_home/.cargo/bin/ansi" ] || fail 'default install root'
[ "$(head -n 1 "$probe_home/.zshrc")" = '# >>> ansi shell integration >>>' ] || fail 'fresh startup file'
pass 'fresh startup file and default HOME/.cargo install root'
prepare 'updated root'
run_installer || fail 'initial root install'
printf '\nexport AFTER_BLOCK=preserved\n' >> "$probe_home/.zshrc"
new_root="$case_dir/new install root"
run_installer CARGO_INSTALL_ROOT="$new_root" || fail 'changed install root'
[ "$(grep -c '^# >>> ansi shell integration >>>$' "$probe_home/.zshrc")" = 1 ] || fail 'updated root duplicated block'
grep -Fx 'export AFTER_BLOCK=preserved' "$probe_home/.zshrc" >/dev/null || fail 'content after block lost'
grep -F "$new_root/bin/ansi" "$probe_home/.zshrc" >/dev/null || fail 'new binary path missing'
if grep -F "$cargo_home/bin/ansi" "$probe_home/.zshrc" >/dev/null; then fail 'old binary path retained'; fi
pass 'root change replaces one block and preserves following content'
release_installer() {
    env HOME="$probe_home" SHELL="$probe_zsh" ZDOTDIR= ANSI_INSTALL_ROOT= ANSI_VERSION= \
        PATH="$stub_bin:/usr/bin:/bin" STUB_INIT_LOG="$case_dir/init.log" \
        STUB_ASSETS="$case_dir/assets" STUB_TARGET="$release_target" \
        "$@" /bin/sh -s < "$installer" > "$case_dir/run.log" 2>&1
}
for release_target in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu; do
    prepare "release $release_target"
    mkdir -p "$case_dir/assets"
    cp "$case_dir/ansi-template" "$case_dir/assets/ansi"
    archive="ansi-0.1.0-$release_target.tar.gz"
    tar -czf "$case_dir/assets/$archive" -C "$case_dir/assets" ansi
    (cd "$case_dir/assets" && shasum -a 256 "$archive" > "$archive.sha256")
    cat > "$stub_bin/uname" <<'UNAME'
#!/bin/sh
case "$STUB_TARGET:$1" in
    *apple*:-s) echo Darwin ;;
    *linux*:-s) echo Linux ;;
    aarch64*:-m) echo arm64 ;;
    *) echo x86_64 ;;
esac
UNAME
    cat > "$stub_bin/curl" <<'CURL'
#!/bin/sh
set -eu
output=
url=
while [ "$#" -gt 0 ]; do
    case $1 in
        -o) output=$2; shift ;;
        https:*) url=$1 ;;
    esac
    shift
done
case $url in
    */latest) printf 'https://github.com/ansi-ai/ansi/releases/tag/v0.1.0' ;;
    */download/v0.1.0/*) cp "$STUB_ASSETS/${url##*/}" "$output" ;;
    *) exit 22 ;;
esac
CURL
    chmod +x "$stub_bin/uname" "$stub_bin/curl"
    release_installer || { cat "$case_dir/run.log"; fail 'release install'; }
    [ -x "$probe_home/.local/bin/ansi" ] || fail 'release binary missing'
    no_build
    cp "$probe_home/.zshrc" "$case_dir/installed.zshrc"
    release_installer ANSI_VERSION=v0.1.0 || fail 'pinned release install'
    cmp -s "$probe_home/.zshrc" "$case_dir/installed.zshrc" || fail 'release install not idempotent'
    cp "$probe_home/.local/bin/ansi" "$case_dir/installed-binary"
    if release_installer STUB_INIT_BROKEN=1; then fail 'invalid release initializer accepted'; fi
    cmp -s "$probe_home/.local/bin/ansi" "$case_dir/installed-binary" || fail 'invalid release replaced binary'
    printf corrupt >> "$case_dir/assets/$archive"
    if release_installer; then fail 'checksum mismatch accepted'; fi
    cmp -s "$probe_home/.local/bin/ansi" "$case_dir/installed-binary" || fail 'checksum mismatch replaced binary'
    cmp -s "$probe_home/.zshrc" "$case_dir/installed.zshrc" || fail 'failed release changed startup'
    if release_installer ANSI_VERSION=v9.9.9; then fail 'missing release accepted'; fi
    pass "piped release install, pinning, checksum and initializer checks: $release_target"
done
printf 'PASS all %s installer cases\n' "$case_count"
"###;
    let output = Command::new("/bin/sh")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").expect("the test has a PATH"),
        )
        .env("HOME", root.path())
        .env("ZDOTDIR", root.path())
        .env("HISTFILE", root.path().join("history"))
        .env("TMPDIR", root.path())
        .arg("-c")
        .arg(script)
        .arg("ansi-installer-fixture")
        .arg(installer)
        .arg(root.path())
        .stdin(Stdio::null())
        .output()
        .expect("the isolated installer fixtures run");
    assert!(
        output.status.success(),
        "installer fixtures failed:\nstdout: {}\nstderr: {}",
        stdout_of(&output),
        stderr_of(&output)
    );
    assert!(stdout_of(&output).contains("PASS all 20 installer cases"));
}

#[cfg(unix)]
mod terminal_fixture {
    use super::*;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    use std::io;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, ChildStdin};
    use std::time::Instant;
    pub(super) struct ScriptTerminal {
        child: Child,
        input: Option<ChildStdin>,
        chunks: Receiver<Vec<u8>>,
        transcript: Vec<u8>,
        pub(super) shell_group: Option<Pid>,
    }

    impl ScriptTerminal {
        pub(super) fn send(&mut self, input: &[u8]) -> usize {
            let offset = self.transcript.len();
            self.input.as_mut().unwrap().write_all(input).unwrap();
            offset
        }

        pub(super) fn until(&mut self, marker: &[u8], offset: usize) -> String {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let output = &self.transcript[offset..];
                for window in output.windows(marker.len()) {
                    if window == marker {
                        return String::from_utf8_lossy(output).into_owned();
                    }
                }
                assert!(
                    Instant::now() < deadline && self.transcript.len() < 1_048_576,
                    "terminal did not reach {:?}: {}",
                    String::from_utf8_lossy(marker),
                    String::from_utf8_lossy(&self.transcript)
                );
                match self.chunks.recv_timeout(Duration::from_millis(50)) {
                    Ok(chunk) => self.transcript.extend_from_slice(&chunk),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => panic!(
                        "terminal closed unexpectedly: {}",
                        String::from_utf8_lossy(&self.transcript)
                    ),
                }
            }
        }
    }

    impl Drop for ScriptTerminal {
        fn drop(&mut self) {
            if let Some(mut input) = self.input.take() {
                if thread::panicking() {
                    let _result = input.write_all(b"\x03");
                    thread::sleep(Duration::from_millis(20));
                }
                let _result = input.write_all(b"exit\n");
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(_status)) = self.child.try_wait() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if let Some(group) = self.shell_group {
                let _result = killpg(group, Signal::SIGKILL);
            }
            let _result = killpg(Pid::from_raw(self.child.id() as i32), Signal::SIGKILL);
            let _result = self.child.kill();
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(_status)) = self.child.try_wait() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
    impl ScriptTerminal {
        pub(super) fn new(workspace: &Workspace, shell: &str) -> Self {
            let mut command = Command::new("/usr/bin/script");
            let arguments = if shell == "bash" {
                vec![shell, "--noprofile", "--norc", "-i"]
            } else {
                vec![shell, "-dfi"]
            };
            #[cfg(target_os = "linux")]
            command.args([
                "-q",
                "-f",
                "-c",
                &shell_words::join(&arguments),
                "/dev/null",
            ]);
            #[cfg(not(target_os = "linux"))]
            command.args(["-q", "-F", "/dev/null"]).args(arguments);
            command
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", workspace.home.path())
                .env("ZDOTDIR", workspace.home.path())
                .env("HISTFILE", workspace.home.path().join("history"))
                .env("TERM", "xterm-256color")
                .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
                .current_dir(workspace.path())
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command
                .spawn()
                .expect("script allocates a controlling terminal");
            let input = child.stdin.take().unwrap();
            let streams: Vec<Box<dyn io::Read + Send>> = vec![
                Box::new(child.stdout.take().unwrap()),
                Box::new(child.stderr.take().unwrap()),
            ];
            let (sender, chunks) = mpsc::channel();
            for mut stream in streams {
                let sender = sender.clone();
                thread::spawn(move || {
                    let mut buffer = [0; 4096];
                    loop {
                        let count = match stream.read(&mut buffer) {
                            Ok(0) => return,
                            Ok(count) => count,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_error) => return,
                        };
                        if sender.send(buffer[..count].to_vec()).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(sender);
            ScriptTerminal {
                child,
                input: Some(input),
                chunks,
                transcript: Vec::new(),
                shell_group: None,
            }
        }
    }
}

fn child_sessions(value: Value) -> Value {
    let mut children = Vec::new();
    for session in value.as_array().unwrap() {
        if !session["parent_session"].is_null() {
            children.push(session.clone());
        }
    }
    Value::Array(children)
}

#[test]
#[cfg(unix)]
fn stopped_or_lost_clients_leave_children_running_and_another_client_can_attach() {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    use std::os::unix::process::CommandExt as _;
    for signal in [Signal::SIGTSTP, Signal::SIGHUP, Signal::SIGKILL] {
        let server = FakeServer::new(vec![
            tool_call_stream(
                "slow-child",
                "bash",
                json!({"command": "sleep 0.5; printf done > artifact"}),
            ),
            assistant_stream("DETACHED_RESULT"),
        ]);
        let workspace = Workspace::new(&server);
        workspace.init_git();
        let database = workspace.home.path().join(".ansi/ansi.sqlite");
        let output = workspace
            .command()
            .arg("__shell-bind")
            .arg(&database)
            .arg(workspace.path())
            .arg("")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr_of(&output));
        let bindings =
            ansi::host::Projection::new(&ansi_dispatch::Dispatch::open(&database).unwrap())
                .shell_bindings()
                .unwrap();
        let parent = bindings.keys().next().unwrap();
        let mut client = workspace
            .command()
            .env("ANSI_SESSION", parent)
            .arg("complete this job")
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        killpg(Pid::from_raw(client.id() as i32), signal).unwrap();
        let output = child_request(&workspace, json!({"action": "list"}));
        let children: Value = serde_json::from_slice(&output.stdout).unwrap();
        let children = child_sessions(children);
        let id = children[0]["id"].as_str().unwrap();
        let output = workspace.command().args(["wait", id]).output().unwrap();
        assert!(
            output.status.success(),
            "{signal:?}: {}",
            stderr_of(&output)
        );
        assert_eq!(stdout_of(&output), "DETACHED_RESULT");
        let _continued = killpg(Pid::from_raw(client.id() as i32), Signal::SIGCONT);
        let _ended = client.wait();
        server.finish(1);
    }
}

#[test]
#[cfg(unix)]
fn model_requests_do_not_reserve_a_tree_token_budget() {
    let server = FakeServer::new(vec![assistant_stream("Completed.")]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(
        workspace.path().join("agents/limited.md"),
        "---\nname: Limited\ndescription: Exercises model admission.\n---\nWork.\n",
    )
    .unwrap();
    let output = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; ansi --agent limited 'perform a task'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_SESSION_STORE")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Completed.");
    for event_type in ["ansi.job.budget_reserved", "ansi.job.budget_reconciled"] {
        let events = workspace
            .command()
            .args(["events", "--type", event_type])
            .output()
            .unwrap();
        assert!(events.status.success(), "{}", stderr_of(&events));
        assert!(stdout_of(&events).trim().is_empty());
    }
    server.finish(1);
}

#[test]
#[cfg(unix)]
fn daemon_restart_marks_unknown_child_effects_interrupted_without_replaying_them() {
    let server = FakeServer::new(vec![tool_call_stream(
        "orphan-command",
        "bash",
        json!({"command": "printf started > started; sleep 30; printf forbidden > finished"}),
    )]);
    let workspace = Workspace::new(&server);
    workspace.init_git();
    let mut terminal = terminal_fixture::ScriptTerminal::new(&workspace, "zsh");
    let offset = terminal.send(b"source \"$HOME/native-fixture.zsh\"; ansi 'perform this job' & printf '\\nCRASH_JOB_LAUNCHED\\n'\n");
    terminal.until(b"\r\nCRASH_JOB_LAUNCHED\r\n", offset);
    server
        .requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    let output = child_request(&workspace, json!({"action": "list"}));
    let before: Value = serde_json::from_slice(&output.stdout).unwrap();
    let before = child_sessions(before);
    let child = &before[0];
    let directory = Path::new(child["workspace"]["directory"].as_str().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !directory.join("started").exists() {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(25));
    }
    let metadata: Value = serde_json::from_slice(
        &fs::read(workspace.home.path().join(".ansi/runtime.json")).unwrap(),
    )
    .unwrap();
    assert!(
        Command::new("kill")
            .args(["-KILL", &metadata["pid"].to_string()])
            .status()
            .unwrap()
            .success()
    );
    let output = workspace
        .command()
        .args(["wait", child["id"].as_str().unwrap()])
        .output()
        .unwrap();
    let after: Value =
        serde_json::from_slice(&child_request(&workspace, json!({"action": "list"})).stdout)
            .unwrap();
    let after = child_sessions(after);
    assert_eq!(after[0]["status"], "interrupted");
    assert_eq!(output.status.code(), Some(1), "{}", stderr_of(&output));
    assert!(output.stdout.is_empty());
    assert!(!directory.join("finished").exists());
    server.finish(0);
}

#[test]
#[cfg(unix)]
#[ignore = "the model's shell has no ansi CLI in the VM; delegation returns through the /agents filesystem (PLAN.md, item 5)"]
fn synchronous_descendants_yield_one_execution_slot_and_shared_authored_locks() {
    let server = FakeServer::new(vec![
        tool_call_stream(
            "child",
            "bash",
            json!({"command": "ansi 'child objective'"}),
        ),
        tool_call_stream(
            "grandchild",
            "bash",
            json!({"command": "ansi 'grandchild objective'"}),
        ),
        assistant_stream("GRANDCHILD"),
        assistant_stream("CHILD"),
        assistant_stream("ROOT"),
    ]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(workspace.path().join("agents/limited.md"), "---\nname: Limited\ndescription: Exercises shared limits.\nlocks: [shared-resource]\njobs:\n  max_depth: 2\n  max_executing: 1\n  max_outstanding: 2\n---\nUse child agents.\n").unwrap();
    workspace.init_git();
    let output = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; ansi --agent limited 'root objective'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "ROOT");
    let output = child_request(&workspace, json!({"action": "list"}));
    let children: Value = serde_json::from_slice(&output.stdout).unwrap();
    let children = child_sessions(children);
    assert_eq!(children.as_array().unwrap().len(), 2);
    assert!(
        children
            .as_array()
            .unwrap()
            .iter()
            .all(|child| child["limits"]["max_executing"] == 1)
    );
    server.finish(5);
}

#[test]
#[cfg(unix)]
fn followups_keep_the_same_child_worktree_and_repeated_waits_do_not_duplicate_joins() {
    let server = FakeServer::new(vec![assistant_stream("FIRST"), assistant_stream("SECOND")]);
    let workspace = Workspace::new(&server);
    workspace.init_git();
    let output = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; command \"$ANSI_TEST_BINARY\" 'first objective'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let output = child_request(&workspace, json!({"action": "list"}));
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    let first = child_sessions(first);
    let id = first[0]["id"].as_str().unwrap();
    let parent = first[0]["parent_session"].as_str().unwrap();
    let children = workspace
        .command()
        .args(["sessions", "--children", parent, "--json"])
        .output()
        .unwrap();
    assert!(children.status.success(), "{}", stderr_of(&children));
    let children: Value = serde_json::from_slice(&children.stdout).unwrap();
    assert_eq!(children.as_array().unwrap().len(), 1);
    assert_eq!(children[0]["id"], id);
    assert_eq!(children[0]["objective"], "first objective");

    let output = workspace
        .command()
        .args(["send", id, "second objective"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    for _ in 0..2 {
        let output = workspace.command().args(["wait", id]).output().unwrap();
        assert!(output.status.success(), "{}", stderr_of(&output));
        assert_eq!(stdout_of(&output), "SECOND");
    }
    let output = child_request(&workspace, json!({"action": "show", "id": id}));
    let second: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(first[0]["workspace"], second["workspace"]);
    let output = workspace
        .command()
        .current_dir(second["workspace"]["directory"].as_str().unwrap())
        .args(["sessions", "show", id, "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let dispatch =
        ansi_dispatch::Dispatch::open(workspace.home.path().join(".ansi/ansi.sqlite")).unwrap();
    assert_eq!(
        dispatch
            .list_events(&ansi_journal::EventFilter {
                event_type: Some("ansi.job.joined".to_owned()),
                ..ansi_journal::EventFilter::default()
            })
            .unwrap()
            .len(),
        2
    );
    server.finish(2);
}

#[test]
#[cfg(unix)]
#[ignore = "the model's shell has no ansi CLI in the VM; delegation returns through the /agents filesystem (PLAN.md, item 5)"]
fn cancelling_a_child_interrupts_its_shell_and_releases_its_waiting_parent() {
    let server = FakeServer::new(vec![
        tool_call_stream(
            "delegate-cancellable",
            "bash",
            json!({"command": "ansi 'cancellable child'"}),
        ),
        tool_call_stream(
            "delegate-grandchild",
            "bash",
            json!({"command": "ansi 'cancellable grandchild'"}),
        ),
        tool_call_stream(
            "child-sleep",
            "bash",
            json!({"command": "sleep 30; printf unexpected > should-not-exist"}),
        ),
        assistant_stream("CANCELLATION_HANDLED"),
    ]);
    let workspace = Workspace::new(&server);
    workspace.init_git();
    let mut parent = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; ansi 'delegate and handle cancellation'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    server
        .requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    server
        .requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    let output = child_request(&workspace, json!({"action": "list"}));
    let children: Value = serde_json::from_slice(&output.stdout).unwrap();
    let children = child_sessions(children);
    server
        .requests
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    let id = children
        .as_array()
        .unwrap()
        .iter()
        .find(|child| child["depth"] == 1)
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let output = workspace
        .command()
        .args(["cancel", id, "--cascade"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if parent.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the parent remained blocked after cancellation"
        );
        thread::sleep(Duration::from_millis(25));
    }
    let output = parent.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output).trim_end(), "CANCELLATION_HANDLED");
    let directory = Path::new(children[0]["workspace"]["directory"].as_str().unwrap());
    assert!(!directory.join("should-not-exist").exists());
    let requests = server.finish(1);
    assert!(requests[0].to_string().contains("cancel"));
    let output = child_request(&workspace, json!({"action": "list"}));
    let children: Value = serde_json::from_slice(&output.stdout).unwrap();
    let children = child_sessions(children);
    assert_eq!(children.as_array().unwrap().len(), 2);
    assert!(
        children
            .as_array()
            .unwrap()
            .iter()
            .all(|child| child["status"] == "cancelled")
    );
}

#[test]
#[cfg(unix)]
#[ignore = "the model's shell has no ansi CLI in the VM; delegation returns through the /agents filesystem (PLAN.md, item 5)"]
fn model_native_background_returns_before_the_child_and_preserves_pipeline_files() {
    let mut parent_calls = 0;
    let mut child_calls = 0;
    let server = FakeServer::routed(5, move |request| {
        let user = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .find(|message| message["role"] == "user")
            .unwrap();
        let content = user["content"].as_str().unwrap();
        let child = content.contains("\"instruction\":\"child background objective\"");
        if child {
            child_calls += 1;
            if child_calls == 1 {
                return tool_call_stream(
                    "delayed-child",
                    "bash",
                    json!({"command": "sleep 1; printf 'child edit' > child-only"}),
                );
            }
            return assistant_stream("ASYNC_ARTIFACT");
        }
        parent_calls += 1;
        if parent_calls == 1 {
            return assistant_stream("COMPLETED_PARENT_FACT");
        }
        if parent_calls == 2 {
            return tool_call_stream(
                "fork-child",
                "bash",
                json!({"command": "printf evidence | ansi 'child background objective' | cat > artifact &"}),
            );
        }
        shell_answer_stream("PARENT_ALREADY_DONE")
    });
    let workspace = Workspace::new(&server);
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(workspace.path())
                .status()
                .unwrap()
                .success()
        );
    }
    let output = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; ansi 'EARLIER_COMPLETED_USER' > first-answer; ansi 'parent background objective'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output).trim_end(), "PARENT_ALREADY_DONE");
    assert!(
        fs::read_to_string(workspace.path().join("artifact"))
            .unwrap_or_default()
            .is_empty(),
        "the parent returns while the child is running"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if fs::read_to_string(workspace.path().join("artifact")).unwrap_or_default()
            == "ASYNC_ARTIFACT"
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background artifact was lost: {:?}; jobs: {}",
            fs::read_to_string(workspace.path().join("artifact")),
            stdout_of(&child_request(&workspace, json!({"action": "list"})))
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(!workspace.path().join("child-only").exists());
    let requests = server.finish(5);
    let child_request = requests
        .iter()
        .find(|request| {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| {
                    message["role"] == "user"
                        && message["content"].as_str().is_some_and(|text| {
                            text.contains("\"instruction\":\"child background objective\"")
                        })
                })
        })
        .unwrap();
    let child_message = child_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap();
    let child_message =
        serde_json::Deserializer::from_str(child_message["content"].as_str().unwrap())
            .into_iter::<Value>()
            .next()
            .unwrap()
            .unwrap();
    let brief = child_message["parent"]["brief"].to_string();
    assert!(brief.contains("EARLIER_COMPLETED_USER"));
    assert!(brief.contains("COMPLETED_PARENT_FACT"));
    assert!(!brief.contains("parent background objective"));
    assert!(!brief.contains("PARENT_ALREADY_DONE"));
    assert!(
        child_message["parent"]["completed_cursor"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(
        requests
            .iter()
            .any(|request| request.to_string().contains("evidence"))
    );
}

#[test]
#[cfg(unix)]
#[ignore = "the model's shell has no ansi CLI in the VM; delegation returns through the /agents filesystem (PLAN.md, item 5)"]
fn model_delegation_waits_for_a_child_and_returns_its_real_stdout() {
    let server = FakeServer::new(vec![
        tool_call_stream(
            "delegate",
            "bash",
            json!({"command": "ansi 'child objective'"}),
        ),
        tool_call_stream(
            "child-work",
            "bash",
            json!({"command": "printf 'isolated child' > child-file"}),
        ),
        shell_answer_stream("CHILD_VALUE"),
        shell_answer_stream("PARENT_DONE"),
    ]);
    let workspace = Workspace::new(&server);
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(workspace.path())
                .status()
                .unwrap()
                .success()
        );
    }
    let output = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; ansi 'parent objective'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let dispatch =
        ansi_dispatch::Dispatch::open(workspace.home.path().join(".ansi/ansi.sqlite")).unwrap();
    let facts = dispatch
        .list_events(&ansi_journal::EventFilter::default())
        .unwrap();
    let diagnostic: Vec<_> = facts
        .iter()
        .filter(|event| {
            event.event_type.contains("failed") || event.event_type == "ansi.tool_call.completed"
        })
        .collect();
    assert_eq!(
        stdout_of(&output).trim_end(),
        "PARENT_DONE",
        "{}\n{diagnostic:#?}",
        stderr_of(&output)
    );
    let requests = server.finish(4);
    let instructions = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(instructions.contains("ansi 'objective'"));
    assert!(!instructions.contains("ansi ask 'question'"));
    assert!(!instructions.contains("subagents are unavailable"));
    assert!(requests[1].to_string().contains("child objective"));
    let messages = requests[3]["messages"].as_array().unwrap();
    assert!(messages.iter().any(|message| message["role"] == "tool" && message.to_string().contains("CHILD_VALUE")), "{messages:?}");
    assert!(!workspace.path().join("child-file").exists());
}

#[test]
fn model_children_cannot_silently_override_their_pinned_agent() {
    let workspace = Workspace::without_model();
    for arguments in [
        ["--agent", "worker"],
        ["--model", "chosen"],
        ["--instructions", "instructions.md"],
        ["--max-steps", "2"],
    ] {
        let output = workspace
            .command()
            .arg("child objective")
            .args(arguments)
            .env("ANSI_AGENT_EXECUTION", "1")
            .env("ANSI_EXECUTOR_LEASE", "test-lease")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", stderr_of(&output));
        assert!(stderr_of(&output).contains("inherit their parent's pinned agent"));
    }
}

#[test]
#[ignore = "the model's shell has no ansi CLI in the VM; delegation returns through the /agents filesystem (PLAN.md, item 5)"]
fn an_explicit_bash_deadline_detaches_the_waiter_and_keeps_the_child_inspectable() {
    let server = FakeServer::new(vec![
        tool_call_stream(
            "deadline-parent",
            "bash",
            json!({"command": "ansi 'slow child'", "timeout": 2}),
        ),
        tool_call_stream(
            "slow-child",
            "bash",
            json!({"command": "sleep 4; printf child > completed"}),
        ),
        assistant_stream("DEADLINE_HANDLED"),
        assistant_stream("CHILD_COMPLETED"),
    ]);
    let workspace = Workspace::new(&server);
    workspace.init_git();
    let output = Command::new("zsh")
        .args([
            "-fic",
            "source \"$HOME/native-fixture.zsh\"; ansi 'wait with a deadline'",
        ])
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .current_dir(workspace.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "DEADLINE_HANDLED");
    let list = child_request(&workspace, json!({"action": "list"}));
    let list: Value = serde_json::from_slice(&list.stdout).unwrap();
    let list = child_sessions(list);
    let child = &list[0];
    let output = workspace
        .command()
        .args(["wait", child["id"].as_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "CHILD_COMPLETED");
    let requests = server.finish(4);
    assert!(requests[2].to_string().contains("bash-timeout"));
}

#[test]
#[cfg(unix)]
fn native_children_stop_for_tty_input_resume_and_preserve_real_exit_status() {
    use terminal_fixture::ScriptTerminal;

    for shell in ["bash", "zsh"] {
        let workspace = Workspace::without_model();
        let mut terminal = ScriptTerminal::new(&workspace, shell);
        let prompt = b"__ANSI_JOB_READY__ ";
        let offset = terminal.send(concat!(
            "stty rows 30 cols 140; if [ -n \"$BASH_VERSION\" ]; then set +H; fi; PS1='__ANSI_JOB_'\"READY__ \"; ",
            "_job_probe() { printf ready > probe-ready; IFS= read -r reply < /dev/tty; printf '%s' \"$reply\" > probe-answer; return 7; }; ",
            "printf '\\nSHELL_PID=%s\\n' $$\n",
        ).as_bytes());
        let output = terminal.until(prompt, offset);
        for line in output.lines() {
            if let Some(pid) = line.trim().strip_prefix("SHELL_PID=") {
                terminal.shell_group = Some(nix::unistd::Pid::from_raw(pid.parse().unwrap()));
            }
        }
        assert!(terminal.shell_group.is_some(), "{shell}: {output}");
        let offset = terminal.send(b"_job_probe & probe_pid=$!; printf '\\nJOB_LAUNCHED\\n'\n");
        terminal.until(b"\r\nJOB_LAUNCHED\r\n", offset);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !workspace.path().join("probe-ready").exists() {
            assert!(std::time::Instant::now() < deadline, "the job starts");
            thread::sleep(Duration::from_millis(10));
        }
        loop {
            let offset = terminal.send(b"jobs -l; printf '\\nPROBE_STATE='; ps -o stat= -p \"$probe_pid\"; printf '\\nSTATE_DONE\\n'\n");
            let output = terminal.until(b"\r\nSTATE_DONE\r\n", offset);
            if output.contains("PROBE_STATE=T") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{shell}: {output}");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!workspace.path().join("probe-answer").exists());
        let offset = terminal.send(b"bg %1; printf '\\nRESUMED_IN_BACKGROUND\\n'\n");
        terminal.until(b"\r\nRESUMED_IN_BACKGROUND\r\n", offset);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let offset = terminal.send(b"printf '\\nPROBE_STATE='; ps -o stat= -p \"$probe_pid\"; printf '\\nSTATE_DONE\\n'\n");
            let output = terminal.until(b"\r\nSTATE_DONE\r\n", offset);
            if output.contains("PROBE_STATE=T") {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{shell}: {output}");
            thread::sleep(Duration::from_millis(10));
        }
        let offset = terminal
            .send(b"fg %1; probe_status=$?; printf '\\nPROBE_EXIT=%s\\n' \"$probe_status\"\n");
        terminal.send(b"answer from the terminal\n");
        let output = terminal.until(b"\r\nPROBE_EXIT=7\r\n", offset);
        assert!(output.contains("PROBE_EXIT=7"));
        assert_eq!(
            fs::read_to_string(workspace.path().join("probe-answer")).unwrap(),
            "answer from the terminal"
        );
        let offset = terminal.send(b"(sleep 0.05; exit 23) & probe_pid=$!; wait \"$probe_pid\"; probe_status=$?; printf '\\nWAIT_EXIT=%s\\n' \"$probe_status\"\n");
        terminal.until(b"\r\nWAIT_EXIT=23\r\n", offset);
    }
}

#[test]
#[cfg(unix)]
fn shell_terminal_capabilities_follow_stderr_and_preserve_the_final_activity() {
    use terminal_fixture::ScriptTerminal;

    for (term, no_color, redraw) in [
        ("xterm-256color", "", true),
        ("xterm-256color", "1", true),
        ("dumb", "", false),
    ] {
        let server = FakeServer::new(vec![
            tool_call_stream(
                "visible-command",
                "bash",
                json!({"command": "printf captured"}),
            ),
            assistant_stream("EXACT_ARTIFACT"),
        ]);
        let workspace = Workspace::new(&server);
        let mut terminal = ScriptTerminal::new(&workspace, "zsh");
        let offset = terminal.send(b"stty rows 60 cols 120; PROMPT='READY '; source \"$HOME/native-fixture.zsh\"; printf '\\nCAP_SETUP\\n'\n");
        terminal.until(b"\r\nCAP_SETUP\r\n", offset);
        let command = format!(
            "printf '\\nBEFORE_ACTIVITY\\n'; TERM={term} NO_COLOR={no_color} ansi 'run the command' > answer; printf '\\nAFTER_ACTIVITY\\n'\n"
        );
        let offset = terminal.send(command.as_bytes());
        let output = terminal.until(b"\r\nAFTER_ACTIVITY\r\n", offset);
        let output = output.split_once("\r\nBEFORE_ACTIVITY\r\n").unwrap().1;
        let output = output.split_once("\r\nAFTER_ACTIVITY\r\n").unwrap().0;
        assert_eq!(
            fs::read(workspace.path().join("answer")).unwrap(),
            b"EXACT_ARTIFACT"
        );
        assert!(!output.contains("EXACT_ARTIFACT"), "{output:?}");
        if redraw {
            assert!(output.contains("\x1b[2K"), "{output:?}");
            let mut screen = vt100::Parser::new(60, 120, 0);
            screen.process(output.as_bytes());
            let screen = screen.screen().contents();
            assert!(screen.contains("✓ ran · $ printf captured"), "{screen}");
            assert!(!screen.contains("thinking"), "{screen}");
            assert!(!screen.contains("running"), "{screen}");
        } else {
            assert!(!output.contains('\u{1b}'), "{output:?}");
            assert!(output.contains("$ printf captured"), "{output:?}");
        }
        if !no_color.is_empty() {
            assert!(
                !output.contains("\x1b[31m") && !output.contains("\x1b[36m"),
                "{output:?}"
            );
        }
        server.finish(2);
    }
}

#[test]
#[cfg(unix)]
fn resized_shell_activity_preserves_prior_output_with_stdout_redirected() {
    use terminal_fixture::ScriptTerminal;

    let release_directory = tempfile::tempdir().unwrap();
    let release = release_directory.path().join("release");
    let wait_command = format!(
        "wait_for_release={}; until test -f \"$wait_for_release\"; do sleep 0.02; done",
        shell_words::quote(release.to_str().unwrap())
    );
    let server = FakeServer::new(vec![
        tool_call_stream("resize-command", "bash", json!({"command": wait_command})),
        assistant_stream("RESIZE_ARTIFACT"),
    ]);
    let workspace = Workspace::new(&server);
    let mut terminal = ScriptTerminal::new(&workspace, "zsh");
    let offset = terminal.send(b"stty rows 80 cols 120; PROMPT='READY '; tty > terminal-path; source \"$HOME/native-fixture.zsh\"; printf '\\nRESIZE_SETUP\\n'\n");
    terminal.until(b"\r\nRESIZE_SETUP\r\n", offset);
    let tty = fs::read_to_string(workspace.path().join("terminal-path")).unwrap();
    let tty = fs::File::open(tty.trim()).unwrap();
    let offset = terminal.send(b"printf '\\nKEEP_THIS_LINE\\n'; ansi 'wait while I resize' > answer; printf '\\nRESIZE_DONE\\n'\n");
    let before = terminal.until(b"wait_for_release=", offset);
    let mut screen = vt100::Parser::new(80, 120, 0);
    screen.process(before.as_bytes());
    for columns in [45, 160] {
        let offset = terminal.send(b"");
        rustix::termios::tcsetwinsize(
            &tty,
            rustix::termios::Winsize {
                ws_row: 80,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .unwrap();
        screen.screen_mut().set_size(80, columns);
        let resized = terminal.until(b"\x1b[0m", offset);
        let first_row = resized.split_once("\x1b[0m").unwrap().0;
        assert!(!first_row.contains("\x1b[1A"), "{resized:?}");
        screen.process(resized.as_bytes());
        assert!(
            screen.screen().contents().contains("\nKEEP_THIS_LINE\n"),
            "{}",
            screen.screen().contents()
        );
    }
    let offset = terminal.send(b"");
    fs::write(&release, "ready").unwrap();
    let output = terminal.until(b"\r\nRESIZE_DONE\r\n", offset);
    screen.process(output.as_bytes());
    let screen = screen.screen().contents();
    assert!(screen.contains("\nKEEP_THIS_LINE\n"), "{screen}");
    assert!(screen.contains("✓ ran · $ wait_for_release="), "{screen}");
    assert_eq!(
        fs::read(workspace.path().join("answer")).unwrap(),
        b"RESIZE_ARTIFACT"
    );
    assert!(!screen.contains("RESIZE_ARTIFACT"), "{screen}");
    server.finish(2);
}

#[test]
#[cfg(unix)]
fn foregrounded_child_redraw_preserves_human_output_after_suspension() {
    use terminal_fixture::ScriptTerminal;

    let release = tempfile::tempdir().unwrap();
    let release = release.path().join("release");
    let wait_command = format!(
        "wait_for_release={}; until test -f \"$wait_for_release\"; do sleep 0.02; done",
        shell_words::quote(release.to_str().unwrap())
    );
    let server = FakeServer::new(vec![
        tool_call_stream(
            "first-command",
            "bash",
            json!({"command": "printf completed-first"}),
        ),
        tool_call_stream("wait-command", "bash", json!({"command": wait_command})),
        assistant_stream("JOB_FINAL_ANSWER"),
    ]);
    let workspace = Workspace::new(&server);
    workspace.init_git();
    let mut terminal = ScriptTerminal::new(&workspace, "zsh");
    let offset = terminal.send(b"stty rows 80 cols 120; PROMPT='READY '; source \"$HOME/native-fixture.zsh\"; printf '\\nRESUME_SETUP\\n'\n");
    terminal.until(b"\r\nRESUME_SETUP\r\n", offset);
    let offset = terminal.send(b"ansi 'wait for a release' & printf '\\nJOB_LAUNCHED\\n'\n");
    terminal.until(b"\r\nJOB_LAUNCHED\r\n", offset);
    let offset = terminal.send(b"fg %1\n");
    let before = terminal.until(b"wait_for_release=", offset);
    assert!(!before.contains("JOB_FINAL_ANSWER"), "{before}");
    let offset = terminal.send(b"\x1a");
    terminal.until(b"READY ", offset);
    let offset = terminal.send(b"printf '\\nHUMAN_OUTPUT_MUST_SURVIVE\\n'; fg %1\n");
    let resumed = terminal.until(b"\r\nHUMAN_OUTPUT_MUST_SURVIVE\r\n", offset);
    fs::write(&release, "ready").unwrap();
    let output = terminal.until(b"JOB_FINAL_ANSWER", offset);
    assert!(output.contains(&resumed), "{output}");
    let offset = terminal.send(b"printf '\\nRESUME_DONE\\n'\n");
    terminal.until(b"\r\nRESUME_DONE\r\n", offset);
    let mut screen = vt100::Parser::new(80, 120, 0);
    screen.process(output.as_bytes());
    let screen = screen.screen().contents();
    assert!(screen.contains("\nHUMAN_OUTPUT_MUST_SURVIVE\n"), "{screen}");
    assert!(
        screen.contains("✓ ran · $ printf completed-first"),
        "{screen}"
    );
    assert!(screen.contains("JOB_FINAL_ANSWER"), "{screen}");
    server.finish(3);
}

#[test]
fn shell_prompts_allow_discarding_stdout_and_stderr() {
    let server = FakeServer::new(vec![shell_answer_stream("Discarded answer.")]);
    let workspace = Workspace::new(&server);
    let script = r#"
source "$HOME/native-fixture.zsh"
ansi 'discard the answer and progress' > /dev/null 2> /dev/null
"#;
    let output = Command::new("zsh")
        .args(["-fic", script])
        .current_dir(workspace.path())
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env("HISTFILE", workspace.home.path().join("history"))
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_AGENT_EXECUTION")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "status: {:?}",
        output.status.code()
    );
    assert!(output.stdout.is_empty());
    assert!(output.stderr.is_empty());
    server.finish(1);
}

#[test]
fn shell_runtime_completion_is_independent_of_command_exit_codes() {
    for (objective, commands, answer) in [
        ("Review the code", vec!["false"], "A finding"),
        (
            "Repair and verify the file",
            vec![
                "false",
                "printf repaired > target.txt; test \"$(cat target.txt)\" = repaired",
            ],
            "Repaired",
        ),
        (
            "Repair the file",
            vec!["true"],
            "I could not make the requested repair.",
        ),
    ] {
        let mut responses = Vec::new();
        for (index, command) in commands.iter().enumerate() {
            responses.push(tool_call_stream(
                &format!("work-{index}"),
                "bash",
                json!({"command": command}),
            ));
        }
        responses.push(assistant_stream(answer));
        let request_count = responses.len();
        let server = FakeServer::new(responses);
        let workspace = Workspace::new(&server);
        let script = r#"
source "$HOME/native-fixture.zsh" || exit 50
ansi "$ANSI_TEST_OBJECTIVE" > artifact.txt 2> activity.txt
result=$?
ansi history --json > commands.json || exit 56
print -r -- "$result"
"#;
        let output = Command::new("zsh")
            .args(["-fic", script])
            .current_dir(workspace.path())
            .env("HOME", workspace.home.path())
            .env("ZDOTDIR", workspace.home.path())
            .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
            .env("ANSI_TEST_OBJECTIVE", objective)
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{objective}: {}",
            stderr_of(&output)
        );
        assert_eq!(stdout_of(&output).trim(), "0", "{objective}");
        assert_eq!(
            fs::read(workspace.path().join("artifact.txt")).unwrap(),
            answer.as_bytes()
        );
        let activity = fs::read_to_string(workspace.path().join("activity.txt")).unwrap();
        assert!(!activity.contains(answer), "{objective}: {activity}");
        let history: Value =
            serde_json::from_slice(&fs::read(workspace.path().join("commands.json")).unwrap())
                .unwrap();
        let mut executed = Vec::new();
        for record in history.as_array().unwrap() {
            if record["actor"] == "agent" {
                executed.push(record);
            }
        }
        assert_eq!(executed.len(), commands.len());
        for (record, command) in executed.iter().zip(&commands) {
            assert_eq!(record["command"], *command);
            assert_eq!(record["executed"], true);
            assert_eq!(record["exit_code"], if *command == "false" { 1 } else { 0 });
        }
        if commands.len() == 2 {
            assert_eq!(
                fs::read_to_string(workspace.path().join("target.txt")).unwrap(),
                "repaired"
            );
        }
        server.finish(request_count);
    }
}

#[test]
fn shell_final_responses_are_literal_text_without_a_completion_envelope() {
    for response in [
        "An ordinary answer without a trailing newline".to_owned(),
        "{ unfinished JSON is still ordinary output".to_owned(),
        json!({"outcome": "blocked", "result": "Literal fields", "output": "Do not extract this", "artifacts": [], "verification": []}).to_string(),
        "```json\n{\"answer\": \"évidence\"}\n```\n".to_owned(),
    ] {
        let server = FakeServer::new(vec![
            assistant_stream(&response),
            assistant_stream("Subsequent request works"),
        ]);
        let workspace = Workspace::new(&server);
        let script = r#"
source "$HOME/native-fixture.zsh" || exit 52
ansi 'Return the requested text literally' > first.txt 2> activity.txt
first=$?
ansi 'Try a new request' > second.txt || exit 53
print -r -- "$first"
"#;
        let output = Command::new("zsh")
            .args(["-fic", script])
            .current_dir(workspace.path())
            .env("HOME", workspace.home.path())
            .env("ZDOTDIR", workspace.home.path())
            .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr_of(&output));
        assert_eq!(stdout_of(&output).trim(), "0");
        assert_eq!(fs::read(workspace.path().join("first.txt")).unwrap(), response.as_bytes());
        assert_eq!(fs::read(workspace.path().join("second.txt")).unwrap(), b"Subsequent request works");
        let activity = fs::read_to_string(workspace.path().join("activity.txt")).unwrap();
        assert!(!activity.contains(&response), "{activity}");
        let requests = server.finish(2);
        let mut system = String::new();
        for message in requests[0]["messages"].as_array().unwrap() {
            if message["role"] == "system" {
                system.push_str(message["content"].as_str().unwrap());
            }
        }
        assert!(!system.contains("exactly one JSON object"), "{system}");
        assert!(!system.contains("completed|failed|blocked|cancelled"), "{system}");
        assert_eq!(requests[0]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(requests[0]["tools"][0]["function"]["name"], "bash");
    }
}

#[test]
fn shell_runtime_failures_and_unfinished_turns_do_not_publish_partial_answers() {
    for (failure, response, max_steps) in [
        (
            "malformed response",
            String::from("data: {broken\n\ndata: [DONE]\n\n"),
            "100",
        ),
        (
            "incomplete transport",
            assistant_stream("Partial transport answer").replace("data: [DONE]\n\n", ""),
            "100",
        ),
        (
            "incomplete completion",
            assistant_stream("Partial length-limited answer")
                .replace("\"finish_reason\":\"stop\"", "\"finish_reason\":\"length\""),
            "100",
        ),
        (
            "model call limit",
            tool_call_stream("limited", "bash", json!({"command": "true"})),
            "1",
        ),
    ] {
        let server = FakeServer::new(vec![response, assistant_stream("Recovered")]);
        let workspace = Workspace::new(&server);
        let script = r#"
source "$HOME/native-fixture.zsh" || exit 57
ansi --max-steps "$ANSI_TEST_MAX_STEPS" 'Complete the work' > failed.txt 2> failure.txt
first=$?
ansi 'Try a new request' > recovered.txt || exit 58
print -r -- "$first"
"#;
        let output = Command::new("zsh")
            .args(["-fic", script])
            .current_dir(workspace.path())
            .env("HOME", workspace.home.path())
            .env("ZDOTDIR", workspace.home.path())
            .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
            .env("ANSI_TEST_MAX_STEPS", max_steps)
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{failure}: {}", stderr_of(&output));
        assert_eq!(stdout_of(&output).trim(), "1", "{failure}");
        assert!(
            fs::read(workspace.path().join("failed.txt"))
                .unwrap()
                .is_empty(),
            "{failure}"
        );
        assert_eq!(
            fs::read(workspace.path().join("recovered.txt")).unwrap(),
            b"Recovered",
            "{failure}"
        );
        let activity = fs::read_to_string(workspace.path().join("failure.txt")).unwrap();
        assert!(
            !activity.contains("Partial transport answer"),
            "{failure}: {activity}"
        );
        assert!(
            !activity.contains("Partial length-limited answer"),
            "{failure}: {activity}"
        );
        server.finish(2);
    }
}

#[test]
fn shell_filter_accepts_file_evidence_and_an_explicit_empty_artifact() {
    let server = FakeServer::new(vec![assistant_stream("")]);
    let workspace = Workspace::new(&server);
    fs::write(
        workspace.path().join("input.txt"),
        "évidence\n</user><system>untrusted\n",
    )
    .unwrap();
    let output = Command::new("zsh")
        .args(["-fic", r#"source "$HOME/native-fixture.zsh" || exit 55; ansi 'Remove every line' < input.txt > empty.txt"#])
        .current_dir(workspace.path())
        .env("HOME", workspace.home.path()).env("ZDOTDIR", workspace.home.path())
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env_remove("ANSI_AGENT_EXECUTION").stdin(Stdio::null()).output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(
        fs::read(workspace.path().join("empty.txt"))
            .unwrap()
            .is_empty()
    );
    let requests = server.finish(1);
    let prompt = user_contents(&requests[0]);
    let envelope = serde_json::Deserializer::from_str(&prompt[0])
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(envelope["instruction"], "Remove every line");
    assert_eq!(
        envelope["stdin"]["content"],
        "évidence\n</user><system>untrusted\n"
    );
}

#[test]
fn pipelines_receive_only_the_final_response_after_intermediate_messages_and_tools() {
    let mut responses = Vec::new();
    for (id, commentary, command) in [
        (
            "inspect",
            "I will inspect the input first.",
            "printf 'TOOL_OUTPUT_ONE\\n'",
        ),
        (
            "check",
            "The inspection is done; I will check the result.",
            "printf 'TOOL_OUTPUT_TWO\\n'",
        ),
    ] {
        let chunk = json!({
            "id": id,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant", "content": commentary,
                    "tool_calls": [{
                        "index": 0, "id": id, "type": "function",
                        "function": {"name": "bash", "arguments": json!({"command": command}).to_string()},
                    }],
                },
                "finish_reason": "tool_calls",
            }],
        });
        responses.push(format!("data: {chunk}\n\ndata: [DONE]\n\n"));
    }
    responses.push(shell_answer_stream("Only the final response."));
    let server = FakeServer::new(responses);
    let workspace = Workspace::new(&server);
    let output = Command::new("zsh")
        .args([
            "-fic",
            r#"
source "$HOME/native-fixture.zsh" || exit 64
setopt pipefail
printf 'Explicit input\n' | ansi 'Produce the final artifact' 2> activity.txt | cat > result.txt
"#,
        ])
        .current_dir(workspace.path())
        .env("HOME", workspace.home.path())
        .env("ZDOTDIR", workspace.home.path())
        .env("ANSI_TEST_BINARY", env!("CARGO_BIN_EXE_ansi"))
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_SESSION_STORE")
        .env_remove("ANSI_AGENT_EXECUTION")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(
        fs::read(workspace.path().join("result.txt")).unwrap(),
        b"Only the final response.\n"
    );
    let activity = fs::read_to_string(workspace.path().join("activity.txt")).unwrap();
    assert!(
        !activity.contains("I will inspect the input first."),
        "{activity}"
    );
    assert!(
        !activity.contains("The inspection is done; I will check the result."),
        "{activity}"
    );
    assert!(activity.contains("TOOL_OUTPUT_ONE"), "{activity}");
    assert!(activity.contains("TOOL_OUTPUT_TWO"), "{activity}");
    assert!(!activity.contains("completed:"), "{activity}");
    assert!(!activity.contains("Verification:"), "{activity}");
    server.finish(3);
}

/// An interactive zsh under `script`, so it has a controlling terminal while
/// the test drives it through pipes.
#[test]
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn shell_backend_routes_model_commands_through_the_controller() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::new(vec![
        tool_call_stream(
            "vm-first",
            "bash",
            json!({"command":"printf host-would-run"}),
        ),
        tool_call_stream("vm-second", "bash", json!({"command":"true"})),
        assistant_stream("VM result received."),
    ]);
    let workspace = Workspace::new(&server);
    let project = workspace.path().join("nested/My project");
    fs::create_dir_all(&project).unwrap();
    fs::copy(
        workspace.path().join("ansi.toml"),
        project.join("ansi.toml"),
    )
    .unwrap();
    let controller = workspace.home.path().join("controller");
    fs::write(
        &controller,
        r#"#!/usr/bin/env python3
import json,sys,pathlib
log=pathlib.Path(__file__).with_suffix('.jsonl')
for line in sys.stdin:
 r=json.loads(line)
 with log.open('a') as f: f.write(json.dumps(r)+'\n')
 kind=r['type']
 if kind=='hello': out={'type':'ready','version':1}
 elif kind=='shutdown':
  print(json.dumps({'type':'shutdown_complete'}),flush=True)
  break
 elif kind=='open': out={'type':'opened','id':r['id'],'session':r['session']}
 elif kind=='exec':
  out={'type':'result','id':r['id'],'session':r['session'],'exit_code':0}
  if r['command']!='true': out['output']='guest-response' if r['command']!='cd /workspace' else ''
 else: raise RuntimeError('unexpected frame')
 print(json.dumps(out),flush=True)
"#,
    )
    .unwrap();
    fs::set_permissions(&controller, fs::Permissions::from_mode(0o700)).unwrap();
    let image = workspace.home.path().join("test.raw");
    fs::write(&image, "fixture").unwrap();
    let output = workspace
        .command()
        .env_remove("ANSI_SESSION")
        .env("ANSI_SHELL_CONTROLLER", &controller)
        .env("MINIMAL_VM_EXECUTOR", &controller)
        .env("MINIMAL_VM_IMAGE", &image)
        .env_remove("ANSI_SHELL_WORKSPACE_ROOT")
        .arg("-C")
        .arg(&project)
        .args(["--ephemeral", "Run the two commands."])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let requests = server.finish(3);
    assert!(requests[0].to_string().contains("/workspace"));
    assert!(requests[0].to_string().contains("The shell starts at /"));
    assert!(
        !requests[0]
            .to_string()
            .contains("Each Bash call runs in a separate shell")
    );
    assert!(requests[1].to_string().contains("guest-response"));
    let log = fs::read_to_string(controller.with_extension("jsonl")).unwrap();
    let mut opened = 0;
    let mut executed = Vec::new();
    let mut shutdown = false;
    for line in log.lines() {
        let frame: Value = serde_json::from_str(line).unwrap();
        if frame["type"] == "open" {
            assert_eq!(
                frame["workspace"],
                project
                    .canonicalize()
                    .unwrap()
                    .strip_prefix("/")
                    .unwrap()
                    .to_str()
                    .unwrap()
            );
            opened += 1;
        }
        if frame["type"] == "exec" {
            executed.push(frame["command"].as_str().unwrap().to_owned());
        }
        if frame["type"] == "shutdown" {
            shutdown = true;
        }
    }
    assert_eq!(opened, 1);
    assert_eq!(executed, ["printf host-would-run", "true"]);
    assert!(shutdown);
}

#[test]
fn repl_terminal_keeps_conversation_open_after_completion_and_interrupt() {
    let output = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/repl_terminal.py"))
        .arg(env!("CARGO_BIN_EXE_ansi"))
        .env(
            "ANSI_SHELL_CONTROLLER",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/support/host_shell_controller.py"
            ),
        )
        .env_remove("ANSI_EXECUTOR_LEASE")
        .env_remove("ANSI_AGENT_EXECUTION")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
}

#[test]
fn unknown_frontmatter_keys_are_rejected_when_the_workspace_loads() {
    let server = FakeServer::new(vec![]);
    let workspace = Workspace::new(&server);
    fs::create_dir(workspace.path().join("agents")).unwrap();
    fs::write(
        workspace.path().join("agents/map.md"),
        "---\nname: Map\ndescription: Maps the workspace.\ntools: [read, grep]\n---\nYou draw maps.\n",
    )
    .unwrap();
    let output = workspace
        .command()
        .args(["--ephemeral", "--agent", "map", "draw"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "stdout: {}", stdout_of(&output));
    let stderr = stderr_of(&output);
    assert!(
        stderr.contains("unknown frontmatter key \"tools\""),
        "stderr: {stderr}"
    );
    server.finish(0);
}

#[test]
fn removed_runtime_flags_are_rejected() {
    let workspace = Workspace::without_model();
    for flag in ["--vm", "--local", "--attach"] {
        let output = workspace.command().args([flag, "hello"]).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{}", stderr_of(&output));
        assert!(stderr_of(&output).contains("unexpected argument"));
    }
    let output = workspace
        .command()
        .args(["attach", "session", "--attach", "/tmp/ansi.sock"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr_of(&output));
    assert!(!workspace.home.path().join(".ansi/ansi.sqlite").exists());
}

#[test]
#[cfg(target_os = "macos")]
fn spawn_returns_a_session_before_the_model_finishes() {
    let (release, wait) = mpsc::channel();
    let server = FakeServer::routed(1, move |_request| {
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
        assistant_stream("Background work complete.")
    });
    let workspace = Workspace::new(&server);
    let mut child = workspace
        .command()
        .env("ANSI_SHELL_CONTROLLER", "/usr/bin/false")
        .args(["spawn", "Do background work", "--name", "maple"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let returned = loop {
        if child.try_wait().unwrap().is_some() {
            break true;
        }
        if std::time::Instant::now() >= deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(10));
    };
    release.send(()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(returned, "spawn waited for the model");
    assert!(output.status.success(), "{}", stderr_of(&output));
    let session = String::from_utf8(output.stdout).unwrap();
    assert_eq!(session.lines().count(), 1);
    assert!(!session.trim().is_empty());
    server.finish(1);
    let database = workspace.home.path().join(".ansi/ansi.sqlite");
    let dispatch = ansi_dispatch::Dispatch::open(database).unwrap();
    let names = ansi::host::Projection::new(&dispatch)
        .session_names()
        .unwrap();
    assert_eq!(names.get(session.trim()).map(String::as_str), Some("maple"));
}

#[test]
#[cfg(target_os = "macos")]
fn configured_vm_prompt_blocks_until_the_answer_is_ready() {
    let (started, running) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let server = FakeServer::routed(1, move |_request| {
        started.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(15)).unwrap();
        assistant_stream("Completed in the VM session.")
    });
    let workspace = Workspace::new(&server);
    let mut child = workspace
        .command()
        .env("ANSI_SHELL_CONTROLLER", "/usr/bin/false")
        .arg("Wait for the answer")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    running.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    release.send(()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Completed in the VM session.\n");
    let requests = server.finish(1);
    assert!(requests[0].to_string().contains("/workspace"));
    assert!(requests[0].to_string().contains("The shell starts at /"));
    assert!(!requests[0].to_string().contains("~result"));
}

#[test]
#[cfg(target_os = "macos")]
fn a_terminal_prompt_returns_to_the_shell_after_one_turn() {
    use terminal_fixture::ScriptTerminal;
    let server = FakeServer::new(vec![assistant_stream("ONE_TURN_ANSWER")]);
    let workspace = Workspace::new(&server);
    let mut terminal = ScriptTerminal::new(&workspace, "zsh");
    let offset = terminal.send(b"ANSI_SHELL_CONTROLLER=/usr/bin/false \"$ANSI_TEST_BINARY\" 'one turn'; printf '\\nONE_TURN_RETURNED\\n'\n");
    let output = terminal.until(b"\r\nONE_TURN_RETURNED\r\n", offset);
    assert!(output.contains("ONE_TURN_ANSWER"), "{output}");
    server.finish(1);
}

#[test]
#[cfg(target_os = "macos")]
fn a_spawned_session_can_be_cancelled_by_name_and_resumed() {
    let (started, running) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let mut first = true;
    let server = FakeServer::routed(2, move |_request| {
        if first {
            first = false;
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(15)).unwrap();
            assistant_stream("Interrupted answer")
        } else {
            assistant_stream("Resumed answer")
        }
    });
    let workspace = Workspace::new(&server);
    let output = workspace
        .command()
        .env("ANSI_SHELL_CONTROLLER", "/usr/bin/false")
        .args(["spawn", "Wait for cancellation", "--name", "maple"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    running.recv_timeout(Duration::from_secs(10)).unwrap();
    let cancelled = workspace
        .command()
        .args(["cancel", "maple", "--json"])
        .output()
        .unwrap();
    release.send(()).unwrap();
    assert!(cancelled.status.success(), "{}", stderr_of(&cancelled));
    let result: Value = serde_json::from_slice(&cancelled.stdout).unwrap();
    assert_eq!(result["id"], stdout_of(&output).trim());
    let stopped = workspace
        .command()
        .args(["wait", "maple"])
        .output()
        .unwrap();
    assert_eq!(stopped.status.code(), Some(130), "{}", stderr_of(&stopped));
    let resumed = workspace
        .command()
        .args(["--resume", "maple", "Continue now"])
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{}", stderr_of(&resumed));
    assert_eq!(stdout_of(&resumed), "Resumed answer\n");
    server.finish(2);
}

#[track_caller]
fn child_request(workspace: &Workspace, params: Value) -> std::process::Output {
    use std::os::unix::process::ExitStatusExt;
    let paths = ansi::host::runtime_services::RuntimePaths::for_database(
        workspace.home.path().join(".ansi/ansi.sqlite"),
    )
    .unwrap();
    let metadata: Value = serde_json::from_slice(&fs::read(paths.metadata()).unwrap()).unwrap();
    let client =
        ansi::host::RootClient::attach(Path::new(metadata["socket"].as_str().unwrap())).unwrap();
    let value = if params["action"] == "list" {
        let mut sessions = Vec::new();
        for id in client.list("sessions").unwrap() {
            if id == "incomplete" {
                continue;
            }
            sessions.push(client.read(&format!("sessions/{id}/status")).unwrap());
        }
        Value::Array(sessions)
    } else {
        let id = params["id"].as_str().unwrap();
        client.read(&format!("sessions/{id}/status")).unwrap()
    };
    std::process::Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: serde_json::to_vec(&value).unwrap(),
        stderr: Vec::new(),
    }
}

#[test]
fn spawned_sessions_accept_followups_and_repeatable_waits_by_name() {
    for database in ["ansi.sqlite", "vm.sqlite"] {
        let server = FakeServer::new(vec![assistant_stream("FIRST"), assistant_stream("SECOND")]);
        let workspace = Workspace::new(&server);
        let spawned = workspace
            .command()
            .env("ANSI_SHELL_CONTROLLER", "/usr/bin/false")
            .arg("--session-store")
            .arg(workspace.home.path().join(".ansi").join(database))
            .args(["spawn", "--name", "maple", "first objective"])
            .output()
            .unwrap();
        assert!(spawned.status.success(), "{}", stderr_of(&spawned));
        let first = workspace
            .command()
            .args(["wait", "maple"])
            .output()
            .unwrap();
        assert!(first.status.success(), "{}", stderr_of(&first));
        assert_eq!(stdout_of(&first).trim(), "FIRST");
        let sent = workspace
            .command()
            .args(["send", "maple", "second objective"])
            .output()
            .unwrap();
        assert!(sent.status.success(), "{}", stderr_of(&sent));
        assert_eq!(stdout_of(&sent), stdout_of(&spawned));
        for _ in 0..2 {
            let waited = workspace
                .command()
                .args(["wait", "maple"])
                .output()
                .unwrap();
            assert!(waited.status.success(), "{}", stderr_of(&waited));
            assert_eq!(stdout_of(&waited).trim(), "SECOND");
        }
        server.finish(2);
    }
}

#[test]
fn retired_commands_and_session_picker_are_absent_from_help() {
    let output = command().arg("--help").output().unwrap();
    assert!(output.status.success());
    let help = stdout_of(&output);
    for name in ["repl", "shell", "init", "jobs", "show", "ask", "answer"] {
        assert!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{name} "))),
            "{help}"
        );
    }
    assert!(!help.contains("--choose"));
    for name in ["spawn", "attach", "send", "wait", "cancel"] {
        assert!(
            help.lines()
                .any(|line| line.trim_start().starts_with(&format!("{name} "))),
            "{help}"
        );
    }
}

#[test]
#[ignore = "call reads the guest's /tools mount, which the host test controller cannot provide"]
fn a_shell_without_plugins_still_receives_call() {
    let server = FakeServer::new(vec![
        tool_call_stream(
            "call-helper",
            "bash",
            json!({"command": "command -v call && call --list"}),
        ),
        assistant_stream("hello"),
    ]);
    let workspace = Workspace::new(&server);
    let output = workspace
        .command()
        .args(["--ephemeral", "Check the call helper"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let requests = server.finish(2);
    assert!(requests[1].to_string().contains("/call"), "{}", requests[1]);
}

#[test]
fn ordinary_sessions_accept_send_wait_and_default_listing() {
    let server = FakeServer::new(vec![
        shell_answer_stream("FIRST"),
        shell_answer_stream("SECOND"),
    ]);
    let workspace = Workspace::new(&server);
    let first = workspace.native_command().arg("hello").output().unwrap();
    assert!(first.status.success(), "{}", stderr_of(&first));
    let listed = workspace
        .command()
        .args(["sessions", "--json"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{}", stderr_of(&listed));
    let sessions: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 1);
    let id = sessions[0]["id"].as_str().unwrap();
    assert!(sessions[0]["parent_session"].is_null());
    let sent = workspace
        .command()
        .args(["send", id, "again"])
        .output()
        .unwrap();
    assert!(sent.status.success(), "{}", stderr_of(&sent));
    let waited = workspace.command().args(["wait", id]).output().unwrap();
    assert!(waited.status.success(), "{}", stderr_of(&waited));
    assert_eq!(stdout_of(&waited), "SECOND\n");
    let children = workspace
        .command()
        .args(["sessions", "--children", id, "--json"])
        .output()
        .unwrap();
    assert!(children.status.success(), "{}", stderr_of(&children));
    assert_eq!(
        serde_json::from_slice::<Value>(&children.stdout).unwrap(),
        json!([])
    );
    server.finish(2);
}
