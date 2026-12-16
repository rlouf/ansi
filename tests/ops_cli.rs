//! End-to-end integration tests for Phase 4 operational CLI commands and root
//! `journal/stream` 9P streaming: `ansi events emit/tail/trace/root/descendants/requeue`,
//! `ansi agents graph`, and `ansi doctor`.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ansi::host::runtime_services::RuntimePaths;
use ansi_dispatch::Dispatch;
use ansi_journal::Event;
use ansi_ninep::Client;
use serde_json::{Map, Value};
use tempfile::TempDir;

struct TestEnv {
    home: TempDir,
    root: TempDir,
    database: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let database = home.path().join(".ansi/ansi.sqlite");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        Self {
            home,
            root,
            database,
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
            .env(
                "ANSI_SHELL_CONTROLLER",
                env!("CARGO_BIN_EXE_ansi-test-shell-controller"),
            )
            .env_remove("ANSI_SESSION")
            .env_remove("ANSI_SESSION_STORE")
            .env_remove("ANSI_AGENT_EXECUTION")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("CODEX_HOME")
            .stdin(Stdio::null());
        command
    }

    fn socket(&self) -> PathBuf {
        RuntimePaths::for_database(&self.database)
            .unwrap()
            .socket()
            .to_path_buf()
    }

    fn start_server(&self) -> RunningServer {
        let child = self
            .cmd()
            .args(["runtime", "serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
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
                "serve timed out"
            );
            thread::sleep(Duration::from_millis(20));
        }
        RunningServer {
            database: self.database.clone(),
            home: self.home.path().to_path_buf(),
            root: self.root.path().to_path_buf(),
            child,
        }
    }
}

struct RunningServer {
    database: PathBuf,
    home: PathBuf,
    root: PathBuf,
    child: Child,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _stopped = Command::new(env!("CARGO_BIN_EXE_ansi"))
            .current_dir(&self.root)
            .arg("--session-store")
            .arg(&self.database)
            .args(["runtime", "stop"])
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .stdin(Stdio::null())
            .output();
        let _waited = self.child.wait();
    }
}

