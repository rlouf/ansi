//! End-to-end integration tests for Phase 4 operational CLI commands and root
//! `journal/stream` 9P streaming: `ansi events emit/tail/trace/root/descendants/requeue`,
//! `ansi agents graph`, `ansi blame`, and `ansi doctor`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ansi::host::runtime_services::RuntimePaths;
use ansi_dispatch::{
    DeliveryMerged, DeliveryPrepared, Dispatch, QueueItemId, RunId, RuntimeEventIdentity, SessionId,
};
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

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@localhost")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@localhost")
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn cli_events_emit_stream_trace_root_descendants_and_agents_graph() {
    let env = TestEnv::new();
    fs::create_dir_all(env.root.path().join("agents")).unwrap();
    fs::write(
        env.root.path().join("agents/triage.md"),
        "---\naccepts: hook.received\npublishes: ticket.triaged\n---\nTriage.\n",
    )
    .unwrap();
    fs::write(
        env.root.path().join("agents/responder.md"),
        "---\naccepts: ticket.triaged\npublishes: reply.post\n---\nRespond.\n",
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
fn cli_blame_and_doctor_report_provenance_and_health() {
    let env = TestEnv::new();
    fs::create_dir_all(env.root.path().join("agents")).unwrap();
    fs::create_dir_all(env.root.path().join("docs")).unwrap();
    fs::write(env.root.path().join("docs/guide.md"), "updated by agent\n").unwrap();
    fs::write(
        env.root.path().join("agents/docs.md"),
        "---\naccepts: docs.sync\nwrites: docs/*.md\n---\nSync docs.\n",
    )
    .unwrap();
    git(env.root.path(), &["init", "-b", "main"]);
    git(env.root.path(), &["add", "."]);
    git(
        env.root.path(),
        &["commit", "-m", "docs update\n\nAnsi-Delivery: del_docs_1"],
    );
    let sha = git(env.root.path(), &["rev-parse", "HEAD"]);

    // Seed dispatch with the matching event + merged delivery.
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
    dispatch
        .record_delivery_prepared(
            RuntimeEventIdentity::new("rt_prep_1", 101).unwrap(),
            &DeliveryPrepared {
                delivery_id: "del_docs_1".to_owned(),
                queue_item_id: "qi_evt_docs_1_docs".parse::<QueueItemId>().unwrap(),
                event_id: "evt_docs_1".to_owned(),
                target_agent: "docs".to_owned(),
                session_id: Some("sess_docs_1".parse::<SessionId>().unwrap()),
                run_id: Some("run_docs_1".parse::<RunId>().unwrap()),
                stage_id: "0123456789ab".to_owned(),
                stage_path: "/tmp/stage/work".to_owned(),
                base_path: env.root.path().display().to_string(),
                landing_policy: "commit".to_owned(),
                branch: Some("main".to_owned()),
            },
        )
        .unwrap();
    dispatch
        .record_delivery_merged(
            RuntimeEventIdentity::new("rt_merge_1", 102).unwrap(),
            &DeliveryMerged {
                delivery_id: "del_docs_1".to_owned(),
                commit_sha: Some(sha.clone()),
                branch: Some("main".to_owned()),
                files: vec!["docs/guide.md".to_owned()],
            },
        )
        .unwrap();
    drop(dispatch);

    // `ansi blame docs/guide.md --json`
    let blame_out = env
        .cmd()
        .args(["blame", "docs/guide.md", "--json"])
        .output()
        .unwrap();
    assert!(
        blame_out.status.success(),
        "{}",
        String::from_utf8_lossy(&blame_out.stderr)
    );
    let blame: Value = serde_json::from_slice(&blame_out.stdout).unwrap();
    assert_eq!(blame["deliveries"][0]["delivery_id"], "del_docs_1");
    assert_eq!(blame["deliveries"][0]["agent"], "docs");
    assert_eq!(blame["deliveries"][0]["event_type"], "docs.sync");
    assert_eq!(blame["git_commits"][0]["commit_sha"], sha);
    assert_eq!(blame["git_commits"][0]["delivery_id"], "del_docs_1");

    // `ansi doctor --json` passes cleanly on a valid workspace + verified DB.
    let doctor_out = env.cmd().args(["doctor", "--json"]).output().unwrap();
    assert!(
        doctor_out.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor: Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
    assert_eq!(doctor["ok"], true);
}
