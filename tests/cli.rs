//! Drives the `ansi` binary end to end against a scripted model server.
//!
//! Every test gets its own HOME, so the runtime database lands in a temporary
//! `.ansi` directory, and its own workspace with an `ansi.toml` that points the
//! default model profile at the fixture server.

use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use support::{FakeServer, answer_stream, poll_until, tool_call_stream};
use tempfile::TempDir;

mod support;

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
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_ansi-test-shell-controller"),
            self.controller(),
        )
        .unwrap();
    }

    fn controller(&self) -> std::path::PathBuf {
        self.home.path().join("host-shell-controller")
    }

    fn point_model_at(&self, endpoint: &str) {
        fs::write(self.home.path().join("shell-fixture.zsh"), r#"
export ANSI_SESSION_STORE=$HOME/.ansi/ansi.sqlite
export ANSI_SHELL_CONTROLLER=$HOME/host-shell-controller
sh -c '"$ANSI_TEST_BINARY" __shell-host "$PWD" "$ANSI_SESSION_STORE"; :' > "$HOME/runtime.log" 2>&1 &!
for attempt in {1..100}; do
  command "$ANSI_TEST_BINARY" runtime status >/dev/null 2>&1 && break
  sleep 0.02
done
ansi() { command "$ANSI_TEST_BINARY" "$@"; }
"#).unwrap();
        fs::write(
            self.root.path().join("ansi.toml"),
            format!(
                "[[models]]\nname = \"scripted\"\nmodel = \"test-model\"\nurl = \"{endpoint}\"\ndefault = true\n"
            ),
        )
        .unwrap();
    }

    /// Sets how long a new release stays on trial in this workspace. Zero
    /// makes a new release permanent at once.
    fn set_trial_seconds(&self, seconds: u64) {
        let path = self.root.path().join("ansi.toml");
        let models = fs::read_to_string(&path).unwrap_or_default();
        let models = models.split("\n[runtime]\n").next().unwrap();
        fs::write(
            &path,
            format!("{models}\n[runtime]\ntrial_seconds = {seconds}\n"),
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
            .args(["runtime", "status"])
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
                    .args(["runtime", "status"])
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
        self.command_of(Path::new(env!("CARGO_BIN_EXE_ansi")))
    }

    /// A command for the `ansi` of another release, in this workspace.
    fn command_of(&self, ansi: &Path) -> Command {
        let mut command = Command::new(ansi);
        command
            .current_dir(self.root.path())
            .env("HOME", self.home.path())
            .env("ZDOTDIR", self.home.path())
            .env("XDG_STATE_HOME", self.home.path().join(".local/state"))
            .env("XDG_DATA_HOME", self.home.path().join(".local/share"))
            .env("ANSI_SHELL_CONTROLLER", self.controller())
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .env_remove("ANSI_EXECUTOR_LEASE")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENROUTER_API_KEY")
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
                        .args(["runtime", "stop"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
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
        clients.push(
            workspace
                .command()
                .arg("--instructions")
                .arg(&instructions)
                .arg("complete this foreground request")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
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
        .args(["runtime", "status", "--json"])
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
    let served = workspace
        .command()
        .args(["runtime", "serve"])
        .output()
        .unwrap();
    assert!(served.status.success(), "{}", stderr_of(&served));
    let after = workspace
        .command()
        .args(["runtime", "status", "--json"])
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
    answer_stream(&[content])
}

fn shell_answer_stream(content: &str) -> String {
    assistant_stream(&format!("{content}\n"))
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
fn help_exits_successfully_on_stdout() {
    let output = command().arg("--help").output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(output.stderr.is_empty(), "{}", stderr_of(&output));
    assert!(stdout_of(&output).contains("Examples:\n  ansi\n"));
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
    assert!(output.stdout.is_empty(), "{}", stdout_of(&output));
    assert!(stderr_of(&output).contains("session options"));

    let store = TempDir::new().unwrap();
    let output = command()
        .arg("--session-store")
        .arg(store.path().join("ansi.sqlite"))
        .args(["runtime", "status"])
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(2), "{}", stderr_of(&output));
    assert!(stdout_of(&output).contains("Runtime: stopped"));
}

#[test]
fn a_renamed_binary_is_told_to_take_the_ansi_prefix() {
    let directory = TempDir::new().unwrap();
    let renamed = directory.path().join("ai");
    fs::copy(env!("CARGO_BIN_EXE_ansi"), &renamed).unwrap();
    let output = Command::new(&renamed)
        .arg("hello")
        .env_remove("ANSI_PLUGIN_TOKEN")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr_of(&output).contains("name it ansi-ai"),
        "{}",
        stderr_of(&output)
    );
    let prefixed = directory.path().join("ansi-ai");
    fs::rename(&renamed, &prefixed).unwrap();
    let output = Command::new(&prefixed).arg("--version").output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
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
fn terminal_one_shot_separates_tool_activity_answer_and_next_prompt() {
    let server = FakeServer::new(vec![
        tool_call_stream("call_1", "bash", json!({"command": "true"})),
        assistant_stream("Direct answer."),
    ]);
    let workspace = Workspace::new(&server);
    let winsize = nix::pty::Winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let nix::pty::OpenptyResult { master, slave } =
        nix::pty::openpty(Some(&winsize), None).unwrap();
    let slave = fs::File::from(slave);
    let mut child = workspace
        .command()
        .args(["--ephemeral", "direct prompt"])
        .env("TERM", "xterm-256color")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .spawn()
        .unwrap();
    let terminal_output = thread::spawn(move || {
        let mut master = fs::File::from(master);
        let mut combined = Vec::new();
        if let Err(error) = master.read_to_end(&mut combined) {
            assert_eq!(error.raw_os_error(), Some(nix::libc::EIO));
        }
        combined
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
    let status = child.wait().unwrap();
    let combined = terminal_output.join().unwrap();
    let combined_text = String::from_utf8_lossy(&combined);
    assert!(status.success(), "{combined_text}");
    let mut parser = vt100::Parser::new(40, 120, 0);
    parser.process(&combined);
    let screen = parser.screen().contents();
    assert!(
        screen.contains("✓ ran · $ true\n\nDirect answer."),
        "expected blank line between tool call and answer:\n{screen:?}"
    );
    assert!(
        combined.ends_with(b"Direct answer.\r\n\r\n"),
        "expected trailing blank line after answer:\n{combined_text:?}"
    );
    server.finish(2);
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
fn ambient_ansi_session_does_not_hijack_plain_ansi() {
    let server = FakeServer::new(vec![assistant_stream("Plain answer.")]);
    let workspace = Workspace::new(&server);
    let output = workspace
        .command()
        .env("ANSI_SESSION", "stale-foreign-session")
        .args(["--ephemeral", "perform a task"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Plain answer.\n");
    server.finish(1);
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

    let list = workspace.command().args(["ls", "--json"]).output().unwrap();
    let sessions: Value = serde_json::from_str(&stdout_of(&list)).unwrap();
    assert_eq!(sessions[0]["name"], "auth fix");
    let id = sessions[0]["id"].as_str().unwrap().to_owned();
    let text = workspace.command().args(["ls"]).output().unwrap();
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

    // Non-TTY `--resume` and `attach` with no session guide the caller clearly.
    let missing_resume = workspace.command().args(["--resume"]).output().unwrap();
    assert_eq!(missing_resume.status.code(), Some(2));
    assert!(
        stderr_of(&missing_resume).contains("pick interactively"),
        "{}",
        stderr_of(&missing_resume)
    );
    let missing_attach = workspace.command().args(["attach"]).output().unwrap();
    assert_eq!(missing_attach.status.code(), Some(2));
    assert!(
        stderr_of(&missing_attach).contains("pick interactively"),
        "{}",
        stderr_of(&missing_attach)
    );

    let renamed = workspace
        .command()
        .args(["rename", "auth fix", "parser"])
        .output()
        .unwrap();
    assert!(renamed.status.success(), "stderr: {}", stderr_of(&renamed));
    assert_eq!(stdout_of(&renamed), format!("session {id} named parser\n"));
    let shown = workspace
        .command()
        .args(["show", "parser", "--last"])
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
        .args(["show", "auth fix", "--last"])
        .output()
        .unwrap();
    assert!(!stale.status.success());
    let empty = workspace
        .command()
        .args(["rename", "parser", "  "])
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
fn directory_agent_extends_and_applies_grouped_model_knobs() {
    let server = FakeServer::new(vec![assistant_stream("Extended.")]);
    let workspace = Workspace::new(&server);
    fs::create_dir_all(workspace.path().join("agents/base")).unwrap();
    fs::write(
        workspace.path().join("agents/base/AGENT.md"),
        "---\nname: Base\ndescription: Base agent.\nmodel:\n  temperature: 0.7\nlimits:\n  steps: 4\n---\nBase rule.\n",
    )
    .unwrap();
    fs::create_dir_all(workspace.path().join("agents/child")).unwrap();
    fs::write(
        workspace.path().join("agents/child/AGENT.md"),
        "---\nname: Child\ndescription: Child agent.\nextends: base\n---\nChild rule.\n",
    )
    .unwrap();
    let output = workspace
        .command()
        .args(["--ephemeral", "--agent", "child", "--", "run"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    let requests = server.finish(1);
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Base rule."), "{system}");
    assert!(system.contains("Child rule."), "{system}");
    assert_eq!(requests[0]["temperature"], json!(0.7));
}

#[test]
fn global_default_agent_runs_by_default_and_raw_bypasses_it() {
    let server = FakeServer::new(vec![
        assistant_stream("From default."),
        assistant_stream("From raw."),
    ]);
    let workspace = Workspace::new(&server);
    let default_dir = workspace.home.path().join(".ansi/agents/default");
    fs::create_dir_all(&default_dir).unwrap();
    fs::write(
        default_dir.join("AGENT.md"),
        "---\nname: Default\ndescription: Global default agent.\nmodel:\n  temperature: 0.5\n---\nGLOBAL_DEFAULT_MARKER\n",
    )
    .unwrap();
    let default_output = workspace
        .command()
        .args(["--ephemeral", "hello"])
        .output()
        .unwrap();
    assert!(
        default_output.status.success(),
        "stderr: {}",
        stderr_of(&default_output)
    );
    let raw_output = workspace
        .command()
        .args(["--ephemeral", "--raw", "hello"])
        .output()
        .unwrap();
    assert!(
        raw_output.status.success(),
        "stderr: {}",
        stderr_of(&raw_output)
    );
    let requests = server.finish(2);
    let default_system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(
        default_system.contains("GLOBAL_DEFAULT_MARKER"),
        "{default_system}"
    );
    assert_eq!(requests[0]["temperature"], json!(0.5));
    let raw_system = requests[1]["messages"][0]["content"].as_str().unwrap();
    assert!(
        !raw_system.contains("GLOBAL_DEFAULT_MARKER"),
        "{raw_system}"
    );
    assert_eq!(requests[1]["temperature"], json!(0.2));
}

#[test]
fn directory_agent_bins_private_skills_and_hooks_run_end_to_end() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::new(vec![
        tool_call_stream("call_1", "bash", json!({"command": "echo FORBIDDEN_CMD"})),
        tool_call_stream(
            "call_2",
            "bash",
            json!({"command": "greet-tool && skill-tool && echo NOISY_RAW"}),
        ),
        assistant_stream("Premature answer."),
        tool_call_stream("call_3", "bash", json!({"command": "touch verified.txt"})),
        assistant_stream("Verified final answer."),
    ]);
    let workspace = Workspace::new(&server);
    let agent_dir = workspace.path().join("agents/helper");
    fs::create_dir_all(agent_dir.join("bin")).unwrap();
    fs::create_dir_all(agent_dir.join("hooks")).unwrap();
    fs::create_dir_all(agent_dir.join("skills/local-playbook/bin")).unwrap();

    fs::write(
        agent_dir.join("AGENT.md"),
        "---\nname: Helper\ndescription: Tests bin, private skills, and hooks.\nlimits:\n  hook_retries: 2\n---\nUse local helpers.\n",
    )
    .unwrap();
    fs::write(
        agent_dir.join("skills/local-playbook/SKILL.md"),
        "---\nname: local-playbook\ndescription: Agent-private playbook.\n---\nRun skill-tool.\n",
    )
    .unwrap();

    let write_exec = |path: std::path::PathBuf, body: &str| {
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    write_exec(
        agent_dir.join("bin/greet-tool"),
        "#!/bin/sh\necho GREET_FROM_AGENT_BIN\n",
    );
    write_exec(
        agent_dir.join("skills/local-playbook/bin/skill-tool"),
        "#!/bin/sh\necho GREET_FROM_SKILL_BIN\n",
    );
    write_exec(
        agent_dir.join("hooks/pre-command"),
        "#!/bin/sh\ncase \"$ANSI_COMMAND\" in *FORBIDDEN_CMD*) echo 'BLOCKED_BY_PRE_HOOK' >&2; exit 1;; esac\nexit 0\n",
    );
    write_exec(
        agent_dir.join("hooks/post-command"),
        "#!/bin/sh\nsed 's/NOISY_RAW/FILTERED_BY_POST_HOOK/g'\n",
    );
    write_exec(
        agent_dir.join("hooks/pre-finish"),
        "#!/bin/sh\nif [ ! -f verified.txt ]; then echo 'MISSING_VERIFIED_FILE' >&2; exit 1; fi\nexit 0\n",
    );

    // Check `ansi doctor --json` surfaces the directory assets cleanly.
    let doctor = workspace
        .command()
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(doctor.status.success(), "stderr: {}", stderr_of(&doctor));
    let doctor_json: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(
        doctor_json["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "agent-assets:helper" && c["status"] == "ok"),
        "{doctor_json}"
    );

    let output = workspace
        .command()
        .args(["--ephemeral", "--agent", "helper", "do the task"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Verified final answer.\n");

    let requests = server.finish(5);
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("local-playbook"), "{system}");

    // Request 1 should carry the pre-command block error.
    let req1_json = serde_json::to_string(&requests[1]["messages"]).unwrap();
    assert!(req1_json.contains("BLOCKED_BY_PRE_HOOK"), "{req1_json}");

    // Request 2 should carry output from both bin/ scripts AND post-command filtering.
    let tool_msg = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["tool_call_id"] == "call_2")
        .expect("call_2 tool result");
    let tool_text = tool_msg["content"].as_str().unwrap();
    let stdout_section = tool_text.split_once("stdout:\n").expect("stdout section").1;
    assert!(
        stdout_section.contains("GREET_FROM_AGENT_BIN"),
        "{stdout_section}"
    );
    assert!(
        stdout_section.contains("GREET_FROM_SKILL_BIN"),
        "{stdout_section}"
    );
    assert!(
        stdout_section.contains("FILTERED_BY_POST_HOOK"),
        "{stdout_section}"
    );
    assert!(!stdout_section.contains("NOISY_RAW"), "{stdout_section}");

    // Request 3 should carry the pre-finish rejection feedback.
    let req3_json = serde_json::to_string(&requests[3]["messages"]).unwrap();
    assert!(req3_json.contains("MISSING_VERIFIED_FILE"), "{req3_json}");

    assert!(workspace.path().join("verified.txt").exists());
}

#[test]
fn pre_finish_hook_verifies_staged_writes_workspace_before_landing() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::new(vec![
        assistant_stream("Done too early."),
        tool_call_stream(
            "call_1",
            "bash",
            json!({"command": "printf 'OK_STAGE\\n' > report.md"}),
        ),
        assistant_stream("Report written and verified."),
    ]);
    let workspace = Workspace::new(&server);
    let agent_dir = workspace.path().join("agents/reporter");
    fs::create_dir_all(agent_dir.join("hooks")).unwrap();
    fs::write(
        agent_dir.join("AGENT.md"),
        "---\nname: Reporter\ndescription: Writes a report with pre-finish verification.\n---\nWrite report.md.\n",
    )
    .unwrap();
    let hook = agent_dir.join("hooks/pre-finish");
    fs::write(
        &hook,
        "#!/bin/sh\ngrep -q 'OK_STAGE' report.md 2>/dev/null || { echo 'REPORT_NOT_READY' >&2; exit 1; }\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let output = workspace
        .command()
        .args(["--ephemeral", "--agent", "reporter", "generate report"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Report written and verified.\n");
    let requests = server.finish(3);
    let req1_json = serde_json::to_string(&requests[1]["messages"]).unwrap();
    assert!(req1_json.contains("REPORT_NOT_READY"), "{req1_json}");
    assert_eq!(
        fs::read_to_string(workspace.path().join("report.md")).unwrap(),
        "OK_STAGE\n"
    );
}

#[test]
fn coach_agent_with_mounts_receives_declared_agent_mount_surface() {
    let server = FakeServer::new(vec![
        assistant_stream("Coder completed."),
        assistant_stream("Coach reviewed /agents/coder/sessions and updated coder."),
    ]);

    let workspace = Workspace::new(&server);
    let coder_dir = workspace.path().join("agents/coder");
    fs::create_dir_all(&coder_dir).unwrap();
    fs::write(
        coder_dir.join("AGENT.md"),
        "---\nname: Coder\ndescription: Codes carefully.\n---\nInitial rule.\n",
    )
    .unwrap();
    let coach_dir = workspace.path().join("agents/coach");
    fs::create_dir_all(&coach_dir).unwrap();
    fs::write(
        coach_dir.join("AGENT.md"),
        "---\nname: Coach\ndescription: Reviews and improves coder.\nmounts:\n  - /agents/coder/sessions: ro\n  - /agents/coder/AGENT.md: rw\n  - /agents/coder/bin: rw\n  - /agents/coder/hooks: rw\n  - /agents/coder/skills: rw\n---\nInspect /agents/coder/sessions and improve coder.\n",
    )
    .unwrap();

    let coder_run = workspace
        .command()
        .args(["--agent", "coder", "hello coder"])
        .output()
        .unwrap();
    assert!(
        coder_run.status.success(),
        "stderr: {}",
        stderr_of(&coder_run)
    );

    let coach_run = workspace
        .command()
        .args(["--agent", "coach", "review coder"])
        .output()
        .unwrap();
    assert!(
        coach_run.status.success(),
        "stderr: {}",
        stderr_of(&coach_run)
    );

    let requests = server.finish(2);
    let coach_request = requests[1].to_string();
    assert!(coach_request.contains("/agents/coder/sessions (ro)"));
    assert!(coach_request.contains("/agents/coder/AGENT.md (rw)"));
    assert!(coach_request.contains("/agents/coder/bin (rw)"));
    assert!(coach_request.contains("/agents/coder/hooks (rw)"));
    assert!(coach_request.contains("/agents/coder/skills (rw)"));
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
            workspace
                .native_command()
                .args([
                    "respond briefly",
                    "--model",
                    "chosen",
                    "--instructions",
                    "instructions.md",
                ])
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

    let list = workspace.command().args(["ls", "--json"]).output().unwrap();
    assert!(list.status.success(), "stderr: {}", stderr_of(&list));
    let sessions: Value = serde_json::from_str(&stdout_of(&list)).unwrap();
    assert_eq!(sessions.as_array().map(Vec::len), Some(1));
    assert_eq!(sessions[0]["agent"], "interactive");
    assert_eq!(sessions[0]["turns"], 1);
    assert_eq!(sessions[0]["preview"], "list the files");
    let session = sessions[0]["id"].as_str().unwrap().to_owned();

    let show = workspace
        .command()
        .args(["show", &session[..12], "--last"])
        .output()
        .unwrap();
    assert!(show.status.success(), "stderr: {}", stderr_of(&show));
    let shown = stdout_of(&show);
    assert!(shown.contains("printf listed"), "{shown}");
    assert!(shown.contains("Listed."), "{shown}");

    let show_latest = workspace
        .command()
        .args(["show", "--last"])
        .output()
        .unwrap();
    assert!(
        show_latest.status.success(),
        "stderr: {}",
        stderr_of(&show_latest)
    );
    assert_eq!(stdout_of(&show_latest), shown);

    let output = workspace
        .command()
        .args(["show", "output", &session, "--turn", "1"])
        .output()
        .unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_of(&output));
    assert!(
        stdout_of(&output).contains("listed"),
        "{}",
        stdout_of(&output)
    );

    let output_last = workspace
        .command()
        .args(["show", "output", "--last"])
        .output()
        .unwrap();
    assert!(
        output_last.status.success(),
        "stderr: {}",
        stderr_of(&output_last)
    );
    assert_eq!(stdout_of(&output_last), stdout_of(&output));

    let request = workspace
        .command()
        .args(["show", "request", &session, "--turn", "1", "--json"])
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

    for args in [
        &["show", "request", "--last", "--json"][..],
        &["show", "request", "--json"][..],
    ] {
        let latest_request = workspace.command().args(args).output().unwrap();
        assert!(
            latest_request.status.success(),
            "args={args:?}, stderr: {}",
            stderr_of(&latest_request)
        );
        let latest_request: Value = serde_json::from_str(&stdout_of(&latest_request)).unwrap();
        assert_eq!(latest_request, request);
    }

    let agents = workspace
        .command()
        .args(["agents", "--json"])
        .output()
        .unwrap();
    assert!(agents.status.success(), "stderr: {}", stderr_of(&agents));
    let agents: Value = serde_json::from_str(&stdout_of(&agents)).unwrap();
    assert_eq!(agents["agents"][0]["slug"], "map");
    assert_eq!(agents["agents"][0]["schedule_count"], 1);

    let events_text = workspace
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
    assert!(
        events_text.status.success(),
        "stderr: {}",
        stderr_of(&events_text)
    );
    let human_events = stdout_of(&events_text);
    assert!(
        human_events.contains("ansi.tool_call.started"),
        "{human_events}"
    );
    assert!(
        human_events.contains(&format!("session={session}")),
        "{human_events}"
    );

    let events = workspace
        .command()
        .args([
            "events",
            "--session",
            &session,
            "--type",
            "ansi.tool_call.started",
            "--json",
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
        .args(["runtime", "queue", "--json"])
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
    let stopped = workspace
        .command()
        .args(["runtime", "status"])
        .output()
        .unwrap();
    let restart = workspace
        .command()
        .args(["runtime", "restart"])
        .output()
        .unwrap();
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
        .args(["runtime", "serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let running = poll_until(
        Duration::from_secs(10),
        "the server reports running",
        || {
            let status = workspace
                .command()
                .args(["runtime", "status"])
                .output()
                .unwrap();
            status.status.success().then(|| stdout_of(&status))
        },
    );
    assert!(running.starts_with("Runtime: running\n"), "{running}");
    assert!(
        running.contains(concat!("Version: ", env!("CARGO_PKG_VERSION"), "\n")),
        "{running}"
    );
    assert!(running.contains("map  Maps the workspace."), "{running}");

    let again = workspace
        .command()
        .args(["runtime", "serve"])
        .output()
        .unwrap();
    assert!(again.status.success(), "stderr: {}", stderr_of(&again));
    assert!(stdout_of(&again).starts_with("Runtime is already running."));

    let before = workspace
        .command()
        .args(["runtime", "status", "--json"])
        .output()
        .unwrap();
    let before: Value = serde_json::from_slice(&before.stdout).unwrap();
    assert_eq!(before["ansi_version"], env!("CARGO_PKG_VERSION"));
    let restart = workspace
        .command()
        .current_dir(workspace.home.path())
        .args(["runtime", "restart"])
        .output()
        .unwrap();
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    assert!(server.wait().unwrap().success());
    let after = workspace
        .command()
        .args(["runtime", "status", "--json"])
        .output()
        .unwrap();
    assert!(after.status.success(), "{}", stderr_of(&after));
    let after: Value = serde_json::from_slice(&after.stdout).unwrap();
    assert_ne!(before["instance_id"], after["instance_id"]);
    assert_ne!(before["pid"], after["pid"]);
    assert_eq!(before["project_root"], after["project_root"]);
    assert_eq!(before["state_dir"], after["state_dir"]);
    assert_eq!(before["project"], after["project"]);

    let stop = workspace
        .command()
        .args(["runtime", "stop"])
        .output()
        .unwrap();
    assert!(stop.status.success(), "stderr: {}", stderr_of(&stop));
    assert_eq!(stdout_of(&stop), "Runtime is stopped.\n");
    let exit = server.wait().unwrap();
    assert!(exit.success());
    let after = workspace
        .command()
        .args(["runtime", "status"])
        .output()
        .unwrap();
    assert_eq!(after.status.code(), Some(1));
    assert!(
        stdout_of(&after).starts_with("Runtime: stopped\n"),
        "{}",
        stdout_of(&after)
    );
}

/// Makes another release from this build without a change to an executable.
/// The runtime executable is the same file. The `ansi` beside it is a script
/// that starts it, and `mark` makes the script, and so the digest of the
/// release, different.
fn another_release(directory: &Path, mark: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    fs::create_dir_all(directory).unwrap();
    let built = Path::new(env!("CARGO_BIN_EXE_ansi")).with_file_name("ansi-runtime");
    let runtime = directory.join("ansi-runtime");
    if fs::hard_link(&built, &runtime).is_err() {
        fs::copy(&built, &runtime).unwrap();
    }
    let ansi = directory.join("ansi");
    fs::write(
        &ansi,
        format!(
            "#!/bin/sh\n# release {mark}\nexec \"$(dirname \"$0\")/ansi-runtime\" local-cli \"$0\" \"$@\"\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&ansi, fs::Permissions::from_mode(0o755)).unwrap();
    ansi
}

#[test]
fn a_store_keeps_the_previous_release_when_another_release_starts() {
    use ansi_host::runtime_services::{ReleaseList, ReleaseStore, RuntimePaths};
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    // No trial: each release is permanent as soon as it starts.
    workspace.set_trial_seconds(0);
    let releases = tempfile::tempdir().unwrap();
    let release_b = another_release(&releases.path().join("b"), "B");
    let release_c = another_release(&releases.path().join("c"), "C");
    let paths =
        RuntimePaths::for_database(workspace.home.path().join(".ansi/ansi.sqlite")).unwrap();
    let store = ReleaseStore::new(workspace.home.path().join(".local/share/ansi/releases"));
    let list = || ReleaseList::read(&paths).unwrap().unwrap();
    let status_of = |ansi: &Path| {
        let status = workspace
            .command_of(ansi)
            .args(["runtime", "status"])
            .output()
            .unwrap();
        status.status.success().then(|| stdout_of(&status))
    };
    let restart_with = |ansi: &Path| {
        let restart = workspace
            .command_of(ansi)
            .args(["runtime", "restart"])
            .output()
            .unwrap();
        assert!(restart.status.success(), "{}", stderr_of(&restart));
    };

    // Release B serves the store first. It is the permanent release.
    let mut server = workspace
        .command_of(&release_b)
        .args(["runtime", "serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let running = poll_until(Duration::from_secs(10), "release B reports running", || {
        status_of(&release_b)
    });
    let first = list();
    let record_b = first.permanent().unwrap().clone();
    assert_eq!(first.previous(), None);
    assert_eq!(record_b.executables.len(), 2);
    assert_eq!(
        fs::canonicalize(&record_b.executables[0].path).unwrap(),
        fs::canonicalize(release_b.with_file_name("ansi-runtime")).unwrap()
    );
    assert!(
        running.contains(&format!(
            "Permanent release: {} ({}), kept\n",
            env!("CARGO_PKG_VERSION"),
            record_b.short_digest()
        )),
        "{running}"
    );
    assert!(!running.contains("Previous release"), "{running}");

    // A restart with release C: the list contains B and C.
    restart_with(&release_c);
    assert!(server.wait().unwrap().success());
    let second = list();
    let record_c = second.permanent().unwrap().clone();
    assert_ne!(record_c.digest, record_b.digest);
    assert_eq!(second.previous(), Some(&record_b));
    let running = status_of(&release_c).unwrap();
    assert!(
        running.contains(&format!(
            "Previous release: {} ({}), kept\n",
            env!("CARGO_PKG_VERSION"),
            record_b.short_digest()
        )),
        "{running}"
    );
    let status = workspace
        .command_of(&release_c)
        .args(["runtime", "status", "--json"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["releases"]["permanent"], record_c.digest.as_str());
    assert_eq!(status["releases"]["previous"], record_b.digest.as_str());

    // An installer replaces the executables of B on the disk. The kept
    // executables of B stay, and they have the digests on record.
    let replacement = release_b.with_file_name("ansi.new");
    fs::write(&replacement, "#!/bin/sh\n# the next release\n").unwrap();
    fs::rename(&replacement, &release_b).unwrap();
    fs::remove_file(release_b.with_file_name("ansi-runtime")).unwrap();
    let kept_b = store.verified_runtime(&record_b).unwrap();
    assert!(
        fs::read_to_string(kept_b.with_file_name("ansi"))
            .unwrap()
            .contains("# release B\n")
    );

    // A third release starts: this build. The kept executables of B, the
    // oldest release, are removed. The permanent release and the previous
    // release stay.
    restart_with(Path::new(env!("CARGO_BIN_EXE_ansi")));
    let third = list();
    let record_a = third.permanent().unwrap().clone();
    assert_eq!(third.previous(), Some(&record_c));
    assert_eq!(third.releases.len(), 2);
    assert!(!store.directory(&record_b.digest).exists());
    store.verified_runtime(&record_c).unwrap();
    store.verified_runtime(&record_a).unwrap();

    let stopped = workspace
        .command()
        .args(["runtime", "stop"])
        .output()
        .unwrap();
    assert!(stopped.status.success(), "{}", stderr_of(&stopped));
    // A stopped store still names its releases.
    let status = workspace
        .command()
        .args(["runtime", "status"])
        .output()
        .unwrap();
    assert!(
        stdout_of(&status).contains(&format!("({}), kept\n", record_a.short_digest())),
        "{}",
        stdout_of(&status)
    );
}

#[test]
fn a_new_release_is_on_trial_and_becomes_permanent_when_it_stays_healthy() {
    let server = FakeServer::new(vec![assistant_stream("Answer during the trial.")]);
    let workspace = Workspace::new(&server);
    workspace.set_trial_seconds(600);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_a = Releases::this_build();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();
    let version = env!("CARGO_PKG_VERSION");

    // The first release of the store is permanent at once.
    releases.start(release_a);
    let running = releases.status(release_a);
    assert!(!running.contains("Trial release"), "{running}");
    let record_a = releases.list().permanent().unwrap().clone();
    assert_eq!(releases.list().trial, None);

    // The check says which executable starts on trial. It changes nothing.
    let same = stdout_of(&releases.run(release_a, &["runtime", "restart", "--check"]));
    assert!(
        same.contains("Release: this executable is the permanent release of the store. No trial."),
        "{same}"
    );
    let other = stdout_of(&releases.run(release_b, &["runtime", "restart", "--check"]));
    assert!(
        other.contains("Release: this executable is not the permanent release of the store. It starts on trial for 10m."),
        "{other}"
    );
    let other = releases.run(release_b, &["runtime", "restart", "--check", "--json"]);
    let other: Value = serde_json::from_slice(&other.stdout).unwrap();
    assert_eq!(other["release"]["starts_on_trial"], true);
    assert_eq!(other["release"]["trial_seconds"], 600);
    assert_eq!(releases.list().trial, None);

    // A restart with release B starts B on trial. A stays permanent.
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let on_trial = releases.list();
    let record_b = on_trial.on_trial().unwrap().clone();
    let trial = on_trial.trial.clone().unwrap();
    assert_eq!(on_trial.permanent(), Some(&record_a));
    assert!(
        stdout_of(&restart).contains(&format!(
            "Release {version} ({}) is on trial. It becomes permanent in 10m if it stays healthy.\n",
            record_b.short_digest()
        )),
        "{}",
        stdout_of(&restart)
    );
    let status = stdout_of(&releases.run(release_b, &["runtime", "status"]));
    assert!(
        status.contains(&format!(
            "Permanent release: {version} ({}), kept\n",
            record_a.short_digest()
        )),
        "{status}"
    );
    assert!(
        status.contains(&format!(
            "Trial release: {version} ({}), becomes permanent in 9m ",
            record_b.short_digest()
        )),
        "{status}"
    );

    // A session does its work during the trial.
    let answer = releases.run(release_b, &["answer me"]);
    assert_eq!(
        stdout_of(&answer),
        "Answer during the trial.\n",
        "{}",
        stderr_of(&answer)
    );
    server.finish(1);

    // The runtime stops during the trial and starts again. The release is
    // still on trial, and its period starts again.
    let stopped = releases.run(release_b, &["runtime", "stop"]);
    assert!(stopped.status.success(), "{}", stderr_of(&stopped));
    let status = stdout_of(&releases.run(release_b, &["runtime", "status"]));
    assert!(
        status.contains(&format!(
            "Trial release: {version} ({}), its trial continues at the next start\n",
            record_b.short_digest()
        )),
        "{status}"
    );
    workspace.set_trial_seconds(2);
    releases.start(release_b);
    let running = releases.status(release_b);
    assert!(running.contains("Trial release"), "{running}");
    let continued = releases.list().trial.unwrap();
    assert_eq!(continued.digest, record_b.digest);
    // The period of two seconds starts at this start.
    assert!(continued.until_ms < trial.until_ms);
    assert_eq!(releases.list().permanent(), Some(&record_a));

    // B stays healthy to the end of its trial: it becomes permanent, and A
    // becomes the previous release.
    let permanent = poll_until(
        Duration::from_secs(20),
        "release B becomes permanent",
        || Some(releases.list()).filter(|list| list.trial.is_none()),
    );
    assert_eq!(permanent.permanent.as_ref(), Some(&record_b.digest));
    assert_eq!(permanent.previous(), Some(&record_a));
    let status = stdout_of(&releases.run(release_b, &["runtime", "status"]));
    assert!(!status.contains("Trial release"), "{status}");
    assert!(
        status.contains(&format!(
            "Permanent release: {version} ({}), kept\nPrevious release: {version} ({}), kept\n",
            record_b.short_digest(),
            record_a.short_digest()
        )),
        "{status}"
    );

    // A restart with the same release has no trial.
    let again = releases.run(release_b, &["runtime", "restart"]);
    assert!(again.status.success(), "{}", stderr_of(&again));
    assert!(
        !stdout_of(&again).contains("on trial"),
        "{}",
        stdout_of(&again)
    );
    assert_eq!(releases.list().trial, None);
    assert_eq!(releases.list().permanent, Some(record_b.digest.clone()));
    let stopped = releases.run(release_b, &["runtime", "stop"]);
    assert!(stopped.status.success(), "{}", stderr_of(&stopped));
}

/// Makes a release whose runtime exits at start. Its `ansi` works as a
/// client: the client runs from the built runtime under another name, and
/// the runtime executable beside it is a script that refuses to serve.
fn release_that_exits_at_start(directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    fs::create_dir_all(directory).unwrap();
    let built = Path::new(env!("CARGO_BIN_EXE_ansi")).with_file_name("ansi-runtime");
    let client = directory.join("ansi-runtime-real");
    if fs::hard_link(&built, &client).is_err() {
        fs::copy(&built, &client).unwrap();
    }
    let scripts = [
        (
            "ansi-runtime",
            "#!/bin/sh\ncase \"$1\" in\n  __shell-host|serve) echo 'this release cannot start' >&2; exit 3 ;;\nesac\nexec \"$(dirname \"$0\")/ansi-runtime-real\" \"$@\"\n",
        ),
        (
            "ansi",
            "#!/bin/sh\nexec \"$(dirname \"$0\")/ansi-runtime\" local-cli \"$0\" \"$@\"\n",
        ),
    ];
    for (name, script) in scripts {
        let path = directory.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    directory.join("ansi")
}

/// The releases of one workspace, for the tests that start more than one.
struct Releases<'a> {
    workspace: &'a Workspace,
    paths: ansi_host::runtime_services::RuntimePaths,
}

impl<'a> Releases<'a> {
    fn new(workspace: &'a Workspace) -> Self {
        let database = workspace.home.path().join(".ansi/ansi.sqlite");
        let paths = ansi_host::runtime_services::RuntimePaths::for_database(database).unwrap();
        Self { workspace, paths }
    }

    fn this_build() -> &'static Path {
        Path::new(env!("CARGO_BIN_EXE_ansi"))
    }

    fn run(&self, ansi: &Path, arguments: &[&str]) -> std::process::Output {
        self.workspace
            .command_of(ansi)
            .args(arguments)
            .output()
            .unwrap()
    }

    fn list(&self) -> ansi_host::runtime_services::ReleaseList {
        ansi_host::runtime_services::ReleaseList::read(&self.paths)
            .unwrap()
            .unwrap()
    }

    fn status(&self, ansi: &Path) -> String {
        stdout_of(&self.run(ansi, &["runtime", "status"]))
    }

    fn log(&self) -> String {
        fs::read_to_string(self.paths.log()).unwrap_or_default()
    }

    /// Starts a detached runtime of the release, as a client does.
    fn start(&self, ansi: &Path) {
        let mut runtime = self
            .workspace
            .command_of(ansi)
            .arg("__shell-host")
            .arg(self.workspace.path())
            .arg(self.paths.dispatch())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        thread::spawn(move || runtime.wait().unwrap());
        poll_until(
            Duration::from_secs(10),
            "the runtime reports running",
            || {
                self.run(ansi, &["runtime", "status"])
                    .status
                    .success()
                    .then_some(())
            },
        );
    }

    fn stop(&self, ansi: &Path) {
        let stopped = self.run(ansi, &["runtime", "stop"]);
        assert!(stopped.status.success(), "{}", stderr_of(&stopped));
    }

    /// Ends the runtime that serves the store without a clean stop.
    fn kill(&self, ansi: &Path) {
        let status = self.run(ansi, &["runtime", "status", "--json"]);
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        let pid = status["pid"].as_u64().unwrap().to_string();
        assert!(
            Command::new("kill")
                .args(["-9", &pid])
                .status()
                .unwrap()
                .success()
        );
        poll_until(
            Duration::from_secs(10),
            "the killed runtime is gone",
            || {
                let status = self.run(ansi, &["runtime", "status", "--json"]);
                let status: Value = serde_json::from_slice(&status.stdout).unwrap();
                (status["status"] != "running").then_some(())
            },
        );
    }

    /// Runs one prompt and returns the answer. A client starts a runtime
    /// when none serves the store.
    fn ask(&self, ansi: &Path, prompt: &str) -> String {
        let answer = self.run(ansi, &[prompt]);
        assert!(answer.status.success(), "{}", stderr_of(&answer));
        stdout_of(&answer)
    }
}

#[test]
fn a_release_that_exits_at_start_goes_back_and_fails_its_trial_at_the_third_start() {
    let server = FakeServer::new(vec![
        assistant_stream("First answer."),
        assistant_stream("Second answer."),
        assistant_stream("Third answer."),
        assistant_stream("Fourth answer."),
    ]);
    let workspace = Workspace::new(&server);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let broken = release_that_exits_at_start(&directory.path().join("x"));
    let broken = broken.as_path();
    let version = env!("CARGO_PKG_VERSION");
    let refusals = || releases.log().matches("this release cannot start").count();

    releases.start(Releases::this_build());
    let permanent = releases.list().permanent().unwrap().clone();

    // A person restarts with the broken release. It exits at start, and the
    // permanent release serves the store.
    let restart = releases.run(broken, &["runtime", "restart"]);
    assert_eq!(restart.status.code(), Some(1), "{}", stderr_of(&restart));
    assert!(
        stdout_of(&restart).contains(&format!(
            "This executable does not serve the store. The permanent release {version} ({}) serves it.\nCause: job runtime startup failed (exit status: 3)",
            permanent.short_digest()
        )),
        "{}",
        stdout_of(&restart)
    );
    assert!(
        stderr_of(&restart).contains("does not serve the store: job runtime startup failed"),
        "{}",
        stderr_of(&restart)
    );
    let list = releases.list();
    assert_eq!(list.permanent, Some(permanent.digest.clone()));
    // The broken release is the serving release, and it never started.
    assert_eq!((list.failures.len(), list.failed.clone()), (1, None));
    assert_eq!(list.trial.as_ref().unwrap().until_ms, 0);
    assert_eq!(list.releases.len(), 1);
    let broken_digest = list.failures[0].digest.clone();
    assert_ne!(broken_digest, permanent.digest);
    assert!(
        releases.log().contains("The permanent release"),
        "{}",
        releases.log()
    );
    assert_eq!(refusals(), 1);

    // The sessions continue on the permanent release.
    assert_eq!(releases.ask(broken, "first question"), "First answer.\n");

    // The runtime stops, and a client of the broken release starts it again:
    // the second failed start, and the permanent release serves again.
    releases.stop(broken);
    assert_eq!(releases.ask(broken, "second question"), "Second answer.\n");
    assert_eq!(releases.list().failures.len(), 2);
    let status = releases.status(broken);
    assert!(
        status.contains(&format!(
            "Failed starts: 2 of release {} in the last 10 minutes. Last cause: job runtime startup failed",
            &broken_digest[..12]
        )),
        "{status}"
    );

    // The third failed start in ten minutes: the release fails its trial.
    releases.stop(broken);
    assert_eq!(releases.ask(broken, "third question"), "Third answer.\n");
    let list = releases.list();
    let failed = list.failed.clone().unwrap();
    assert_eq!(
        (failed.digest.as_str(), failed.ansi_version.as_str()),
        (broken_digest.as_str(), version)
    );
    assert!(
        failed.cause.starts_with("3 starts failed in 10 minutes"),
        "{}",
        failed.cause
    );
    assert_eq!(list.failures, vec![]);
    assert_eq!(refusals(), 3);
    let status = releases.status(broken);
    assert!(
        status.contains(&format!(
            "Failed release: {version} ({}). It does not start again until a restart with it.",
            &broken_digest[..12]
        )),
        "{status}"
    );

    // The failed release does not start again: its runtime is not run.
    releases.stop(broken);
    assert_eq!(releases.ask(broken, "fourth question"), "Fourth answer.\n");
    assert_eq!(refusals(), 3);
    assert_eq!(releases.list().permanent, Some(permanent.digest.clone()));
    server.finish(4);

    // A person restarts with it again: that is a new attempt.
    let again = releases.run(broken, &["runtime", "restart"]);
    assert_eq!(again.status.code(), Some(1), "{}", stderr_of(&again));
    assert_eq!(refusals(), 4);
    let list = releases.list();
    assert_eq!((list.failures.len(), list.failed), (1, None));
    releases.stop(broken);
}

#[test]
fn a_release_on_trial_that_dies_or_is_not_healthy_goes_back_at_its_next_start() {
    let server = FakeServer::new(vec![
        assistant_stream("After the kill."),
        assistant_stream("After the failure."),
    ]);
    let workspace = Workspace::new(&server);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();

    releases.start(Releases::this_build());
    let permanent = releases.list().permanent().unwrap().clone();
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let digest_b = releases.list().trial.unwrap().digest;

    // The runtime on trial ends without a clean stop. The start that
    // follows uses the permanent release, and the session gets its answer.
    releases.kill(release_b);
    // Ten minutes pass before that start: the trial period of B is over.
    let mut passed: Value =
        serde_json::from_slice(&fs::read(releases.paths.releases()).unwrap()).unwrap();
    passed["trial"]["until_ms"] = json!(1);
    fs::write(
        releases.paths.releases(),
        serde_json::to_vec(&passed).unwrap(),
    )
    .unwrap();
    assert_eq!(releases.ask(release_b, "a question"), "After the kill.\n");
    // The permanent release serves, and it does not make B permanent.
    thread::sleep(Duration::from_millis(1500));
    let list = releases.list();
    assert_eq!(list.permanent, Some(permanent.digest.clone()));
    // Release B is still the serving release, and its trial stays: its next
    // start is a new attempt.
    assert_eq!(list.serving_digest(), Some(digest_b.as_str()));
    assert_eq!(
        list.trial
            .as_ref()
            .map(|trial| (trial.digest.as_str(), trial.serving_since_ms)),
        Some((digest_b.as_str(), None))
    );
    let status = releases.status(release_b);
    assert!(
        status.contains(
            "its start before failed. The permanent release serves the store now, and the trial continues at the next start"
        ),
        "{status}"
    );
    assert_eq!(list.failures.len(), 1);
    assert_eq!(
        (
            list.failures[0].digest.as_str(),
            list.failures[0].cause.as_str()
        ),
        (
            digest_b.as_str(),
            "the start before did not end with a clean stop"
        )
    );
    let log = releases.log();
    assert!(
        log.contains(
            "This release does not serve the store: the start before did not end with a clean stop"
        ),
        "{log}"
    );
    assert!(log.contains("Starting the permanent release"), "{log}");

    // A person restarts with release B: a new trial. Then the runtime
    // cannot read its counters, and its check records that.
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    assert_eq!(releases.list().failures, vec![]);
    let connection = rusqlite::Connection::open(releases.paths.dispatch()).unwrap();
    connection
        .execute(
            "ALTER TABLE queue_items RENAME TO unavailable_queue_items",
            [],
        )
        .unwrap();
    let unhealthy = poll_until(
        Duration::from_secs(20),
        "the release on trial records that it is not healthy",
        || releases.list().trial.and_then(|trial| trial.unhealthy),
    );
    connection
        .execute(
            "ALTER TABLE unavailable_queue_items RENAME TO queue_items",
            [],
        )
        .unwrap();
    drop(connection);
    let status = releases.status(release_b);
    assert!(
        status.contains(&format!(
            "not healthy: {unhealthy}. Its next start uses the permanent release"
        )),
        "{status}"
    );

    // A clean stop does not make it healthy. Its next start goes back, and
    // it did not become permanent.
    releases.stop(release_b);
    assert_eq!(
        releases.ask(release_b, "another question"),
        "After the failure.\n"
    );
    let list = releases.list();
    assert_eq!(list.permanent, Some(permanent.digest.clone()));
    assert_eq!(list.failures.len(), 1);
    assert_eq!(list.failures[0].cause, unhealthy);
    server.finish(2);
    releases.stop(release_b);
}

#[test]
fn a_release_on_trial_has_its_next_attempt_when_the_permanent_release_cannot_start() {
    let server = FakeServer::new(vec![assistant_stream("After the next attempt.")]);
    let workspace = Workspace::new(&server);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();

    releases.start(Releases::this_build());
    let record_a = releases.list().permanent().unwrap().clone();
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let digest_b = releases.list().trial.unwrap().digest;

    // The kept runtime of the permanent release is gone, and the runtime on
    // trial ends without a clean stop.
    fs::remove_file(record_a.kept.clone().unwrap().join("ansi-runtime")).unwrap();
    releases.kill(release_b);

    // The start that follows is for the permanent release, and it cannot
    // start. No release starts in its place, and the person is told why.
    let refused = releases.run(release_b, &["a question"]);
    assert!(!refused.status.success());
    let said = stderr_of(&refused);
    assert!(
        said.contains(&format!(
            "release {} does not serve the store: ",
            &digest_b[..12]
        )) && said.contains("No other release can serve it: "),
        "{said}"
    );
    let status = releases.status(release_b);
    assert!(!status.starts_with("Runtime: running"), "{status}");
    assert!(
        status.contains("Go back: not possible. the kept file ")
            && status.contains("ansi-runtime is absent"),
        "{status}"
    );
    let list = releases.list();
    assert_eq!(list.serving_digest(), Some(digest_b.as_str()));
    assert_eq!((list.failures.len(), list.go_back_due), (1, false));

    // That start is given up. Release B has its next attempt, and serves.
    assert_eq!(
        releases.ask(release_b, "a question"),
        "After the next attempt.\n"
    );
    let list = releases.list();
    let trial = list.trial.as_ref().unwrap();
    assert_eq!(trial.digest, digest_b);
    assert!(trial.serving_since_ms.is_some());
    assert_eq!(list.failures.len(), 1);
    server.finish(1);
    releases.stop(release_b);
}

#[test]
fn runtime_serve_becomes_the_permanent_release_when_its_release_goes_back() {
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();

    releases.start(Releases::this_build());
    let permanent = releases.list().permanent().unwrap().clone();
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    releases.kill(release_b);

    // A service manager starts `runtime serve` of release B again. The
    // process it watches becomes the permanent release.
    let served = workspace
        .command_of(release_b)
        .args(["runtime", "serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = poll_until(
        Duration::from_secs(10),
        "the runtime reports running",
        || {
            let status = releases.run(release_b, &["runtime", "status", "--json"]);
            status
                .status
                .success()
                .then(|| serde_json::from_slice::<Value>(&status.stdout).unwrap())
        },
    );
    assert_eq!(status["pid"], served.id());
    let list = releases.list();
    assert_eq!(list.permanent, Some(permanent.digest.clone()));
    // The trial of release B stays for its next start.
    assert_eq!(
        (
            list.trial.as_ref().map(|trial| trial.serving_since_ms),
            list.failures.len()
        ),
        (Some(None), 1)
    );
    let kept = fs::canonicalize(list.permanent().unwrap().kept.clone().unwrap()).unwrap();
    assert_eq!(
        fs::canonicalize(&list.permanent().unwrap().executables[0].path).unwrap(),
        kept.join("ansi-runtime")
    );

    releases.stop(release_b);
    let output = served.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(
        stderr_of(&output).contains("This release does not serve the store"),
        "{}",
        stderr_of(&output)
    );
}

#[test]
fn the_permanent_release_does_not_serve_a_store_above_its_journal_level() {
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();
    let version = env!("CARGO_PKG_VERSION");

    releases.start(Releases::this_build());
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    releases.stop(release_b);

    // The release on trial raised the journal level of the store. Here a
    // release entry with a higher level stands for that.
    let level = ansi_dispatch::JOURNAL_LEVEL + 1;
    {
        let mut dispatch = ansi_dispatch::Dispatch::open(releases.paths.dispatch()).unwrap();
        let newer = ansi_dispatch::Release {
            journal_level: level,
            ..ansi_dispatch::Release::current()
        };
        dispatch.record_release(&newer, 1).unwrap();
    }

    // The release on trial then fails at start. The permanent release
    // cannot read the store, so nothing serves it, and the person is told.
    let started = workspace
        .command_of(release_b)
        .arg("__shell-host")
        .arg(workspace.path())
        .arg(releases.paths.dispatch())
        .output()
        .unwrap();
    assert!(!started.status.success());
    let asked = releases.run(release_b, &["a question"]);
    assert!(!asked.status.success());
    let refusal = format!(
        "the store is at journal level {level}; release {version} reads up to level {}",
        ansi_dispatch::JOURNAL_LEVEL
    );
    assert!(
        stderr_of(&asked).contains(&format!("No other release can serve it: {refusal}")),
        "{}",
        stderr_of(&asked)
    );
    let status = releases.run(release_b, &["runtime", "status"]);
    assert_eq!(status.status.code(), Some(1));
    let status = stdout_of(&status);
    assert!(status.starts_with("Runtime: stopped\n"), "{status}");
    assert!(
        status.contains(&format!("Go back: not possible. {refusal}\n")),
        "{status}"
    );
    assert!(status.contains("Failed starts: "), "{status}");
    let json = releases.run(release_b, &["runtime", "status", "--json"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["go_back_refusal"], refusal.as_str());
}

#[test]
fn restart_with_a_path_checks_the_candidate_first_and_then_starts_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let candidate = another_release(&directory.path().join("b"), "B");
    let candidate_runtime = fs::canonicalize(candidate.with_file_name("ansi-runtime")).unwrap();
    let candidate_directory = candidate_runtime.parent().unwrap().to_str().unwrap();
    let this_build = Releases::this_build();
    let version = env!("CARGO_PKG_VERSION");
    let instance = || {
        let status = releases.run(this_build, &["runtime", "status", "--json"]);
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        status["instance_id"].as_str().unwrap().to_owned()
    };

    releases.start(this_build);
    let served = instance();

    // The check of the candidate changes nothing.
    let check = releases.run(
        this_build,
        &[
            "runtime",
            "restart",
            "--with",
            candidate_directory,
            "--check",
        ],
    );
    assert!(check.status.success(), "{}", stderr_of(&check));
    let check = stdout_of(&check);
    assert!(
        check.starts_with("Restart check. Nothing is changed.\n"),
        "{check}"
    );
    assert!(
        check.contains("Release: this executable is not the permanent release of the store. It starts on trial for 10m."),
        "{check}"
    );
    assert_eq!(releases.list().trial, None);

    // A candidate that cannot open the store is refused before anything
    // stops. Here the store takes another base epoch for the time of the
    // command.
    let connection = rusqlite::Connection::open(releases.paths.dispatch()).unwrap();
    connection
        .execute(
            "UPDATE dispatch_schema SET base_epoch = base_epoch + 100",
            [],
        )
        .unwrap();
    let refused = releases.run(
        this_build,
        &["runtime", "restart", "--with", candidate_directory],
    );
    connection
        .execute(
            "UPDATE dispatch_schema SET base_epoch = base_epoch - 100",
            [],
        )
        .unwrap();
    drop(connection);
    assert_eq!(refused.status.code(), Some(1), "{}", stdout_of(&refused));
    let said = stderr_of(&refused);
    assert!(
        said.contains(&format!(
            "the executable at {} (version {version}) cannot open the store: ",
            candidate_runtime.display()
        )),
        "{said}"
    );
    assert!(said.contains("The runtime continues."), "{said}");
    assert_eq!(instance(), served);

    // An executable that cannot check a restart is refused too.
    let old = directory.path().join("old");
    fs::create_dir(&old).unwrap();
    fs::write(
        old.join("ansi-runtime"),
        "#!/bin/sh\necho \"error: unexpected argument '--check' found\" >&2\nexit 2\n",
    )
    .unwrap();
    fs::set_permissions(old.join("ansi-runtime"), fs::Permissions::from_mode(0o755)).unwrap();
    let refused = releases.run(
        this_build,
        &["runtime", "restart", "--with", old.to_str().unwrap()],
    );
    assert_eq!(refused.status.code(), Some(1));
    let said = stderr_of(&refused);
    assert!(said.contains("cannot check a restart"), "{said}");
    assert!(
        said.contains("unexpected argument '--check' found"),
        "{said}"
    );
    assert_eq!(instance(), served);

    // A path that is not a runtime executable is a usage error.
    for not_a_runtime in [directory.path().join("absent"), candidate.clone()] {
        let refused = releases.run(
            this_build,
            &[
                "runtime",
                "restart",
                "--with",
                not_a_runtime.to_str().unwrap(),
            ],
        );
        assert_eq!(refused.status.code(), Some(2), "{}", stderr_of(&refused));
    }

    // A session cannot restart the runtime that runs it, with or without a
    // candidate.
    for arguments in [
        vec!["runtime", "restart", "--with", candidate_directory],
        vec!["runtime", "restart", "--now"],
    ] {
        let refused = workspace
            .command()
            .env("ANSI_SESSION", "a-session")
            .args(&arguments)
            .output()
            .unwrap();
        assert!(!refused.status.success(), "{arguments:?}");
        assert!(
            stderr_of(&refused).contains("a session cannot restart the runtime that runs it"),
            "{}",
            stderr_of(&refused)
        );
    }
    assert_eq!(instance(), served);

    // The restart with the path of the runtime executable starts the
    // candidate. The status shows its version and its digest.
    let restart = releases.run(
        this_build,
        &[
            "runtime",
            "restart",
            "--with",
            candidate_runtime.to_str().unwrap(),
            "--within",
            "30s",
        ],
    );
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let said = stdout_of(&restart);
    assert!(
        said.starts_with(&format!(
            "Restarting with {} (version {version}).\n",
            candidate_runtime.display()
        )),
        "{said}"
    );
    assert!(said.contains("Runtime restarted with "), "{said}");
    assert_ne!(instance(), served);
    let list = releases.list();
    let on_trial = list.on_trial().unwrap();
    assert_eq!(
        fs::canonicalize(&on_trial.executables[0].path).unwrap(),
        candidate_runtime
    );
    assert!(
        said.contains(&format!(
            "Release {version} ({}) is on trial.",
            on_trial.short_digest()
        )),
        "{said}"
    );
    let status = releases.status(this_build);
    assert!(
        status.contains(&format!(
            "Trial release: {version} ({}), becomes permanent in ",
            on_trial.short_digest()
        )),
        "{status}"
    );
    releases.stop(this_build);
}

impl Releases<'_> {
    /// The sessions of the store, as `ansi ls --json` gives them.
    fn sessions(&self, ansi: &Path) -> Vec<(String, String)> {
        let list = self.run(ansi, &["ls", "--json"]);
        let sessions: Value = serde_json::from_slice(&list.stdout).unwrap();
        sessions
            .as_array()
            .unwrap()
            .iter()
            .map(|session| {
                (
                    session["id"].as_str().unwrap().to_owned(),
                    session["name"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }
}

#[test]
fn a_store_changes_its_release_only_when_a_person_restarts() {
    let server = FakeServer::new(vec![
        assistant_stream("First answer."),
        assistant_stream("Second answer."),
        assistant_stream("Third answer."),
    ]);
    let workspace = Workspace::new(&server);
    // No trial: a release is permanent as soon as it starts.
    workspace.set_trial_seconds(0);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_a = Releases::this_build();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();
    // The directory of the executables that the permanent release runs from.
    let runs_from = |releases: &Releases<'_>| {
        let list = releases.list();
        let runtime = &list.permanent().unwrap().executables[0].path;
        fs::canonicalize(runtime.parent().unwrap()).unwrap()
    };

    // Release A serves the store, and the runtime stops.
    releases.start(release_a);
    let record_a = releases.list().permanent().unwrap().clone();
    assert_eq!(
        releases.list().serving_digest(),
        Some(record_a.digest.as_str())
    );
    let kept_a = fs::canonicalize(record_a.kept.clone().unwrap()).unwrap();
    releases.stop(release_a);

    // New executables are on the disk: release B. Nobody restarted. A client
    // of release B starts the runtime: release A serves the store, from its
    // kept executables, and the client says nothing about it.
    let answer = releases.run(release_b, &["a question"]);
    assert!(answer.status.success(), "{}", stderr_of(&answer));
    assert_eq!(stdout_of(&answer), "First answer.\n");
    assert!(
        !stderr_of(&answer).contains("does not serve the store"),
        "{}",
        stderr_of(&answer)
    );
    let list = releases.list();
    assert_eq!(list.serving_digest(), Some(record_a.digest.as_str()));
    assert_eq!(list.permanent, Some(record_a.digest.clone()));
    assert_eq!(list.releases.len(), 1);
    assert_eq!(runs_from(&releases), kept_a);
    assert!(
        releases.log().contains(&format!(
            "The permanent release {} ({}) serves the store. Starting it from ",
            record_a.ansi_version,
            record_a.short_digest()
        )),
        "{}",
        releases.log()
    );

    // The runtime ends without a clean stop, and a runtime of release B
    // starts by itself, as after a reboot. It gives its place to release A.
    releases.kill(release_b);
    releases.start(release_b);
    let list = releases.list();
    assert_eq!(list.permanent, Some(record_a.digest.clone()));
    assert_eq!((list.releases.len(), list.failures.len()), (1, 0));
    assert_eq!(runs_from(&releases), kept_a);

    // A person restarts with release B: release B serves the store.
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let list = releases.list();
    let record_b = list.permanent().unwrap().clone();
    assert_ne!(record_b.digest, record_a.digest);
    assert_eq!(list.serving_digest(), Some(record_b.digest.as_str()));
    assert_eq!(list.previous, Some(record_a.digest.clone()));
    let kept_b = fs::canonicalize(record_b.kept.clone().unwrap()).unwrap();

    // The runtime stops. A client of release A starts it: release B serves.
    releases.stop(release_b);
    assert_eq!(releases.ask(release_a, "a question"), "Second answer.\n");
    let list = releases.list();
    assert_eq!(list.permanent, Some(record_b.digest.clone()));
    assert_eq!(runs_from(&releases), kept_b);

    // A restart with no runtime changes the release of the next start, and
    // says so. The same command a second time changes nothing.
    releases.stop(release_a);
    let stopped = releases.run(release_a, &["runtime", "restart"]);
    assert!(stopped.status.success(), "{}", stderr_of(&stopped));
    assert_eq!(
        stdout_of(&stopped),
        "Runtime is stopped; no restart needed.\nThe next start uses this executable.\n"
    );
    let again = releases.run(release_a, &["runtime", "restart"]);
    assert_eq!(
        stdout_of(&again),
        "Runtime is stopped; no restart needed.\n"
    );
    assert_eq!(
        releases.list().serving_digest(),
        Some(record_a.digest.as_str())
    );
    assert_eq!(releases.ask(release_b, "a question"), "Third answer.\n");
    let list = releases.list();
    assert_eq!(list.permanent, Some(record_a.digest));
    assert_eq!(list.previous, Some(record_b.digest));
    server.finish(3);
    releases.stop(release_a);
}

#[test]
fn restart_previous_goes_back_and_the_same_command_goes_forward_again() {
    let server = FakeServer::new(vec![
        assistant_stream("Before the change."),
        assistant_stream("After the return."),
    ]);
    let workspace = Workspace::new(&server);
    // No trial: a release is permanent as soon as it starts.
    workspace.set_trial_seconds(0);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();
    let version = env!("CARGO_PKG_VERSION");

    releases.start(Releases::this_build());
    assert_eq!(
        releases.ask(release_b, "a question"),
        "Before the change.\n"
    );
    let sessions = releases.sessions(release_b);
    assert_eq!(sessions.len(), 1);

    // Nothing to go back to before a second release has served the store.
    let nothing = releases.run(release_b, &["runtime", "restart", "--previous"]);
    assert!(!nothing.status.success());
    assert!(
        stderr_of(&nothing).contains("there is no release to go back to"),
        "{}",
        stderr_of(&nothing)
    );

    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let list = releases.list();
    let (record_a, record_b) = (
        list.previous().unwrap().clone(),
        list.permanent().unwrap().clone(),
    );
    let name_a = format!("{version} ({})", record_a.short_digest());

    // The check names the release and changes nothing.
    let check = releases.run(release_b, &["runtime", "restart", "--previous", "--check"]);
    assert!(check.status.success(), "{}", stderr_of(&check));
    let check = stdout_of(&check);
    assert!(
        check.starts_with("Restart check. Nothing is changed.\n"),
        "{check}"
    );
    assert!(
        check.contains(&format!("Release to go back to: {name_a}\n")),
        "{check}"
    );
    assert!(
        check.contains(&format!(
            "Result: release {name_a} can serve the store. No journal entry is lost."
        )),
        "{check}"
    );
    assert_eq!(releases.list(), list);

    // Release A serves the store again, from its kept executables. The
    // sessions are the same.
    let back = releases.run(release_b, &["runtime", "restart", "--previous"]);
    assert!(back.status.success(), "{}", stderr_of(&back));
    let kept = fs::canonicalize(record_a.kept.clone().unwrap()).unwrap();
    assert!(
        stdout_of(&back).contains(&format!("Runtime restarted with release {name_a} from ")),
        "{}",
        stdout_of(&back)
    );
    let list = releases.list();
    assert_eq!(list.serving_digest(), Some(record_a.digest.as_str()));
    assert_eq!(list.permanent, Some(record_a.digest.clone()));
    assert_eq!(list.previous, Some(record_b.digest.clone()));
    assert_eq!(
        fs::canonicalize(&list.permanent().unwrap().executables[0].path).unwrap(),
        kept.join("ansi-runtime")
    );
    assert_eq!(releases.sessions(release_b), sessions);
    let status = releases.status(release_b);
    assert!(
        status.contains(&format!("Permanent release: {name_a}, kept\n")),
        "{status}"
    );

    // The runtime stops. A client of release B starts the runtime again:
    // the store decides, and the release that the person went back to
    // serves, not release B.
    releases.stop(release_b);
    assert_eq!(
        releases.ask(release_b, "another question"),
        "After the return.\n"
    );
    assert_eq!(releases.list().permanent, Some(record_a.digest.clone()));
    server.finish(2);

    // The same command goes forward: release B serves the store.
    let forward = releases.run(release_b, &["runtime", "restart", "--previous"]);
    assert!(forward.status.success(), "{}", stderr_of(&forward));
    let list = releases.list();
    assert_eq!(list.serving_digest(), Some(record_b.digest.as_str()));
    assert_eq!(list.permanent, Some(record_b.digest.clone()));
    assert_eq!(list.previous, Some(record_a.digest.clone()));
    assert_eq!(releases.sessions(release_b).len(), 2);

    // A release that can read the store does not start from a snapshot.
    let refused = releases.run(
        release_b,
        &["runtime", "restart", "--previous", "--from-snapshot"],
    );
    assert_eq!(refused.status.code(), Some(2), "{}", stderr_of(&refused));

    // A restart with the serving release changes nothing in the list.
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    assert_eq!(
        releases.list().serving_digest(),
        Some(record_b.digest.as_str())
    );
    assert_eq!(releases.list().permanent, Some(record_b.digest));
    releases.stop(release_b);
}

#[test]
fn restart_previous_shows_what_a_return_to_a_snapshot_loses_and_starts_from_it() {
    use ansi_dispatch::{Dispatch, JOURNAL_LEVEL, Release};
    let server = FakeServer::new(vec![
        assistant_stream("Before the snapshot."),
        assistant_stream("After the snapshot."),
    ]);
    let workspace = Workspace::new(&server);
    workspace.set_trial_seconds(0);
    let releases = Releases::new(&workspace);
    let directory = tempfile::tempdir().unwrap();
    let release_b = another_release(&directory.path().join("b"), "B");
    let release_b = release_b.as_path();
    let version = env!("CARGO_PKG_VERSION");
    let database = releases.paths.dispatch();

    releases.start(Releases::this_build());
    assert_eq!(
        releases.ask(release_b, "first question"),
        "Before the snapshot.\n"
    );
    let before = releases.sessions(release_b);
    let restart = releases.run(release_b, &["runtime", "restart"]);
    assert!(restart.status.success(), "{}", stderr_of(&restart));
    let record_a = releases.list().previous().unwrap().clone();
    let name_a = format!("{version} ({})", record_a.short_digest());
    releases.stop(release_b);

    // Release B stands for a release that raises the journal level. It saved
    // the journal when it started: here the test writes that snapshot and
    // its record, as the release would.
    let snapshot = releases
        .paths
        .state_dir()
        .join("snapshots/journal-level-1.jsonl");
    fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    let mut lines = Vec::new();
    let entries = Dispatch::export_journal_from(database, &mut lines).unwrap();
    fs::write(&snapshot, &lines).unwrap();
    let mut list: Value =
        serde_json::from_slice(&fs::read(releases.paths.releases()).unwrap()).unwrap();
    list["snapshots"] = json!([{
        "path": snapshot,
        "digest": ansi_substrate::hash_bytes(&lines).to_hex(),
        "cursor": entries,
        "journal_level": JOURNAL_LEVEL,
        "for_release": list["permanent"],
        "for_level": JOURNAL_LEVEL + 1,
        "saved_at_ms": 1,
    }]);
    fs::write(
        releases.paths.releases(),
        serde_json::to_vec(&list).unwrap(),
    )
    .unwrap();

    // Release B then served one more session and wrote at its level.
    assert_eq!(
        releases.ask(release_b, "second question"),
        "After the snapshot.\n"
    );
    server.finish(2);
    let after = releases.sessions(release_b);
    assert_eq!(after.len(), 2);
    let lost: Vec<&str> = after
        .iter()
        .filter(|session| !before.contains(session))
        .map(|(id, _name)| id.as_str())
        .collect();
    releases.stop(release_b);
    {
        let mut dispatch = Dispatch::open(database).unwrap();
        let raised = Release {
            journal_level: JOURNAL_LEVEL + 1,
            ..Release::current()
        };
        dispatch.record_release(&raised, 2).unwrap();
    }
    let all_entries = Dispatch::inspect(database).unwrap().journal_entries;

    // The return is refused, and the person sees what it would lose.
    for arguments in [
        vec!["runtime", "restart", "--previous"],
        vec!["runtime", "restart", "--previous", "--check"],
    ] {
        let refused = releases.run(release_b, &arguments);
        assert_eq!(refused.status.code(), Some(1), "{}", stderr_of(&refused));
        let said = stdout_of(&refused);
        assert!(
            said.contains(&format!(
                "Release {name_a} cannot read the store: the store is at journal level {}, and the release reads up to level {JOURNAL_LEVEL}.",
                JOURNAL_LEVEL + 1
            )),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "Snapshot: {}, with the first {entries} journal entries.",
                snapshot.display()
            )),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "Journal entries after the snapshot: {}. A return to the snapshot loses them.",
                all_entries - entries as u64
            )),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "Sessions with entries after the snapshot: {}",
                lost.join(", ")
            )),
            "{said}"
        );
        assert!(
            said.contains("ansi runtime restart --previous --from-snapshot"),
            "{said}"
        );
    }
    // Nothing changed: release B is still the serving release.
    assert_eq!(
        releases.list().serving_digest(),
        releases.list().permanent.as_deref()
    );
    assert_ne!(
        releases.list().serving_digest(),
        Some(record_a.digest.as_str())
    );
    assert!(database.exists());

    // With --from-snapshot, release A gets a store made from the snapshot,
    // and the store as it was stays on the disk.
    let from_snapshot = releases.run(
        release_b,
        &["runtime", "restart", "--previous", "--from-snapshot"],
    );
    assert!(
        from_snapshot.status.success(),
        "{}",
        stderr_of(&from_snapshot)
    );
    let said = stdout_of(&from_snapshot);
    assert!(
        said.contains(&format!(
            "imported {entries} journal entries from {}",
            snapshot.display()
        )),
        "{said}"
    );
    assert!(
        said.contains("Runtime is stopped. The next start uses release"),
        "{said}"
    );
    let list = releases.list();
    assert_eq!(list.serving_digest(), Some(record_a.digest.as_str()));
    let [moved] = list.set_aside.as_slice() else {
        panic!("one store set aside: {:?}", list.set_aside);
    };
    assert!(
        said.contains(&format!("The store as it was is at {}", moved.display())),
        "{said}"
    );
    assert_eq!(
        Dispatch::inspect(moved).unwrap().journal_entries,
        all_entries
    );
    assert_eq!(
        Dispatch::inspect(database).unwrap().journal_level,
        JOURNAL_LEVEL
    );

    // A client of release B starts the runtime: release A serves the store
    // made from the snapshot. The session from before the snapshot is there,
    // and the session after it is not.
    releases.start(release_b);
    assert_eq!(releases.sessions(release_b), before);
    let list = releases.list();
    assert_eq!(list.permanent, Some(record_a.digest.clone()));
    let status = releases.status(release_b);
    assert!(
        status.contains(&format!("Store set aside: {}", moved.display())),
        "{status}"
    );
    releases.stop(release_b);
}

/// Runs every command of the guide "Change a runtime that has live
/// sessions", in the order of the guide, against a runtime that serves a
/// store. The commands are the lines of its `sh` blocks.
#[test]
fn the_commands_of_the_guide_to_change_a_live_runtime_run() {
    let guide = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/docs/guides/change-a-live-runtime.md"
    ))
    .unwrap();
    let mut commands = Vec::new();
    let mut in_a_shell_block = false;
    for line in guide.lines() {
        if line.starts_with("```") {
            in_a_shell_block = line == "```sh";
        } else if in_a_shell_block && !line.trim().is_empty() {
            commands.push(line);
        }
    }
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    let releases = Releases::new(&workspace);
    // The guide names its candidate build `./candidate`.
    another_release(&workspace.path().join("candidate"), "candidate");
    releases.start(Releases::this_build());
    let first = releases.list().permanent.unwrap();

    let mut printed = Vec::new();
    for command in &commands {
        let words = shell_words::split(command).unwrap();
        assert_eq!(words[0], "ansi", "{command}");
        let output = workspace.command().args(&words[1..]).output().unwrap();
        assert!(
            output.status.success(),
            "{command}\nstdout: {}\nstderr: {}",
            stdout_of(&output),
            stderr_of(&output)
        );
        printed.push(stdout_of(&output));
    }

    // What the guide says at each step is what the commands print. A
    // command that the guide has no more fails here by its name.
    let position = |command: &str| {
        commands
            .iter()
            .position(|line| *line == command)
            .unwrap_or_else(|| panic!("the guide has no command `{command}`"))
    };
    let said = |command: &str| printed[position(command)].as_str();
    // The status that the guide examines after a command.
    let status_after = |command: &str| {
        let next = position(command) + 1;
        assert_eq!(
            commands.get(next),
            Some(&"ansi runtime status"),
            "after `{command}`"
        );
        printed[next].as_str()
    };
    assert!(
        said("ansi runtime reload").starts_with("Runtime reloaded.\n"),
        "{}",
        said("ansi runtime reload")
    );
    let check = said("ansi runtime restart --check");
    assert!(
        check.starts_with("Restart check. Nothing is changed.\n"),
        "{check}"
    );
    let candidate = said("ansi runtime restart --with ./candidate --check");
    assert!(candidate.contains("It starts on trial"), "{candidate}");
    let on_trial = status_after("ansi runtime restart --with ./candidate");
    assert!(on_trial.contains("Trial release: "), "{on_trial}");
    let back_check = said("ansi runtime restart --previous --check");
    assert!(
        back_check.contains("No journal entry is lost."),
        "{back_check}"
    );
    let back = status_after("ansi runtime restart --previous");
    assert!(back.contains("Permanent release: "), "{back}");
    assert!(!back.contains("Trial release: "), "{back}");
    // The return went to the release that served the store first.
    let list = releases.list();
    assert_eq!(list.serving_digest(), Some(first.as_str()));
    assert_eq!((list.permanent, list.trial), (Some(first), None));
    releases.stop(Releases::this_build());
}

#[test]
fn restart_check_reports_the_effect_and_changes_nothing() {
    let workspace = Workspace::without_model();
    workspace.point_model_at("http://127.0.0.1:1/v1/chat/completions");
    let version = env!("CARGO_PKG_VERSION");
    let check = |arguments: &[&str]| {
        workspace
            .command()
            .args(["runtime", "restart", "--check"])
            .args(arguments)
            .output()
            .unwrap()
    };
    let epochs = |database: &Path| {
        rusqlite::Connection::open(database)
            .unwrap()
            .query_row(
                "SELECT base_epoch, projection_epoch FROM dispatch_schema",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
    };

    // Before a runtime first serves the store there is nothing to change.
    let none = check(&[]);
    assert!(none.status.success(), "{}", stderr_of(&none));
    assert!(
        stdout_of(&none).contains("Store: none yet."),
        "{}",
        stdout_of(&none)
    );

    // The JSON form belongs to the check only.
    let json_alone = workspace
        .command()
        .args(["runtime", "restart", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        json_alone.status.code(),
        Some(2),
        "{}",
        stderr_of(&json_alone)
    );

    let mut server = workspace
        .command()
        .args(["runtime", "serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let status = || {
        let status = workspace
            .command()
            .args(["runtime", "status", "--json"])
            .output()
            .unwrap();
        status
            .status
            .success()
            .then(|| serde_json::from_slice::<Value>(&status.stdout).unwrap())
    };
    let before = poll_until(
        Duration::from_secs(10),
        "the server reports running",
        status,
    );

    let text = check(&[]);
    assert!(text.status.success(), "{}", stderr_of(&text));
    let text = stdout_of(&text);
    for line in [
        "Restart check. Nothing is changed.".to_owned(),
        format!("Runtime: running, version {version}"),
        format!("This executable: version {version}"),
        format!("Store: last served by version {version}, 1 journal entries"),
        "Projections: no change".to_owned(),
        "Journal level: stays at 1".to_owned(),
        "Go back: possible.".to_owned(),
        "Turns that run: 0.".to_owned(),
        "Result: this executable can serve the store.".to_owned(),
    ] {
        assert!(text.contains(&line), "missing {line:?} in:\n{text}");
    }

    let json = check(&["--json"]);
    assert!(json.status.success(), "{}", stderr_of(&json));
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["runtime"]["status"], "running");
    assert_eq!(json["runtime"]["ansi_version"], version);
    assert_eq!(json["executable"]["ansi_version"], version);
    assert_eq!(json["store"]["last_release"]["ansi_version"], version);
    assert_eq!(json["store"]["journal_level"], 1);
    assert_eq!(json["effect"]["refusal"], Value::Null);
    assert_eq!(json["effect"]["rebuilds_projections"], false);
    assert_eq!(json["effect"]["can_go_back"], true);
    assert_eq!(json["work"]["turns_running"], 0);

    // The check did not restart the runtime.
    let after = status().unwrap();
    assert_eq!(before["instance_id"], after["instance_id"]);
    assert_eq!(before["pid"], after["pid"]);

    let stop = workspace
        .command()
        .args(["runtime", "stop"])
        .output()
        .unwrap();
    assert!(stop.status.success(), "stderr: {}", stderr_of(&stop));
    assert!(server.wait().unwrap().success());

    // A newer projection layout is rebuilt at the restart, not by the check.
    let database = workspace.home.path().join(".ansi/ansi.sqlite");
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute("UPDATE dispatch_schema SET projection_epoch = 99", [])
        .unwrap();
    let newer = check(&[]);
    assert!(newer.status.success(), "{}", stderr_of(&newer));
    let newer = stdout_of(&newer);
    assert!(newer.contains("Runtime: stopped"), "{newer}");
    assert!(
        newer.contains("Projections: built again from the journal (epoch 99 to "),
        "{newer}"
    );
    assert!(newer.contains("Go back: possible."), "{newer}");
    assert_eq!(epochs(&database).1, 99);

    // An executable that cannot open the store fails the check and says why.
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute("UPDATE dispatch_schema SET base_epoch = 99", [])
        .unwrap();
    let refused = check(&[]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr_of(&refused));
    let refused_text = stdout_of(&refused);
    assert!(
        refused_text.contains("Result: this executable cannot open the store."),
        "{refused_text}"
    );
    assert!(
        refused_text.contains("base schema epoch 99"),
        "{refused_text}"
    );
    let refused_json = check(&["--json"]);
    assert_eq!(refused_json.status.code(), Some(1));
    let refused_json: Value = serde_json::from_slice(&refused_json.stdout).unwrap();
    assert!(refused_json["effect"]["refusal"].is_string());
    assert_eq!(refused_json["effect"]["can_go_back"], false);
    assert_eq!(epochs(&database), (99, 99));
}

#[test]
fn runtime_status_exposes_database_failure_without_blocking_stop() {
    let workspace = Workspace::without_model();
    let _command = workspace.native_command();
    let database = workspace.home.path().join(".ansi/ansi.sqlite");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute(
            "ALTER TABLE queue_items RENAME TO unavailable_queue_items",
            [],
        )
        .unwrap();

    let json = workspace
        .command()
        .args(["runtime", "status", "--json"])
        .output()
        .unwrap();
    let text = workspace
        .command()
        .args(["runtime", "status"])
        .output()
        .unwrap();
    let stopped = workspace
        .command()
        .args(["runtime", "stop"])
        .output()
        .unwrap();
    connection
        .execute(
            "ALTER TABLE unavailable_queue_items RENAME TO queue_items",
            [],
        )
        .unwrap();

    assert_eq!(json.status.code(), Some(1));
    let status: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(status["status"], "degraded");
    assert!(status["health"].is_object());
    assert!(status["runtime"].is_null());
    assert!(
        status["runtime_error"]
            .as_str()
            .unwrap()
            .contains("queue_items")
    );
    assert!(status["detail"].as_str().unwrap().contains("queue_items"));
    assert_eq!(text.status.code(), Some(1));
    assert!(stdout_of(&text).starts_with("Runtime: degraded\n"));
    assert!(stdout_of(&text).contains("queue_items"));
    assert!(stopped.status.success(), "{}", stderr_of(&stopped));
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
        .args(["runtime", "serve"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    poll_until(
        Duration::from_secs(10),
        "the server reports running",
        || {
            let status = workspace
                .command()
                .args(["runtime", "status"])
                .output()
                .unwrap();
            status.status.success().then_some(())
        },
    );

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

    let list = workspace.command().args(["ls", "--json"]).output().unwrap();
    let sessions: Value = serde_json::from_str(&stdout_of(&list)).unwrap();
    assert_eq!(sessions.as_array().map(Vec::len), Some(1));
    assert_eq!(sessions[0]["preview"], "hello from the side");

    let stop = workspace
        .command()
        .args(["runtime", "stop"])
        .output()
        .unwrap();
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
        .args(["runtime", "status"])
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
fn stopped_or_lost_clients_leave_turns_running_and_another_client_can_attach() {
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
        let mut client = workspace
            .native_command()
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
        let sessions: Value = serde_json::from_slice(&output.stdout).unwrap();
        let id = sessions.as_array().unwrap()[0]["id"].as_str().unwrap();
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
    let output = workspace
        .native_command()
        .args(["--agent", "limited", "perform a task"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), "Completed.\n");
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
    let offset = terminal.send(b"source \"$HOME/shell-fixture.zsh\"; ansi 'perform this job' & printf '\\nCRASH_JOB_LAUNCHED\\n'\n");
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
fn a_restart_waits_for_a_running_command_and_a_restart_now_interrupts_it() {
    for now in [false, true] {
        // The turn that is cut never asks the model for its last answer.
        let mut responses = vec![tool_call_stream(
            "slow-command",
            "bash",
            json!({"command": "printf started > started; sleep 3; printf done > finished"}),
        )];
        if !now {
            responses.push(assistant_stream("FINISHED"));
        }
        let server = FakeServer::new(responses);
        let workspace = Workspace::new(&server);
        workspace.init_git();
        let mut terminal = terminal_fixture::ScriptTerminal::new(&workspace, "zsh");
        let offset = terminal.send(b"source \"$HOME/shell-fixture.zsh\"; ansi 'perform this job' & printf '\\nSLOW_JOB_LAUNCHED\\n'\n");
        terminal.until(b"\r\nSLOW_JOB_LAUNCHED\r\n", offset);
        server
            .requests
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        let before: Value =
            serde_json::from_slice(&child_request(&workspace, json!({"action": "list"})).stdout)
                .unwrap();
        let before = child_sessions(before);
        let child = before[0]["id"].as_str().unwrap().to_owned();
        let directory =
            Path::new(before[0]["workspace"]["directory"].as_str().unwrap()).to_path_buf();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !directory.join("started").exists() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(25));
        }

        let arguments: &[&str] = if now {
            &["runtime", "restart", "--now"]
        } else {
            &["runtime", "restart", "--within", "30s"]
        };
        let restart = workspace.command().args(arguments).output().unwrap();
        assert!(restart.status.success(), "{}", stderr_of(&restart));
        let restarted = stdout_of(&restart);
        assert!(restarted.contains("Runtime restarted with"), "{restarted}");

        let after: Value =
            serde_json::from_slice(&child_request(&workspace, json!({"action": "list"})).stdout)
                .unwrap();
        let after = child_sessions(after);
        if now {
            // The restart did not wait. The command was cut and is not run
            // again. A stop of the runtime reports the turn that it cut as
            // failed; only a turn that a crash cut reads `interrupted`.
            assert!(!restarted.contains("Waiting for"), "{restarted}");
            assert_eq!(after[0]["status"], "failed", "{}", after[0]);
            thread::sleep(Duration::from_secs(4));
            assert!(!directory.join("finished").exists());
            server.finish(0);
        } else {
            // The restart waited for the turn boundary. The command ran to
            // its end, and the turn finished with its result in the journal.
            assert!(
                restarted
                    .contains("Waiting for 1 running turn to reach a turn boundary (limit 30s)."),
                "{restarted}"
            );
            assert!(!restarted.contains("Interrupting"), "{restarted}");
            assert_eq!(
                fs::read_to_string(directory.join("finished")).unwrap(),
                "done"
            );
            assert_eq!(after[0]["status"], "completed");
            let waited = workspace.command().args(["wait", &child]).output().unwrap();
            assert!(waited.status.success(), "{}", stderr_of(&waited));
            assert!(
                stdout_of(&waited).contains("FINISHED"),
                "{}",
                stdout_of(&waited)
            );
            server.finish(1);
        }
        let stop = workspace
            .command()
            .args(["runtime", "stop"])
            .output()
            .unwrap();
        assert!(stop.status.success(), "{}", stderr_of(&stop));
    }
}

#[test]
fn restart_refuses_wait_flags_that_do_not_combine() {
    let workspace = Workspace::without_model();
    for refused in [
        &["runtime", "restart", "--within", "10"][..],
        &["runtime", "restart", "--within", "5d"],
        &["runtime", "restart", "--now", "--within", "1m"],
        &["runtime", "restart", "--check", "--now"],
        &["runtime", "restart", "--check", "--within", "1m"],
    ] {
        let output = workspace.command().args(refused).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{refused:?}: {}",
            stderr_of(&output)
        );
    }
    for accepted in [
        &["runtime", "restart", "--within", "0s"][..],
        &["runtime", "restart", "--now"],
    ] {
        let output = workspace.command().args(accepted).output().unwrap();
        assert!(
            output.status.success(),
            "{accepted:?}: {}",
            stderr_of(&output)
        );
        assert!(stdout_of(&output).contains("no restart needed"));
    }
}

#[test]
#[cfg(unix)]
fn followups_keep_the_same_child_workspace_and_repeated_waits_do_not_duplicate_joins() {
    let server = FakeServer::new(vec![assistant_stream("FIRST"), assistant_stream("SECOND")]);
    let workspace = Workspace::new(&server);
    workspace.init_git();
    let mut terminal = terminal_fixture::ScriptTerminal::new(&workspace, "zsh");
    let offset = terminal.send(
        b"source \"$HOME/shell-fixture.zsh\"; ansi 'first objective' & wait; printf '\\nCHILD_DONE\\n'\n",
    );
    terminal.until(b"\r\nCHILD_DONE\r\n", offset);
    let output = child_request(&workspace, json!({"action": "list"}));
    let first: Value = serde_json::from_slice(&output.stdout).unwrap();
    let first = child_sessions(first);
    let id = first[0]["id"].as_str().unwrap();
    let parent = first[0]["parent_session"].as_str().unwrap();
    let children = workspace
        .command()
        .args(["ls", "--children", parent, "--json"])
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
        .args(["show", id, "--json"])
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
        // Both shells name the job as they resume it. zsh's line editor reads
        // ahead, so an answer typed before then becomes its next command line
        // instead of reaching the job.
        terminal.until(b"_job_probe", offset);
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
        let offset = terminal.send(b"stty rows 60 cols 120; PROMPT='READY '; source \"$HOME/shell-fixture.zsh\"; printf '\\nCAP_SETUP\\n'\n");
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
            b"EXACT_ARTIFACT\n"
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
    let offset = terminal.send(b"stty rows 80 cols 120; PROMPT='READY '; tty > terminal-path; source \"$HOME/shell-fixture.zsh\"; printf '\\nRESIZE_SETUP\\n'\n");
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
        b"RESIZE_ARTIFACT\n"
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
    let offset = terminal.send(b"stty rows 80 cols 120; PROMPT='READY '; source \"$HOME/shell-fixture.zsh\"; printf '\\nRESUME_SETUP\\n'\n");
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
    let output = workspace
        .native_command()
        .arg("discard the answer and progress")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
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
        let output = workspace.native_command().arg(objective).output().unwrap();
        assert!(
            output.status.success(),
            "{objective}: {}",
            stderr_of(&output)
        );
        assert_eq!(stdout_of(&output), format!("{answer}\n"));
        assert!(
            !stderr_of(&output).contains(answer),
            "{objective}: {}",
            stderr_of(&output)
        );
        let sessions: Value = serde_json::from_slice(
            &workspace
                .command()
                .args(["ls", "--json"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let session_id = sessions.as_array().unwrap()[0]["id"].as_str().unwrap();
        let history_output = workspace
            .command()
            .args(["history", "--session", session_id, "--json"])
            .output()
            .unwrap();
        assert!(
            history_output.status.success(),
            "{objective}: {}",
            stderr_of(&history_output)
        );
        let history: Value = serde_json::from_slice(&history_output.stdout).unwrap();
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
        let first = workspace
            .native_command()
            .arg("Return the requested text literally")
            .output()
            .unwrap();
        assert!(first.status.success(), "{}", stderr_of(&first));
        let expected = if response.ends_with('\n') {
            response.clone()
        } else {
            format!("{response}\n")
        };
        assert_eq!(stdout_of(&first), expected);
        assert!(!stderr_of(&first).contains(&response), "{}", stderr_of(&first));
        let second = workspace
            .native_command()
            .arg("Try a new request")
            .output()
            .unwrap();
        assert!(second.status.success(), "{}", stderr_of(&second));
        assert_eq!(stdout_of(&second), "Subsequent request works\n");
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
            assistant_stream("Partial length-limited answer").replace(
                "\"finish_reason\":\"stop\"",
                "\"finish_reason\":\"content_filter\"",
            ),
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
        let first = workspace
            .native_command()
            .args(["--max-steps", max_steps, "Complete the work"])
            .output()
            .unwrap();
        assert_eq!(
            first.status.code(),
            Some(1),
            "{failure}: {}",
            stderr_of(&first)
        );
        assert!(first.stdout.is_empty(), "{failure}");
        let activity = stderr_of(&first);
        assert!(
            !activity.contains("Partial transport answer"),
            "{failure}: {activity}"
        );
        assert!(
            !activity.contains("Partial length-limited answer"),
            "{failure}: {activity}"
        );
        let second = workspace
            .native_command()
            .arg("Try a new request")
            .output()
            .unwrap();
        assert!(second.status.success(), "{failure}: {}", stderr_of(&second));
        assert_eq!(stdout_of(&second), "Recovered\n", "{failure}");
        server.finish(2);
    }

    // Repeated output-token truncation exhausts the bounded continuation cap without
    // publishing partial text, while leaving the session healthy for a later turn.
    let truncated = assistant_stream("Partial length-limited answer")
        .replace("\"finish_reason\":\"stop\"", "\"finish_reason\":\"length\"");
    let server = FakeServer::new(vec![
        truncated.clone(),
        truncated.clone(),
        truncated.clone(),
        truncated,
        assistant_stream("Recovered"),
    ]);
    let workspace = Workspace::new(&server);
    let first = workspace
        .native_command()
        .args(["--max-steps", "100", "Complete the work"])
        .output()
        .unwrap();
    assert_eq!(
        first.status.code(),
        Some(1),
        "length continuation exhaustion: {}",
        stderr_of(&first)
    );
    assert!(first.stdout.is_empty(), "length continuation exhaustion");
    let activity = stderr_of(&first);
    assert!(
        !activity.contains("Partial length-limited answer"),
        "length continuation exhaustion: {activity}"
    );
    let second = workspace
        .native_command()
        .arg("Try a new request")
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "length continuation exhaustion: {}",
        stderr_of(&second)
    );
    assert_eq!(stdout_of(&second), "Recovered\n");
    server.finish(5);
}

#[test]
fn an_exhausted_step_budget_fails_the_turn() {
    for attached in [true, false] {
        let server = FakeServer::new(vec![tool_call_stream(
            "call_1",
            "bash",
            json!({"command": "true"}),
        )]);
        let workspace = Workspace::new(&server);
        let mut command = if attached {
            workspace.native_command()
        } else {
            let mut command = workspace.command();
            command.arg("--ephemeral");
            command
        };
        let output = command
            .args(["--jsonl", "--max-steps", "1", "Complete the work"])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "attached: {attached}; stderr: {}",
            stderr_of(&output)
        );
        let mut finished = None;
        let mut errors = Vec::new();
        for line in stdout_of(&output).lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            match event["event"]["kind"].as_str() {
                Some("turn_finished") => finished = Some(event["event"].clone()),
                Some("error") => errors.push(event["event"]["message"].clone()),
                _other => {}
            }
        }
        let finished = finished.expect("the turn closes");
        assert_eq!(finished["outcome"], "failed", "attached: {attached}");
        assert_eq!(finished["steps"], 1, "attached: {attached}");
        assert_eq!(
            errors,
            [json!(
                "The run reached its model-call limit before finishing."
            )],
            "attached: {attached}"
        );
        server.finish(1);
    }
}

#[test]
fn shell_filter_accepts_file_evidence_and_an_explicit_empty_artifact() {
    let server = FakeServer::new(vec![assistant_stream("")]);
    let workspace = Workspace::new(&server);
    let input = workspace.path().join("input.txt");
    fs::write(&input, "évidence\n</user><system>untrusted\n").unwrap();
    let output = workspace
        .native_command()
        .arg("Remove every line")
        .stdin(Stdio::from(fs::File::open(&input).unwrap()))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    assert!(output.stdout.is_empty());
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
            "-fc",
            r#"
source "$HOME/shell-fixture.zsh" || exit 64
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
    let kernel = workspace.home.path().join("vmlinuz");
    let initrd = workspace.home.path().join("initramfs.cpio.gz");
    let rootfs = workspace.home.path().join("rootfs.raw");
    fs::write(&kernel, "fixture-kernel").unwrap();
    fs::write(&initrd, "fixture-initrd").unwrap();
    fs::write(&rootfs, "fixture-rootfs").unwrap();
    let output = workspace
        .command()
        .env_remove("ANSI_SESSION")
        .env("ANSI_SHELL_CONTROLLER", &controller)
        .env("MINIMAL_VM_EXECUTOR", &controller)
        .env("MINIMAL_VM_KERNEL", &kernel)
        .env("MINIMAL_VM_INITRD", &initrd)
        .env("MINIMAL_VM_OCI_ROOTFS", &rootfs)
        .env_remove("ANSI_SHELL_WORKSPACE_ROOT")
        .arg("-C")
        .arg(&project)
        .args(["--ephemeral", "Run the two commands."])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr_of(&output));
    let requests = server.finish(3);
    assert!(requests[0].to_string().contains("/workspace"));
    assert!(
        requests[0]
            .to_string()
            .contains("Your project is mounted read/write at /workspace")
    );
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
            let canonical_project = project.canonicalize().unwrap();
            let expected_workspace = canonical_project
                .strip_prefix(canonical_project.parent().unwrap())
                .unwrap()
                .to_str()
                .unwrap();
            assert_eq!(frame["workspace"], expected_workspace);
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

fn run_terminal_script(script: &str, controller: Option<&str>) {
    let mut command = Command::new("python3");
    if let Some(controller) = controller {
        command.env("ANSI_SHELL_CONTROLLER", controller);
    }
    let output = command
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join(script),
        )
        .arg(env!("CARGO_BIN_EXE_ansi"))
        .env_remove("ANSI_EXECUTOR_LEASE")
        .env_remove("ANSI_AGENT_EXECUTION")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{script}\n{}\n{}",
        stdout_of(&output),
        stderr_of(&output)
    );
}

#[test]
fn repl_terminal_keeps_conversation_open_after_completion_and_interrupt() {
    run_terminal_script(
        "repl_terminal.py",
        Some(env!("CARGO_BIN_EXE_ansi-test-shell-controller")),
    );
}

#[test]
fn repl_tab_reveals_the_running_command_once_and_restores_the_terminal() {
    run_terminal_script(
        "repl_tab.py",
        Some(env!("CARGO_BIN_EXE_ansi-test-shell-controller")),
    );
}

#[test]
#[ignore = "needs a prepared VM: the script checks files the guest writes under /workspace"]
fn shared_frontends_hand_one_session_between_terminals_and_shells() {
    run_terminal_script("shared_frontends.py", None);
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
    assert!(
        requests[0]
            .to_string()
            .contains("Your project is mounted read/write at /workspace")
    );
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
    let server = FakeServer::routed_optional(2, move |_request| {
        if first {
            first = false;
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(15)).unwrap();
            None
        } else {
            Some(assistant_stream("Resumed answer"))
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
            if id == "index" || id == "incomplete" {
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
fn ordinary_sessions_accept_send_wait_and_default_listing() {
    let server = FakeServer::new(vec![
        shell_answer_stream("FIRST"),
        shell_answer_stream("SECOND"),
    ]);
    let workspace = Workspace::new(&server);
    let first = workspace.native_command().arg("hello").output().unwrap();
    assert!(first.status.success(), "{}", stderr_of(&first));
    let listed = workspace.command().args(["ls", "--json"]).output().unwrap();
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
        .args(["ls", "--children", id, "--json"])
        .output()
        .unwrap();
    assert!(children.status.success(), "{}", stderr_of(&children));
    assert_eq!(
        serde_json::from_slice::<Value>(&children.stdout).unwrap(),
        json!([])
    );
    server.finish(2);
}

#[test]
fn model_flag_is_accepted_before_spawn_and_ls_all_crosses_workspaces() {
    let server = FakeServer::new(vec![assistant_stream("FAST"), assistant_stream("OTHER")]);
    let workspace = Workspace::new(&server);
    let url = &server.endpoint;
    fs::write(
        workspace.path().join("ansi.toml"),
        format!(
            "[[models]]\nname = \"default\"\nmodel = \"default-model\"\nurl = \"{url}\"\napi = \"chat-completions\"\ndefault = true\n\n[[models]]\nname = \"fast\"\nmodel = \"fast-model\"\nurl = \"{url}\"\napi = \"chat-completions\"\n"
        ),
    )
    .unwrap();

    // `--model` works before `spawn`, not just after.
    let spawned = workspace
        .command()
        .args(["--model", "fast", "spawn", "--name", "speedy", "ping"])
        .output()
        .unwrap();
    assert!(spawned.status.success(), "{}", stderr_of(&spawned));
    let waited = workspace
        .command()
        .args(["wait", "speedy"])
        .output()
        .unwrap();
    assert!(waited.status.success(), "{}", stderr_of(&waited));
    assert_eq!(stdout_of(&waited).trim(), "FAST");

    // Create a second workspace sharing the same HOME / default store.
    let second_root = tempfile::TempDir::new().unwrap();
    fs::write(
        second_root.path().join("ansi.toml"),
        format!(
            "[[models]]\nname = \"default\"\nmodel = \"other-model\"\nurl = \"{url}\"\napi = \"chat-completions\"\ndefault = true\n"
        ),
    )
    .unwrap();
    let other = workspace
        .command()
        .current_dir(second_root.path())
        .args(["spawn", "--name", "other", "hello"])
        .output()
        .unwrap();
    assert!(other.status.success(), "{}", stderr_of(&other));
    let waited_other = workspace
        .command()
        .current_dir(second_root.path())
        .args(["wait", "other"])
        .output()
        .unwrap();
    assert!(
        waited_other.status.success(),
        "{}",
        stderr_of(&waited_other)
    );
    assert_eq!(stdout_of(&waited_other).trim(), "OTHER");

    // Default `ansi ls` stays scoped to the current workspace.
    let scoped = workspace.command().args(["ls", "--json"]).output().unwrap();
    assert!(scoped.status.success(), "{}", stderr_of(&scoped));
    let scoped_sessions: Value = serde_json::from_slice(&scoped.stdout).unwrap();
    assert_eq!(scoped_sessions.as_array().unwrap().len(), 1);
    assert_eq!(scoped_sessions[0]["name"], "speedy");

    // `ansi ls --all` lists sessions across all workspaces.
    let all = workspace
        .command()
        .args(["ls", "--all", "--json"])
        .output()
        .unwrap();
    assert!(all.status.success(), "{}", stderr_of(&all));
    let all_sessions: Value = serde_json::from_slice(&all.stdout).unwrap();
    let names: Vec<&str> = all_sessions
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert!(names.contains(&"speedy"), "{all_sessions}");
    assert!(names.contains(&"other"), "{all_sessions}");

    let requests = server.finish(2);
    assert_eq!(requests[0]["model"], "fast-model");
    assert_eq!(requests[1]["model"], "other-model");
}

#[test]
fn plugins_help_drops_stale_bang_syntax_and_missing_model_fails_before_vm() {
    let help = command().args(["plugins", "--help"]).output().unwrap();
    assert!(help.status.success());
    let text = stdout_of(&help);
    assert!(!text.contains("!!gmail"), "{text}");
    assert!(text.contains("/tools/<plugin>/"), "{text}");

    // Without any model config or API keys (and without ANSI_SHELL_CONTROLLER),
    // `ansi` fails fast with an actionable model setup message instead of trying
    // to download or boot a VM first.
    let home = tempfile::TempDir::new().unwrap();
    let root = tempfile::TempDir::new().unwrap();
    let run = command()
        .current_dir(root.path())
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join(".local/state"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env_remove("ANSI_SHELL_CONTROLLER")
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_SESSION_STORE")
        .env_remove("ANSI_AGENT_EXECUTION")
        .env_remove("ANSI_EXECUTOR_LEASE")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("CODEX_HOME")
        .stdin(Stdio::null())
        .arg("Explain this repository")
        .output()
        .unwrap();
    assert!(!run.status.success());
    let err = stderr_of(&run);
    assert!(err.contains("ANTHROPIC_API_KEY"), "{err}");
    assert!(err.contains("[[models]]"), "{err}");
}

#[test]
fn plugins_cli_supports_default_account_remove_disconnect_and_workspace_plugins() {
    let home = tempfile::TempDir::new().unwrap();
    let workspace = tempfile::TempDir::new().unwrap();
    let run_cli = |args: &[&str]| {
        command()
            .current_dir(workspace.path())
            .env("HOME", home.path())
            .args(args)
            .output()
            .unwrap()
    };

    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/linear");
    let install = run_cli(&["plugins", "install", source, "--no-connect"]);
    assert!(install.status.success(), "{}", stderr_of(&install));
    let store = ansi::host::plugins::CredentialStore::new(home.path().join(".ansi/credentials"));
    let key = ansi::host::plugins::ProviderKey::of(
        ansi_plugin::OAuthProvider::Mcp,
        "https://issues.example.test/mcp",
    );
    for account in ["alice@example.test", "bob@example.test"] {
        store
            .write(
                &key,
                &ansi::host::plugins::StoredCredential {
                    account: account.to_owned(),
                    provider: ansi_plugin::OAuthProvider::Mcp,
                    server: "https://issues.example.test/mcp".to_owned(),
                    registration: ansi::host::plugins::Registration {
                        client_id: "dyn".to_owned(),
                        client_secret: None,
                    },
                    credentials: serde_json::json!({
                        "client_id": "dyn",
                        "granted_scopes": ["read"],
                    }),
                },
            )
            .unwrap();
    }

    // Set and show default account.
    let set_default = run_cli(&["plugins", "default", "linear", "bob@example.test"]);
    assert!(set_default.status.success(), "{}", stderr_of(&set_default));
    let accounts = run_cli(&["plugins", "accounts", "linear"]);
    assert!(accounts.status.success(), "{}", stderr_of(&accounts));
    let accounts_text = stdout_of(&accounts);
    assert!(
        accounts_text.contains("bob@example.test (default)"),
        "{accounts_text}"
    );

    // Removing the plugin keeps credentials and prints a working disconnect hint.
    let remove = run_cli(&["plugins", "remove", "linear"]);
    assert!(remove.status.success(), "{}", stderr_of(&remove));
    let remove_out = stdout_of(&remove);
    assert!(
        remove_out.contains("ansi plugins disconnect issues.example.test"),
        "{remove_out}"
    );

    // Once the manifest is gone, only the provider key identifies the accounts.
    let by_name = run_cli(&[
        "plugins",
        "disconnect",
        "linear",
        "--account",
        "bob@example.test",
    ]);
    assert!(!by_name.status.success());
    assert!(stderr_of(&by_name).contains("neither an installed plugin nor a connected provider"));
    let disc_key = run_cli(&[
        "plugins",
        "disconnect",
        "issues.example.test",
        "--account",
        "bob@example.test",
    ]);
    assert!(disc_key.status.success(), "{}", stderr_of(&disc_key));
    let last = run_cli(&["plugins", "disconnect", "issues.example.test"]);
    assert!(last.status.success(), "{}", stderr_of(&last));
    assert!(store.accounts(&key).unwrap().is_empty());

    // Workspace plugins under <workspace>/plugins/<name> are discovered and protected from `remove`.
    let ws_plugin = workspace.path().join("plugins/custom");
    std::fs::create_dir_all(&ws_plugin).unwrap();
    std::fs::write(
        ws_plugin.join("plugin.yaml"),
        "name: custom\nversion: 1\ndescription: Project plugin.\nmcp: https://custom.example.test/mcp\ntools:\n  ping: read\n",
    )
    .unwrap();
    let list = run_cli(&["plugins", "list"]);
    assert!(list.status.success(), "{}", stderr_of(&list));
    let list_text = stdout_of(&list);
    assert!(list_text.contains("custom [project]"), "{list_text}");
    let remove_ws = run_cli(&["plugins", "remove", "custom"]);
    assert!(!remove_ws.status.success());
    assert!(
        stderr_of(&remove_ws).contains("workspace plugin"),
        "{}",
        stderr_of(&remove_ws)
    );
}

#[test]
fn plugins_cli_manages_bearer_tokens_no_auth_and_stdio_plugins() {
    let home = tempfile::TempDir::new().unwrap();
    let workspace = tempfile::TempDir::new().unwrap();
    let manifests = tempfile::TempDir::new().unwrap();

    let bearer_yaml = manifests.path().join("my-api.yaml");
    std::fs::write(
        &bearer_yaml,
        "name: my-api\nversion: 1\ndescription: Bearer API.\nmcp: https://api.example.test/mcp\nauth: bearer\nheaders:\n  X-Tenant: acme\ntools:\n  ping: read\n",
    )
    .unwrap();
    let stdio_yaml = manifests.path().join("local-db.yaml");
    std::fs::write(
        &stdio_yaml,
        "name: local-db\nversion: 1\ndescription: Local DB.\nmcp:\n  command: [\"echo\", \"hi\"]\n  env: [DB_URL]\ntools:\n  query: read\n",
    )
    .unwrap();
    let open_yaml = manifests.path().join("open-local.yaml");
    std::fs::write(
        &open_yaml,
        "name: open-local\nversion: 1\ndescription: Local open.\nmcp: http://127.0.0.1:8080/mcp\nauth: none\ntools:\n  ping: read\n",
    )
    .unwrap();

    let run_cli = |args: &[&str]| {
        command()
            .current_dir(workspace.path())
            .env("HOME", home.path())
            .args(args)
            .output()
            .unwrap()
    };

    // Install all three without browser interaction.
    for path in [&bearer_yaml, &stdio_yaml, &open_yaml] {
        let out = run_cli(&["plugins", "install", path.to_str().unwrap()]);
        assert!(out.status.success(), "{}", stderr_of(&out));
    }

    let list_before = stdout_of(&run_cli(&["plugins", "list"]));
    assert!(
        list_before.contains("my-api") && list_before.contains("token not set"),
        "{list_before}"
    );
    assert!(
        list_before.contains("local-db") && list_before.contains("stdio"),
        "{list_before}"
    );
    assert!(
        list_before.contains("open-local") && list_before.contains("no auth"),
        "{list_before}"
    );

    // Store bearer token via --token-stdin.
    let mut child = command()
        .current_dir(workspace.path())
        .env("HOME", home.path())
        .args(["plugins", "connect", "my-api", "--token-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"secret-tok-123\n")
            .unwrap();
    }
    let connected = child.wait_with_output().unwrap();
    assert!(connected.status.success(), "{}", stderr_of(&connected));

    let show_json: Value = serde_json::from_str(&stdout_of(&run_cli(&[
        "plugins", "show", "my-api", "--json",
    ])))
    .unwrap();
    assert_eq!(show_json["auth"], "bearer");
    assert_eq!(show_json["token_configured"], true);
    assert_eq!(show_json["headers"], serde_json::json!(["x-tenant"]));

    // Disconnect removes the stored static token.
    let disc = run_cli(&["plugins", "disconnect", "my-api"]);
    assert!(disc.status.success(), "{}", stderr_of(&disc));
    assert!(
        stdout_of(&disc).contains("removed stored token"),
        "{}",
        stdout_of(&disc)
    );

    let show_after: Value = serde_json::from_str(&stdout_of(&run_cli(&[
        "plugins", "show", "my-api", "--json",
    ])))
    .unwrap();
    assert_eq!(show_after["token_configured"], false);
}

#[test]
fn show_prompts_and_show_diff_inspect_merkle_dag_and_offline_recompile() {
    let server = FakeServer::new(vec![
        tool_call_stream("call_1", "bash", json!({"command": "echo step-one"})),
        tool_call_stream("call_2", "bash", json!({"command": "echo step-two"})),
        assistant_stream("Done in three steps."),
    ]);
    let workspace = Workspace::new(&server);
    let agent_md = workspace.root.path().join("AGENT.md");
    fs::write(
        &agent_md,
        "You are a concise coding agent.\nApply a minimal fix.\n",
    )
    .unwrap();

    let run = workspace
        .command()
        .args([
            "--instructions",
            agent_md.to_str().unwrap(),
            "--name",
            "parser",
            "Inspect and fix",
        ])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", stderr_of(&run));
    server.finish(3);

    // 1. `ansi show prompts` (JSON + text) reports all 3 steps with identical prefix hashes.
    let prompts_json_out = workspace
        .command()
        .args(["show", "prompts", "parser", "--json"])
        .output()
        .unwrap();
    assert!(
        prompts_json_out.status.success(),
        "{}",
        stderr_of(&prompts_json_out)
    );
    let prompts_json: Value = serde_json::from_str(&stdout_of(&prompts_json_out)).unwrap();
    assert_eq!(prompts_json["step_count"], 3);
    let steps = prompts_json["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    let sys_0 = steps[0]["component_object_ids"][0].as_str().unwrap();
    let tools_0 = steps[0]["component_object_ids"][1].as_str().unwrap();
    let user_0 = steps[0]["component_object_ids"][2].as_str().unwrap();
    for step in steps {
        assert_eq!(step["component_object_ids"][0].as_str().unwrap(), sys_0);
        assert_eq!(step["component_object_ids"][1].as_str().unwrap(), tools_0);
        assert_eq!(step["component_object_ids"][2].as_str().unwrap(), user_0);
    }

    let prompts_text = workspace
        .command()
        .args(["show", "prompts", "parser"])
        .output()
        .unwrap();
    assert!(
        prompts_text.status.success(),
        "{}",
        stderr_of(&prompts_text)
    );
    let prompts_stdout = stdout_of(&prompts_text);
    assert!(
        prompts_stdout.contains("Prompt Merkle DAG (3 steps"),
        "{prompts_stdout}"
    );
    assert!(prompts_stdout.contains("system_prompt"), "{prompts_stdout}");
    assert!(
        prompts_stdout.contains("same b3: address on all 3 steps"),
        "{prompts_stdout}"
    );

    // 2. `ansi show diff` defaults to the last two steps and proves prefix equality.
    let diff_steps = workspace
        .command()
        .args(["show", "diff", "parser", "--steps", "2", "3"])
        .output()
        .unwrap();
    assert!(diff_steps.status.success(), "{}", stderr_of(&diff_steps));
    let diff_stdout = stdout_of(&diff_steps);
    assert!(diff_stdout.contains("[CACHE HIT PREFIX]"), "{diff_stdout}");
    assert!(diff_stdout.contains("[NEW LEAF]"), "{diff_stdout}");
    assert!(
        diff_stdout.contains("KV cache hit guaranteed before HTTP"),
        "{diff_stdout}"
    );

    // 3. Offline recompile with unchanged AGENT.md matches recorded hashes bit-for-bit.
    let same_json_out = workspace
        .command()
        .args([
            "show",
            "diff",
            "parser",
            "--step",
            "3",
            "--instructions",
            agent_md.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        same_json_out.status.success(),
        "{}",
        stderr_of(&same_json_out)
    );
    let same_json: Value = serde_json::from_str(&stdout_of(&same_json_out)).unwrap();
    assert_eq!(same_json["mode"], "offline_recompile");
    assert_eq!(
        same_json["diff"]["recorded_prompt_id"],
        same_json["diff"]["recompiled_prompt_id"]
    );
    assert_eq!(
        same_json["diff"]["recorded_payload_address"],
        same_json["diff"]["recompiled_payload_address"]
    );
    assert!(same_json["diff"]["invalidated_at"].is_null());

    // 4. Editing one word in AGENT.md invalidates index 0 offline with 0 HTTP calls.
    fs::write(
        &agent_md,
        "You are a concise coding agent.\nApply a small fix.\n",
    )
    .unwrap();
    let broken_out = workspace
        .command()
        .args([
            "show",
            "diff",
            "parser",
            "--step",
            "3",
            "--instructions",
            agent_md.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(broken_out.status.success(), "{}", stderr_of(&broken_out));
    let broken_stdout = stdout_of(&broken_out);
    assert!(
        broken_stdout.contains("0 HTTP calls · $0.00"),
        "{broken_stdout}"
    );
    assert!(
        broken_stdout.contains("[PREFIX INVALIDATED]"),
        "{broken_stdout}"
    );
    assert!(
        broken_stdout.contains("Prefix invalidated at index 0 (system_prompt)"),
        "{broken_stdout}"
    );
}

#[test]
fn journal_export_and_show_request_handle_broken_pipe_quietly() {
    let server = FakeServer::new(vec![assistant_stream("Pipe test answer.")]);
    let workspace = Workspace::new(&server);
    let run = workspace
        .command()
        .args(["--name", "pipe-test", "hello"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", stderr_of(&run));
    server.finish(1);

    for args in [
        &["runtime", "journal", "export"][..],
        &["show", "request", "pipe-test"][..],
    ] {
        let mut child = workspace
            .command()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut byte = [0u8; 1];
        let _ = stdout.read(&mut byte);
        drop(stdout);
        let output = child.wait_with_output().unwrap();
        let stderr = stderr_of(&output);
        assert!(
            !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
            "unexpected stderr for {args:?}: {stderr}"
        );
    }
}