#[test]
fn cli_events_emit_stream_trace_root_descendants_and_agents_graph() {
    let env = TestEnv::new();
    fs::create_dir_all(env.root.path().join("agents")).unwrap();
    fs::write(
        env.root.path().join("agents/triage.md"),
        "---\nsubscribes: hook.received\npublishes: ticket.triaged\n---\nTriage.\n",
    )
    .unwrap();
    fs::write(
        env.root.path().join("agents/responder.md"),
        "---\nsubscribes: ticket.triaged\npublishes: reply.post\n---\nRespond.\n",
    )
    .unwrap();
    fs::write(
        env.root.path().join("ansi.toml"),
        "[[models]]\nname = \"absent\"\nmodel = \"absent\"\nurl = \"http://127.0.0.1:1/v1/chat/completions\"\ndefault = true\n",
    )
    .unwrap();

    // `ansi agents graph --json` and `--dot`
    let graph_out = env
        .cmd()
        .args(["agents", "graph", "--json"])
        .output()
        .unwrap();
    assert!(
        graph_out.status.success(),
        "{}",
        String::from_utf8_lossy(&graph_out.stderr)
    );
    let graph: Value = serde_json::from_slice(&graph_out.stdout).unwrap();
    assert_eq!(graph["edges"].as_array().unwrap().len(), 4);

    let dot_out = env
        .cmd()
        .args(["agents", "graph", "--dot"])
        .output()
        .unwrap();
    assert!(dot_out.status.success());
    let dot = String::from_utf8(dot_out.stdout).unwrap();
    assert!(dot.contains("digraph ansi"));
    assert!(dot.contains("event:ticket.triaged"));

    // Start server and verify live `journal/stream` + `ansi events emit` + `trace/root/descendants`.
    let _server = env.start_server();
    let socket = env.socket();
    let reader = thread::spawn(move || {
        let mut client = Client::attach(&socket, "").unwrap();
        let fid = client.open_for_reading("journal/stream").unwrap();
        let mut offset = 0_u64;
        let mut buf = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let chunk = client.read_fid_at(&fid, offset).unwrap();
            offset += chunk.len() as u64;
            buf.extend_from_slice(&chunk);
            let text = String::from_utf8_lossy(&buf);
            if text.contains("\"custom.ping\"") {
                let _ = client.close(fid);
                return text.into_owned();
            }
        }
        panic!("did not receive custom.ping on journal/stream");
    });

    let emit1 = env
        .cmd()
        .args([
            "events",
            "emit",
            "custom.ping",
            "--payload",
            "{\"seq\":1}",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        emit1.status.success(),
        "{}",
        String::from_utf8_lossy(&emit1.stderr)
    );
    let emitted1: Value = serde_json::from_slice(&emit1.stdout).unwrap();
    let root_id = emitted1["event_id"].as_str().unwrap().to_owned();

    let streamed = reader.join().unwrap();
    assert!(streamed.contains(&root_id));

    let emit2 = env
        .cmd()
        .args([
            "events",
            "emit",
            "custom.pong",
            "--payload",
            "{\"seq\":2}",
            "--caused-by",
            &root_id,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(emit2.status.success());
    let emitted2: Value = serde_json::from_slice(&emit2.stdout).unwrap();
    let child_id = emitted2["event_id"].as_str().unwrap().to_owned();

    // `ansi events root`, `descendants`, `trace`, `tail`
    let root_out = env
        .cmd()
        .args(["events", "root", &child_id, "--json"])
        .output()
        .unwrap();
    assert!(root_out.status.success());
    let root_doc: Value = serde_json::from_slice(&root_out.stdout).unwrap();
    assert_eq!(root_doc["id"], root_id);

    let desc_out = env
        .cmd()
        .args(["events", "descendants", &root_id, "--json"])
        .output()
        .unwrap();
    assert!(desc_out.status.success());
    let desc_doc: Value = serde_json::from_slice(&desc_out.stdout).unwrap();
    assert!(
        desc_doc
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["id"] == child_id)
    );

    let trace_out = env
        .cmd()
        .args(["events", "trace", &child_id])
        .output()
        .unwrap();
    assert!(trace_out.status.success());
    let trace_text = String::from_utf8(trace_out.stdout).unwrap();
    assert!(trace_text.contains(&root_id));
    assert!(trace_text.contains(&format!("{child_id}  custom.pong")));
    assert!(trace_text.contains("<--"));

    let tail_out = env
        .cmd()
        .args(["events", "tail", "--type", "custom."])
        .output()
        .unwrap();
    assert!(tail_out.status.success());
    let tail_text = String::from_utf8(tail_out.stdout).unwrap();
    assert!(tail_text.contains("custom.ping"), "{tail_text}");
    assert!(tail_text.contains("custom.pong"), "{tail_text}");
    assert!(tail_text.contains("source="), "{tail_text}");

    let tail_json_out = env
        .cmd()
        .args(["events", "tail", "--type", "custom.", "--json"])
        .output()
        .unwrap();
    assert!(tail_json_out.status.success());
    let tail_json_lines: Vec<Value> = String::from_utf8(tail_json_out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(tail_json_lines.len(), 2);

    // `ansi events emit --payload -` reads JSON payload from stdin.
    let mut stdin_child = env
        .cmd()
        .args(["events", "emit", "custom.stdin", "--payload", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        stdin_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(br#"{"from":"stdin"}"#)
            .unwrap();
    }
    let stdin_out = stdin_child.wait_with_output().unwrap();
    assert!(
        stdin_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let stdin_emitted: Value = serde_json::from_slice(&stdin_out.stdout).unwrap();
    assert!(stdin_emitted["event_id"].as_str().is_some());
}

#[test]
fn cli_doctor_reports_workspace_health() {
    let env = TestEnv::new();
    fs::create_dir_all(env.root.path().join("agents")).unwrap();
    fs::create_dir_all(env.root.path().join("docs")).unwrap();
    fs::write(env.root.path().join("docs/guide.md"), "updated by agent\n").unwrap();
    fs::write(
        env.root.path().join("agents/docs.md"),
        "---\nsubscribes: docs.sync\n---\nSync docs.\n",
    )
    .unwrap();

    let mut dispatch = Dispatch::open(&env.database).unwrap();
    dispatch
        .append_trusted_event(Event {
            id: "evt_docs_1".to_owned(),
            event_type: "docs.sync".to_owned(),
            source: "cli".to_owned(),
            payload: Map::new(),
            idempotency_key: None,
            caused_by: None,
            session_id: Some("sess_docs_1".to_owned()),
            run_id: Some("run_docs_1".to_owned()),
            turn_id: None,
            timestamp_ms: 100,
            cursor: None,
        })
        .unwrap();
    drop(dispatch);

    // `ansi doctor --json` passes cleanly on a valid workspace + verified DB.
    let doctor_out = env.cmd().args(["doctor", "--json"]).output().unwrap();
    assert!(
        doctor_out.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor: Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
    assert_eq!(doctor["ok"], true);
    let checks = doctor["checks"].as_array().unwrap();
    let model_check = checks
        .iter()
        .find(|entry| entry["name"] == "model")
        .expect("model check present");
    assert_eq!(model_check["status"], "warn");
    let vm_check = checks
        .iter()
        .find(|entry| entry["name"] == "vm")
        .expect("vm check present");
    assert_eq!(vm_check["status"], "ok");
    let plugins_check = checks
        .iter()
        .find(|entry| entry["name"] == "plugins")
        .expect("plugins check present");
    assert_eq!(plugins_check["status"], "ok");
    let skills_check = checks
        .iter()
        .find(|entry| entry["name"] == "skills")
        .expect("skills check present");
    assert_eq!(skills_check["status"], "ok");

    // Broken skill and unconnected installed plugin surface as warnings in `ansi doctor`.
    fs::create_dir_all(env.root.path().join("skills/broken")).unwrap();
    fs::write(
        env.root.path().join("skills/broken/SKILL.md"),
        "not frontmatter\n",
    )
    .unwrap();
    fs::create_dir_all(env.home.path().join(".ansi/plugins/linear")).unwrap();
    fs::write(
        env.home.path().join(".ansi/plugins/linear/plugin.yaml"),
        include_str!("fixtures/linear/plugin.yaml"),
    )
    .unwrap();
    let warn_out = env.cmd().args(["doctor", "--json"]).output().unwrap();
    assert!(warn_out.status.success());
    let warn_doctor: Value = serde_json::from_slice(&warn_out.stdout).unwrap();
    let warn_checks = warn_doctor["checks"].as_array().unwrap();
    let warn_plugins = warn_checks
        .iter()
        .find(|entry| entry["name"] == "plugins")
        .unwrap();
    assert_eq!(warn_plugins["status"], "warn");
    assert!(
        warn_plugins["detail"].as_str().unwrap().contains("linear"),
        "{warn_plugins}"
    );
    let warn_skills = warn_checks
        .iter()
        .find(|entry| entry["name"] == "skills")
        .unwrap();
    assert_eq!(warn_skills["status"], "warn");

    // With ANTHROPIC_API_KEY set, doctor auto-detects the default model profile.
    let auto_out = env
        .cmd()
        .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(
        auto_out.status.success(),
        "{}",
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let auto_doctor: Value = serde_json::from_slice(&auto_out.stdout).unwrap();
    let auto_model = auto_doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "model")
        .expect("model check present");
    assert_eq!(auto_model["status"], "ok");
    assert!(
        auto_model["detail"]
            .as_str()
            .unwrap()
            .contains("auto-detected"),
        "{auto_model}"
    );
}

#[test]
fn cli_9p_ls_read_write_ctl_and_follow_work_over_root_env_and_session_sockets() {
    use std::io::{BufRead as _, BufReader, Write as _};

    let env = TestEnv::new();
    fs::write(
        env.root.path().join("ansi.toml"),
        "[[models]]\nname = \"absent\"\nmodel = \"absent\"\nurl = \"http://127.0.0.1:1/v1/chat/completions\"\ndefault = true\n",
    )
    .unwrap();

    // Without a serving runtime, `ansi 9p` fails clearly without spawning a daemon.
    let offline = env.cmd().args(["9p", "ls"]).output().unwrap();
    assert!(!offline.status.success());
    assert!(
        String::from_utf8_lossy(&offline.stderr).contains("no runtime is serving"),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );

    let _server = env.start_server();
    let socket = env.socket();

    // `ansi 9p ls` and `ansi 9p ls -l` against the active runtime socket.
    let ls_out = env.cmd().args(["9p", "ls"]).output().unwrap();
    assert!(
        ls_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ls_out.stderr)
    );
    let root_entries: Vec<&str> = std::str::from_utf8(&ls_out.stdout)
        .unwrap()
        .lines()
        .collect();
    assert!(root_entries.contains(&"version"), "{root_entries:?}");
    assert!(root_entries.contains(&"journal"), "{root_entries:?}");
    assert!(root_entries.contains(&"consumers"), "{root_entries:?}");

    let lsl_out = env
        .cmd()
        .args(["9p", "ls", "-l", "journal"])
        .output()
        .unwrap();
    assert!(lsl_out.status.success());
    let lsl_text = String::from_utf8(lsl_out.stdout).unwrap();
    assert!(lsl_text.contains("publish"), "{lsl_text}");
    assert!(lsl_text.contains("-rw-rw-rw-"), "{lsl_text}");

    // Pure `ANSI_9P_SOCKET` resolution (as local plugin listeners run, with no --session-store).
    let version_out = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env("ANSI_9P_SOCKET", &socket)
        .env_remove("ANSI_SESSION_STORE")
        .env_remove("ANSI_PLUGIN_SOCKET")
        .env_remove("ANSI_PLUGIN_TOKEN")
        .args(["9p", "read", "version"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        version_out.status.success(),
        "{}",
        String::from_utf8_lossy(&version_out.stderr)
    );
    assert_eq!(
        String::from_utf8(version_out.stdout).unwrap().trim(),
        "ansi-namespace-v1"
    );

    // `ansi 9p ctl` with inline payload and with stdin payload (consumers + journal/publish).
    let ctl_inline = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env("ANSI_9P_SOCKET", &socket)
        .args(["9p", "ctl", "consumers/slack/ctl", "42"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        ctl_inline.status.success(),
        "{}",
        String::from_utf8_lossy(&ctl_inline.stderr)
    );
    let cursor_reply: Value = serde_json::from_slice(&ctl_inline.stdout).unwrap();
    assert_eq!(cursor_reply["cursor"], 42);

    let cursor_read = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env("ANSI_9P_SOCKET", &socket)
        .args(["9p", "read", "consumers/slack/cursor"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(cursor_read.status.success());
    let cursor_doc: Value = serde_json::from_slice(&cursor_read.stdout).unwrap();
    assert_eq!(cursor_doc["cursor"], 42);

    // Start `ansi 9p follow` on `journal/stream`, then publish an event over stdin `ctl`.
    let mut follower = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env("ANSI_9P_SOCKET", &socket)
        .args(["9p", "follow", "--after", "0", "journal/stream"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let follower_stdout = follower.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader_thread = thread::spawn(move || {
        let mut reader = BufReader::new(follower_stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line.contains("ninep.cli.ping") {
                let _ = tx.send(line);
                break;
            }
            line.clear();
        }
    });

    let mut pub_child = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env("ANSI_9P_SOCKET", &socket)
        .args(["9p", "ctl", "journal/publish"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pub_child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"type":"ninep.cli.ping","source":"test","payload":{"ok":true}}"#)
        .unwrap();
    let pub_out = pub_child.wait_with_output().unwrap();
    assert!(
        pub_out.status.success(),
        "{}",
        String::from_utf8_lossy(&pub_out.stderr)
    );
    let streamed_line = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ansi 9p follow should stream published event");
    let streamed_event: Value = serde_json::from_str(streamed_line.trim()).unwrap();
    assert_eq!(streamed_event["type"], "ninep.cli.ping");
    assert_eq!(streamed_event["payload"]["ok"], true);
    let _ = follower.kill();
    let _ = follower.wait();
    let _ = reader_thread.join();

    // Session attach (`--session`) inspects the session's namespace, and read-only write fails.
    let session_ls = env
        .cmd()
        .args(["9p", "--session", "session-ninep-test", "ls"])
        .output()
        .unwrap();
    assert!(
        session_ls.status.success(),
        "{}",
        String::from_utf8_lossy(&session_ls.stderr)
    );
    let session_entries: Vec<&str> = std::str::from_utf8(&session_ls.stdout)
        .unwrap()
        .lines()
        .collect();
    assert!(session_entries.contains(&"skills"), "{session_entries:?}");
    assert!(session_entries.contains(&"context"), "{session_entries:?}");
    assert!(session_entries.contains(&"events"), "{session_entries:?}");

    let ro_write = env
        .cmd()
        .args([
            "9p",
            "--session",
            "session-ninep-test",
            "write",
            "skills/help",
            "tamper",
        ])
        .output()
        .unwrap();
    assert!(!ro_write.status.success());

    // Private actor access via --actor/--socket and ANSI_PLUGIN_SOCKET+ANSI_PLUGIN_TOKEN.
    let leased_dir = TempDir::new().unwrap();
    let leased_sock = leased_dir.path().join("private.sock");
    let leased_server = ansi_ninep::Server::bind(&leased_sock).unwrap();
    leased_server
        .add_actor("p-lease-actor", "leased-ok\n")
        .unwrap();
    leased_server
        .link_actor("tok-secret", "p-lease-actor")
        .unwrap();

    let actor_read = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env_remove("ANSI_9P_SOCKET")
        .env_remove("ANSI_PLUGIN_SOCKET")
        .env_remove("ANSI_PLUGIN_TOKEN")
        .args([
            "9p",
            "--socket",
            leased_sock.to_str().unwrap(),
            "--actor",
            "p-lease-actor",
            "read",
            "help",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        actor_read.status.success(),
        "{}",
        String::from_utf8_lossy(&actor_read.stderr)
    );
    assert_eq!(String::from_utf8(actor_read.stdout).unwrap(), "leased-ok\n");

    let leased_read = Command::new(env!("CARGO_BIN_EXE_ansi"))
        .env("ANSI_PLUGIN_SOCKET", &leased_sock)
        .env("ANSI_PLUGIN_TOKEN", "tok-secret")
        .env_remove("ANSI_9P_SOCKET")
        .args(["9p", "read", "help"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        leased_read.status.success(),
        "{}",
        String::from_utf8_lossy(&leased_read.stderr)
    );
    assert_eq!(
        String::from_utf8(leased_read.stdout).unwrap(),
        "leased-ok\n"
    );
}

#[test]
fn cli_models_lists_profiles_auth_readiness_and_doctor_failures_offline() {
    let env = TestEnv::new();

    // Empty workspace & home: `ansi models` prints setup guidance; `models doctor` exits 1.
    let empty_text = env.cmd().arg("models").output().unwrap();
    assert!(empty_text.status.success());
    let empty_stdout = String::from_utf8(empty_text.stdout).unwrap();
    assert!(empty_stdout.contains("[[models]]"), "{empty_stdout}");

    let empty_json = env.cmd().args(["models", "--json"]).output().unwrap();
    assert!(empty_json.status.success());
    let empty_list: Value = serde_json::from_slice(&empty_json.stdout).unwrap();
    assert_eq!(empty_list, serde_json::json!([]));

    let empty_doctor = env
        .cmd()
        .args(["models", "doctor", "--json"])
        .output()
        .unwrap();
    assert!(!empty_doctor.status.success());
    let empty_doc: Value = serde_json::from_slice(&empty_doctor.stdout).unwrap();
    assert_eq!(empty_doc["ok"], false);
    assert_eq!(empty_doc["profiles"], serde_json::json!([]));

    // With ANTHROPIC_API_KEY set, `ansi models` surfaces the auto-detected default.
    let auto_out = env
        .cmd()
        .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
        .args(["models", "--json"])
        .output()
        .unwrap();
    assert!(auto_out.status.success());
    let auto_list: Value = serde_json::from_slice(&auto_out.stdout).unwrap();
    let auto_arr = auto_list.as_array().unwrap();
    assert_eq!(auto_arr.len(), 1);
    assert_eq!(auto_arr[0]["name"], "anthropic");
    assert_eq!(auto_arr[0]["default"], true);
    assert_eq!(auto_arr[0]["source"], "auto-detected");
    assert_eq!(auto_arr[0]["auth"]["ready"], true);

    // Project `ansi.toml` default supersedes `~/.ansi/models.toml` default (only one effective default).
    fs::write(
        env.root.path().join("ansi.toml"),
        concat!(
            "[[models]]\n",
            "name = \"claude\"\n",
            "model = \"claude-sonnet-4-6\"\n",
            "api = \"anthropic-messages\"\n",
            "thinking = \"high\"\n",
            "default = true\n",
        ),
    )
    .unwrap();
    fs::write(
        env.home.path().join(".ansi/models.toml"),
        concat!(
            "[[models]]\n",
            "name = \"codex\"\n",
            "model = \"gpt-5.3-codex\"\n",
            "api = \"codex-responses\"\n",
            "default = true\n",
        ),
    )
    .unwrap();

    let list_json = env
        .cmd()
        .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
        .args(["models", "--json"])
        .output()
        .unwrap();
    assert!(list_json.status.success());
    let profiles: Value = serde_json::from_slice(&list_json.stdout).unwrap();
    let rows = profiles.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "claude");
    assert_eq!(rows[0]["default"], true);
    assert_eq!(rows[0]["thinking"], "high");
    assert_eq!(rows[0]["source"], "ansi.toml");
    assert_eq!(rows[0]["auth"]["ready"], true);
    assert_eq!(rows[1]["name"], "codex");
    assert_eq!(rows[1]["default"], false);
    assert_eq!(rows[1]["source"], "~/.ansi/models.toml");
    assert_eq!(rows[1]["auth"]["ready"], false);

    let list_text = env
        .cmd()
        .env("ANTHROPIC_API_KEY", "sk-ant-test-key")
        .arg("models")
        .output()
        .unwrap();
    assert!(list_text.status.success());
    let rendered = String::from_utf8(list_text.stdout).unwrap();
    assert!(rendered.contains("* claude"), "{rendered}");
    assert!(rendered.contains("thinking=high"), "{rendered}");
    assert!(
        rendered.contains("ready (env ANTHROPIC_API_KEY)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("missing (~/.codex/auth.json"),
        "{rendered}"
    );

    // Missing credentials fail fast in `ansi models doctor` without hitting the network.
    let doc_missing = env
        .cmd()
        .args(["models", "doctor", "claude", "--json"])
        .output()
        .unwrap();
    assert!(!doc_missing.status.success());
    let parsed: Value = serde_json::from_slice(&doc_missing.stdout).unwrap();
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["profiles"][0]["name"], "claude");
    assert_eq!(parsed["profiles"][0]["ok"], false);
    assert!(parsed["profiles"][0]["latency_ms"].is_null());
    assert!(
        parsed["profiles"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("ANTHROPIC_API_KEY"),
        "{parsed}"
    );

    // Unknown profile returns a clear error.
    let unknown = env
        .cmd()
        .args(["models", "doctor", "no-such-profile"])
        .output()
        .unwrap();
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("is not configured"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
}

#[test]
fn cli_models_doctor_probes_live_endpoint_and_reports_latency() {
    let server = support::FakeServer::new(vec![
        support::answer_stream(&["ready."]),
        support::answer_stream(&["ready."]),
        support::answer_stream(&["ready."]),
    ]);
    let env = TestEnv::new();
    fs::write(
        env.root.path().join("ansi.toml"),
        format!(
            concat!(
                "[[models]]\n",
                "name = \"live\"\n",
                "model = \"test-chat\"\n",
                "url = \"{}\"\n",
                "default = true\n",
                "\n",
                "[[models]]\n",
                "name = \"unauthed\"\n",
                "model = \"claude-sonnet-4-6\"\n",
                "api = \"anthropic-messages\"\n",
                "api_key_env = \"MISSING_DOCTOR_TEST_KEY\"\n",
            ),
            server.endpoint
        ),
    )
    .unwrap();

    // Single live profile passes in both text and JSON modes.
    let live_text = env
        .cmd()
        .args(["models", "doctor", "live"])
        .output()
        .unwrap();
    assert!(
        live_text.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&live_text.stdout),
        String::from_utf8_lossy(&live_text.stderr)
    );
    let text = String::from_utf8(live_text.stdout).unwrap();
    assert!(
        text.contains("[ok] * live (test-chat, chat-completions, ansi.toml): ready ("),
        "{text}"
    );

    let live_json = env
        .cmd()
        .args(["models", "doctor", "live", "--json"])
        .output()
        .unwrap();
    assert!(live_json.status.success());
    let doc: Value = serde_json::from_slice(&live_json.stdout).unwrap();
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["profiles"].as_array().unwrap().len(), 1);
    assert_eq!(doc["profiles"][0]["ok"], true);
    assert_eq!(doc["profiles"][0]["detail"], "ready");
    assert!(doc["profiles"][0]["latency_ms"].is_u64());

    // Checking all profiles reports both the passing live probe and the missing-auth failure.
    let all_json = env
        .cmd()
        .args(["models", "doctor", "--json"])
        .output()
        .unwrap();
    assert!(!all_json.status.success());
    let all_doc: Value = serde_json::from_slice(&all_json.stdout).unwrap();
    assert_eq!(all_doc["ok"], false);
    let profiles = all_doc["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0]["name"], "live");
    assert_eq!(profiles[0]["ok"], true);
    assert_eq!(profiles[1]["name"], "unauthed");
    assert_eq!(profiles[1]["ok"], false);
    assert!(
        profiles[1]["detail"]
            .as_str()
            .unwrap()
            .contains("MISSING_DOCTOR_TEST_KEY"),
        "{all_doc}"
    );

    server.finish(3);
}

#[test]
fn cli_init_drives_the_interactive_wizard_and_inline_session() {
    let result = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/init_terminal.py"
        ))
        .arg(env!("CARGO_BIN_EXE_ansi"))
        .arg(env!("CARGO_BIN_EXE_ansi-test-shell-controller"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn cli_init_noninteractive_codex_never_opens_browser_or_saves_invalid_login() {
    let env = TestEnv::new();
    let home = env.home.path().join("custom codex");
    fs::create_dir(&home).unwrap();
    for login in [
        r#"{"OPENAI_API_KEY":"fixture-secret"}"#,
        "bad fixture-secret",
    ] {
        fs::write(home.join("auth.json"), login).unwrap();
        let result = env
            .cmd()
            .env("CODEX_HOME", &home)
            .args([
                "init",
                "--provider",
                "codex",
                "--model",
                "offline",
                "--no-verify",
            ])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(error.contains("codex login --device-auth") && !error.contains("fixture-secret"));
        assert!(result.stdout.is_empty());
        assert!(!env.home.path().join(".ansi/models.toml").exists());
    }
    let login = r#"{"tokens":{"account_id":"test","access_token":"fixture-secret"}}"#;
    fs::write(home.join("auth.json"), login).unwrap();
    let result = env
        .cmd()
        .env("CODEX_HOME", &home)
        .args([
            "init",
            "--provider=codex",
            "--name=liaison",
            "--model=offline",
            "--no-verify",
        ])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(result.stderr.is_empty());
    let profile = fs::read_to_string(env.home.path().join(".ansi/models.toml")).unwrap();
    assert!(profile.contains("liaison") && !profile.contains("fixture-secret"));
    assert_eq!(fs::read_to_string(home.join("auth.json")).unwrap(), login);
}

#[test]
fn cli_init_scripted_and_project_scaffolding_work_offline() {
    let env = TestEnv::new();

    // Unknown provider reports dynamically discovered provider IDs.
    let bad = env
        .cmd()
        .args(["init", "--provider", "does-not-exist"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(bad_err.contains("codex"), "{bad_err}");
    assert!(bad_err.contains("gemini"), "{bad_err}");
    assert!(bad_err.contains("openai-compatible"), "{bad_err}");

    // Scripted Anthropic setup using env var reference.
    let first = env
        .cmd()
        .args([
            "init",
            "--provider",
            "anthropic",
            "--api-key-env",
            "ANTHROPIC_API_KEY",
            "--model",
            "claude-sonnet-4-6",
            "--no-verify",
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    // Scripted Gemini setup reading API key from stdin, promoting to default.
    let mut gemini_child = env
        .cmd()
        .args([
            "init",
            "--provider",
            "gemini",
            "--api-key-stdin",
            "--model",
            "gemini-2.5-pro",
            "--no-verify",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write as _;
        gemini_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"test-gemini-key\n")
            .unwrap();
    }
    let gemini_out = gemini_child.wait_with_output().unwrap();
    assert!(
        gemini_out.status.success(),
        "{}",
        String::from_utf8_lossy(&gemini_out.stderr)
    );

    // OpenAI-compatible normalizes base URL and derives "ollama" slug.
    let ollama = env
        .cmd()
        .args([
            "init",
            "--provider",
            "openai-compatible",
            "--url",
            "http://127.0.0.1:11434",
            "--model",
            "qwen3-coder",
            "--no-default",
            "--no-verify",
        ])
        .output()
        .unwrap();
    assert!(
        ollama.status.success(),
        "{}",
        String::from_utf8_lossy(&ollama.stderr)
    );

    // `ansi models --json` reflects all three profiles with only gemini default.
    let list = env.cmd().args(["models", "--json"]).output().unwrap();
    assert!(list.status.success());
    let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 3, "{rows}");
    assert_eq!(arr[0]["name"], "claude");
    assert_eq!(arr[0]["default"], false);
    assert_eq!(arr[1]["name"], "gemini");
    assert_eq!(arr[1]["default"], true);
    assert_eq!(arr[1]["auth"]["ready"], true);
    assert_eq!(arr[2]["name"], "ollama");
    assert_eq!(arr[2]["url"], "http://127.0.0.1:11434/v1/chat/completions");
    assert_eq!(arr[2]["default"], false);

    // `ansi init --project --yes` scaffolds a valid commit-safe `./ansi.toml`.
    fs::write(
        env.root.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .unwrap();
    let proj = env
        .cmd()
        .args(["init", "--project", "--yes"])
        .output()
        .unwrap();
    assert!(
        proj.status.success(),
        "{}",
        String::from_utf8_lossy(&proj.stderr)
    );
    let toml_text = fs::read_to_string(env.root.path().join("ansi.toml")).unwrap();
    assert!(toml_text.contains("rust:1-slim"), "{toml_text}");
    assert!(!toml_text.contains("api_key ="), "{toml_text}");

    // Refuses to overwrite without `--force`, overwrites with `--force`.
    let clash = env
        .cmd()
        .args(["init", "--project", "--yes"])
        .output()
        .unwrap();
    assert_eq!(clash.status.code(), Some(2));
    let forced = env
        .cmd()
        .args(["init", "--project", "--yes", "--force"])
        .output()
        .unwrap();
    assert!(forced.status.success());
}

#[test]
fn cli_init_live_discovers_newest_model_and_verifies_endpoint() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        // Expect 1 GET /v1/models + 1 POST /v1/chat/completions.
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("GET /v1/models") {
                let body = r#"{"data":[{"id":"older-model","created":1700000000},{"id":"newest-model","created":1770000000}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            } else {
                assert!(
                    req.contains("\"newest-model\""),
                    "expected newest model in verify request: {req}"
                );
                let body = support::answer_stream(&["ready."]);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        }
    });

    let env = TestEnv::new();
    let out = env
        .cmd()
        .args([
            "init",
            "--provider",
            "openai-compatible",
            "--url",
            &format!("http://{addr}"),
            "--name",
            "mock-live",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("newest-model"), "{stdout}");
    assert!(stdout.contains("verified in"), "{stdout}");
    handle.join().unwrap();

    let list = env.cmd().args(["models", "--json"]).output().unwrap();
    let rows: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(rows[0]["name"], "mock-live");
    assert_eq!(rows[0]["model"], "newest-model");
}

#[test]
fn cli_new_scaffolds_agents_and_skills_and_integrates_with_editor() {
    let env = TestEnv::new();

    // Flat workspace agent + scheduled/evented/plugin-granted agent.
    let reviewer = env
        .cmd()
        .args(["new", "agent", "reviewer"])
        .output()
        .unwrap();
    assert!(
        reviewer.status.success(),
        "{}",
        String::from_utf8_lossy(&reviewer.stderr)
    );
    assert!(env.root.path().join("agents/reviewer.md").is_file());

    // Duplicate without --force is rejected.
    let dup = env
        .cmd()
        .args(["new", "agent", "reviewer"])
        .output()
        .unwrap();
    assert_eq!(dup.status.code(), Some(2));

    let nightly = env
        .cmd()
        .args([
            "new",
            "agent",
            "nightly",
            "--description",
            "Nightly docs refresh",
            "--schedule",
            "0 9 * * 1",
            "--on",
            "github.push",
            "--emits",
            "docs.updated",
            "--plugin",
            "gmail:read,write",
            "--runner",
            "claude",
        ])
        .output()
        .unwrap();
    assert!(
        nightly.status.success(),
        "{}",
        String::from_utf8_lossy(&nightly.stderr)
    );

    // Directory-backed agent with bin/, hooks/, skills/.
    let worker = env
        .cmd()
        .args(["new", "agent", "worker", "--dir"])
        .output()
        .unwrap();
    assert!(
        worker.status.success(),
        "{}",
        String::from_utf8_lossy(&worker.stderr)
    );
    assert!(env.root.path().join("agents/worker/AGENT.md").is_file());
    assert!(env.root.path().join("agents/worker/bin").is_dir());
    assert!(env.root.path().join("agents/worker/hooks").is_dir());
    assert!(env.root.path().join("agents/worker/skills").is_dir());

    // Global default agent (`~/.ansi/agents/default.md`).
    let global_default = env
        .cmd()
        .args(["new", "agent", "default", "--global"])
        .output()
        .unwrap();
    assert!(
        global_default.status.success(),
        "{}",
        String::from_utf8_lossy(&global_default.stderr)
    );
    assert!(env.home.path().join(".ansi/agents/default.md").is_file());

    // Workspace skill with executable bin helper + reserved name rejection.
    let skill = env
        .cmd()
        .args(["new", "skill", "code-review", "--bin"])
        .output()
        .unwrap();
    assert!(
        skill.status.success(),
        "{}",
        String::from_utf8_lossy(&skill.stderr)
    );
    assert!(
        env.root
            .path()
            .join("skills/code-review/SKILL.md")
            .is_file()
    );
    let bin_path = env.root.path().join("skills/code-review/bin/code-review");
    assert!(bin_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&bin_path).unwrap().permissions().mode() & 0o111;
        assert_ne!(mode, 0, "skill bin helper must be executable");
    }

    let reserved = env.cmd().args(["new", "skill", "help"]).output().unwrap();
    assert_eq!(reserved.status.code(), Some(2));

    // Verify `ansi agents` and `ansi doctor` accept every scaffolded artifact cleanly.
    let agents_out = env.cmd().args(["agents", "--json"]).output().unwrap();
    assert!(
        agents_out.status.success(),
        "{}",
        String::from_utf8_lossy(&agents_out.stderr)
    );
    let agents_json: Value = serde_json::from_slice(&agents_out.stdout).unwrap();
    let slugs: Vec<&str> = agents_json["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["slug"].as_str().unwrap())
        .collect();
    assert!(slugs.contains(&"reviewer"), "{slugs:?}");
    assert!(slugs.contains(&"nightly"), "{slugs:?}");
    assert!(slugs.contains(&"worker"), "{slugs:?}");

    let doctor_out = env.cmd().args(["doctor", "--json"]).output().unwrap();
    assert!(
        doctor_out.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_json: Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
    let skills_check = doctor_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "skills")
        .unwrap();
    assert_eq!(skills_check["status"], "ok", "{skills_check}");
    assert!(
        skills_check["detail"]
            .as_str()
            .unwrap()
            .contains("1 usable skill"),
        "{skills_check}"
    );

    // Explicit `--edit` runs `$EDITOR` (with args) and re-validates on close.
    let editor_script = env.home.path().join("fake-editor.sh");
    fs::write(
        &editor_script,
        "#!/bin/sh\nif [ \"$1\" = \"--break\" ]; then\n  printf '%s\\n' '---' 'unknown_key: 1' '---' > \"$2\"\nelse\n  printf '%s\\n' \"$1\" >> \"$2\"\nfi\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&editor_script, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let edited = env
        .cmd()
        .env_remove("VISUAL")
        .env(
            "EDITOR",
            format!("{} 'Custom instructions.'", editor_script.display()),
        )
        .args(["new", "agent", "edited", "--edit"])
        .output()
        .unwrap();
    assert!(
        edited.status.success(),
        "{}",
        String::from_utf8_lossy(&edited.stderr)
    );
    let edited_text = fs::read_to_string(env.root.path().join("agents/edited.md")).unwrap();
    assert!(
        edited_text.contains("Custom instructions."),
        "{edited_text}"
    );

    // Post-edit validation catches malformed frontmatter introduced in the editor.
    let broken_edit = env
        .cmd()
        .env_remove("VISUAL")
        .env("EDITOR", format!("{} --break", editor_script.display()))
        .args(["new", "agent", "broken-edit", "--edit"])
        .output()
        .unwrap();
    assert_eq!(broken_edit.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&broken_edit.stderr).contains("validation error"),
        "{}",
        String::from_utf8_lossy(&broken_edit.stderr)
    );
    assert!(env.root.path().join("agents/broken-edit.md").is_file());

    // `--edit` with no editor configured fails cleanly without leaving a partial file.
    let no_editor = env
        .cmd()
        .env_remove("VISUAL")
        .env_remove("EDITOR")
        .args(["new", "agent", "never-created", "--edit"])
        .output()
        .unwrap();
    assert_eq!(no_editor.status.code(), Some(2));
    assert!(!env.root.path().join("agents/never-created.md").exists());
}
