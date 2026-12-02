//! End-to-end integration tests for Phase 4 operational CLI commands and root
//! `journal/stream` 9P streaming: `ansi events emit/tail/trace/root/descendants/requeue`,
//! `ansi agents graph`, and `ansi doctor`.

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
            .env_remove("OPENROUTER_API_KEY")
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
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !self.cmd().arg("status").output().unwrap().status.success() {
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
            .arg("stop")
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
    assert!(tail_text.contains("custom.ping"));
    assert!(tail_text.contains("custom.pong"));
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
