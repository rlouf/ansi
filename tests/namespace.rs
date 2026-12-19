//! The namespace a runtime serves is a contract, `spec/namespace-v1.md`:
//! frontends, scripts, and the model in the VM all read it by path. This
//! walks a live runtime's tree from both places a client attaches, the root
//! and a session, and holds it to `spec/vectors/namespace/tree.json`.
//!
//! A change that adds, removes, or retypes a path fails here until the
//! vector, and the spec beside it, say so. Adding a path is compatible and
//! keeps the version; removing, renaming, or retyping one is not, and needs
//! a new version. Run with `ANSI_BLESS_NAMESPACE=1` to rewrite the vector
//! from what the runtime serves, then review the diff.

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ansi::host::runtime_services::RuntimePaths;
use ansi_ninep::{ActionReply, ActionRequest, Client, Endpoint};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "support/acp.rs"]
mod acp;
mod support;

const VECTOR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/spec/vectors/namespace/tree.json"
);

struct Runtime {
    home: TempDir,
    root: TempDir,
    database: PathBuf,
    server: Child,
    tcp: Option<SocketAddr>,
}

impl Runtime {
    fn start() -> Self {
        Self::start_with_agent(false)
    }

    fn start_with_agent(authored: bool) -> Self {
        Self::start_with_options(authored, false)
    }

    fn start_with_options(authored: bool, tcp: bool) -> Self {
        Self::with_model(authored, tcp, "http://127.0.0.1:1/v1/chat/completions")
    }

    fn with_model(authored: bool, tcp: bool, model: &str) -> Self {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        if authored {
            fs::create_dir(root.path().join("agents")).unwrap();
            fs::write(
                root.path().join("agents/researcher.md"),
                "---\nname: Researcher\ndescription: Test researcher\nmodel: absent\n---\nTest agent.\n",
            )
            .unwrap();
            fs::write(
                root.path().join("agents/reviewer.md"),
                "---\nname: Reviewer\nmodel: absent\ninput:\n  schema:\n    type: object\n    properties:\n      number: {type: integer}\n    required: [number]\n    additionalProperties: false\n---\nReview.\n",
            )
            .unwrap();
        }
        fs::write(root.path().join("ansi.toml"),format!("[[models]]\nname = \"absent\"\nmodel = \"absent\"\nurl = \"{model}\"\ndefault = true\n")).unwrap();
        let database = home.path().join(".ansi/ansi.sqlite");
        let mut runtime = Self {
            server: Command::new("true").spawn().unwrap(),
            home,
            root,
            database,
            tcp: None,
        };
        let mut command = runtime.command();
        command.args(["runtime", "serve"]).stdout(Stdio::null());
        if tcp {
            command
                .args(["--listen", "127.0.0.1:0"])
                .stderr(Stdio::piped());
        } else {
            command.stderr(Stdio::null());
        }
        runtime.server = command.spawn().unwrap();
        if tcp {
            let stderr = runtime.server.stderr.take().unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Some(address) = line.strip_prefix("9P listening on ")
                        && let Ok(address) = address.parse::<SocketAddr>()
                    {
                        let _sent = send.send(address);
                    }
                }
            });
            runtime.tcp = Some(receive.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        let started = Instant::now();
        while !runtime
            .command()
            .args(["runtime", "status"])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the runtime must start within ten seconds"
            );
            assert!(
                runtime.server.try_wait().unwrap().is_none(),
                "the runtime exited while starting"
            );
            thread::sleep(Duration::from_millis(20));
        }
        runtime
    }

    fn command(&self) -> Command {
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
            .env_remove("ANSI_EXECUTOR_LEASE")
            .stdin(Stdio::null());
        command
    }

    fn socket(&self) -> PathBuf {
        RuntimePaths::for_database(&self.database)
            .unwrap()
            .socket()
            .to_path_buf()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _stopped = self.command().args(["runtime", "stop"]).output();
        let _waited = self.server.wait();
    }
}

/// What a client can do with a path: list it, read it, or also write it.
fn kind(client: &mut Client, path: &str) -> &'static str {
    let mode = client.mode(path).unwrap();
    if mode & 0o170_000 == 0o040_000 {
        "directory"
    } else if mode & 0o222 != 0 {
        "control"
    } else {
        "file"
    }
}

/// Replaces a name the runtime generates with the placeholder the spec uses
/// for it; `parent` is the normalized path of the directory holding it.
fn placeholder(parent: &str, name: &str, session: &str) -> Option<&'static str> {
    if name == session {
        return Some("{session}");
    }
    if parent.is_empty() && name.starts_with("p-") {
        return Some("{actor}");
    }
    if parent.ends_with("turns") && name.parse::<u64>().is_ok() {
        return Some("{turn}");
    }
    match parent {
        "journal/queue" => Some("{queue_item}"),
        "journal/events" => Some("{event}"),
        "journal/objects" => Some("{object}"),
        "project/revisions" => Some("{revision}"),
        "consumers" => Some("{consumer}"),
        _ => None,
    }
}

fn walk(client: &mut Client, path: &str, shown: &str, session: &str, out: &mut Vec<Value>) {
    for name in client.list(path).unwrap() {
        let child = if path.is_empty() {
            name.clone()
        } else {
            format!("{path}/{name}")
        };
        let label = placeholder(shown, &name, session).unwrap_or(&name);
        let shown_child = if shown.is_empty() {
            label.to_owned()
        } else {
            format!("{shown}/{label}")
        };
        let kind = kind(client, &child);
        if out.iter().any(|entry| entry[0] == shown_child.as_str()) {
            continue;
        }
        out.push(json!([shown_child, kind]));
        // An actor at the root is a session's namespace, walked on its own.
        if kind == "directory" && label != "{actor}" {
            walk(client, &child, &shown_child, session, out);
        }
    }
}

fn tree(socket: &Path, attach: &str, session: &str) -> Vec<Value> {
    let mut client = Client::attach(socket, attach).unwrap();
    let mut out = Vec::new();
    walk(&mut client, "", "", session, &mut out);
    out.sort_by(|left, right| left[0].as_str().cmp(&right[0].as_str()));
    out
}

#[test]
fn the_served_namespace_matches_its_specification() {
    let runtime = Runtime::start();
    // One prompt makes a session with a turn, so the per-session and
    // per-turn files are served too.
    let _failed = runtime.command().arg("hello").output().unwrap();
    let socket = runtime.socket();
    let mut root = Client::attach(&socket, "").unwrap();
    let session = root
        .list("sessions")
        .unwrap()
        .into_iter()
        .find(|name| name != "index")
        .expect("the prompt must have made a session");
    let version = String::from_utf8(root.read("version").unwrap()).unwrap();
    let served = json!({
        "version": version.trim(),
        "root": tree(&socket, "", &session),
        "session": tree(&socket, &session, &session),
    });
    if std::env::var_os("ANSI_BLESS_NAMESPACE").is_some() {
        let mut text = serde_json::to_string_pretty(&served).unwrap();
        text.push('\n');
        fs::create_dir_all(Path::new(VECTOR).parent().unwrap()).unwrap();
        fs::write(VECTOR, text).unwrap();
        return;
    }
    let specified: Value = serde_json::from_str(&fs::read_to_string(VECTOR).unwrap()).unwrap();
    assert_eq!(
        served,
        specified,
        "the namespace changed; if that is intended, update spec/namespace-v1.md \
         and rerun with ANSI_BLESS_NAMESPACE=1. Served:\n{}",
        serde_json::to_string_pretty(&served).unwrap()
    );
}

fn session_examples() -> Value {
    serde_json::from_str(include_str!("../spec/vectors/namespace/sessions.json")).unwrap()
}

fn ctl(operation: &Value) -> Result<Value, String> {
    let params = operation["request"]
        .as_object()
        .ok_or("expected a session request")?
        .clone();
    let envelope = ansi::host::SessionEnvelope::parse(params)?;
    Ok(Value::Object(envelope.request.to_ctl_line()))
}

fn check_operations(examples: &Value, tree: &Value) -> Result<(), String> {
    if examples["version"] != tree["version"] {
        return Err("session examples and namespace version disagree".to_owned());
    }
    for (action, example) in examples["operations"].as_object().unwrap() {
        let line = ctl(example)?;
        if line["op"] != *action {
            return Err(format!("wrong action in {action}"));
        }
        let kind = if matches!(action.as_str(), "show" | "list") {
            "file"
        } else {
            "control"
        };
        for scope in ["session", "root"] {
            if scope == "session" && action == "list" {
                continue;
            }
            let path = &example[scope];
            if !tree[scope]
                .as_array()
                .unwrap()
                .contains(&json!([path, kind]))
            {
                return Err(format!(
                    "{action} needs {kind} {path} on {scope} attachment"
                ));
            }
        }
    }
    for kind in ["files", "streams"] {
        for suffix in examples[kind].as_array().unwrap() {
            for (scope, base) in [("root", "sessions/{session}"), ("session", "sessions/self")] {
                let path = format!("{base}/{}", suffix.as_str().unwrap());
                if !tree[scope]
                    .as_array()
                    .unwrap()
                    .contains(&json!([path, "file"]))
                {
                    return Err(format!("missing {kind} entry {path} on {scope} attachment"));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn session_examples_match_rust_and_the_namespace_version() {
    let tree: Value =
        serde_json::from_str(include_str!("../spec/vectors/namespace/tree.json")).unwrap();
    let examples = session_examples();
    check_operations(&examples, &tree).unwrap();
    let mut additional = examples.clone();
    additional["operations"]["send"]["request"]["future"] = json!(1);
    check_operations(&additional, &tree).unwrap();
    let mut invalid = examples.clone();
    invalid["operations"]["send"]["request"]
        .as_object_mut()
        .unwrap()
        .remove("text");
    assert!(check_operations(&invalid, &tree).is_err());
    let mut invalid = examples.clone();
    invalid["operations"]["cancel"]["request"]["cascade"] = json!("true");
    assert!(check_operations(&invalid, &tree).is_err());
    let mut invalid = examples;
    invalid["operations"]["show"]["session"] = json!("sessions/self/renamed");
    assert!(check_operations(&invalid, &tree).is_err());
}

fn assert_summary(reply: &Value, id: &str) {
    assert_eq!(reply["id"], id);
    assert_eq!(reply["session_id"], id);
    assert!(reply["status"].is_string());
    assert!(reply["queue_item_id"].is_string());
    assert!(
        reply
            .get("answer")
            .is_some_and(|v| v.is_null() || v.is_string())
    );
    assert_eq!(reply.get("context"), Some(&Value::Null));
}

#[test]
fn trusted_send_defaults_and_keyed_retries_preserve_identity() {
    let runtime = Runtime::start_with_agent(true);
    let id = uuid::Uuid::new_v4().to_string();
    let mut client = Client::attach(&runtime.socket(), &id).unwrap();
    let examples = session_examples();
    let operations = &examples["operations"];
    let send_example = &operations["send"];
    let record = ctl(send_example).unwrap();
    let line = format!("{record}\n");
    let send = |client: &mut Client| -> Value {
        serde_json::from_slice(
            &client
                .call(send_example["session"].as_str().unwrap(), line.as_bytes())
                .unwrap(),
        )
        .unwrap()
    };
    let first = send(&mut client);
    assert_summary(&first, &id);
    for key in ["event_id", "queue_item_id", "run_id"] {
        assert!(first["queued"][key].is_string(), "missing queued.{key}");
    }
    drop(client);
    // A new connection can retry without knowing whether the first write
    // was accepted. The retained reply must name the same turn and run.
    let mut client = Client::attach(&runtime.socket(), &id).unwrap();
    let repeated = send(&mut client);
    assert_eq!(first["queued"], repeated["queued"]);
    let conflicting = json!({
        "op": "send",
        "agent": "researcher",
        "text": "a different request",
        "key": "same-logical-turn",
    });
    assert!(
        client
            .call("sessions/self/ctl", format!("{conflicting}\n").as_bytes())
            .is_err()
    );
    assert_eq!(first["queued"]["turn"], 1);
    assert_eq!(client.list("sessions/self/turns").unwrap(), vec!["1"]);
    let mut root = Client::attach(&runtime.socket(), "").unwrap();
    let event_id = first["queued"]["event_id"].as_str().unwrap();
    let event: Value =
        serde_json::from_slice(&root.read(&format!("journal/events/{event_id}")).unwrap()).unwrap();
    assert_eq!(event["payload"]["agent_id"], "researcher");
    assert_eq!(event["payload"]["context"]["mode"], "standalone");
    let show = &operations["show"];
    for bytes in [
        client.read(show["session"].as_str().unwrap()).unwrap(),
        root.read(&show["root"].as_str().unwrap().replace("{session}", &id))
            .unwrap(),
    ] {
        let status: Value = serde_json::from_slice(&bytes).unwrap();
        assert_summary(&status, &id);
        assert!(status.get("queued").is_none());
    }
    let cancel = &operations["cancel"];
    let line = format!("{}\n", ctl(cancel).unwrap());
    let reply: Value = serde_json::from_slice(
        &client
            .call(cancel["session"].as_str().unwrap(), line.as_bytes())
            .unwrap(),
    )
    .unwrap();
    assert_summary(&reply, &id);
    assert!(
        client
            .call("sessions/self/ctl", b"{\"op\":\"send\"}\n")
            .is_err()
    );
}

#[test]
fn session_fact_and_admission_examples_work_on_a_live_attachment() {
    let runtime = Runtime::start_with_agent(true);
    let mut client = Client::attach(&runtime.socket(), "a").unwrap();
    let mut root = Client::attach(&runtime.socket(), "").unwrap();
    let examples = session_examples();
    let operations = &examples["operations"];
    for (action, field) in [
        ("send", "queued"),
        ("bind", "workspace"),
        ("name", "name"),
        ("command", "event_id"),
        ("fork", "session"),
    ] {
        let example = &operations[action];
        let wire = format!("{}\n", ctl(example).unwrap());
        let reply: Value = serde_json::from_slice(
            &client
                .call(example["session"].as_str().unwrap(), wire.as_bytes())
                .unwrap(),
        )
        .unwrap();
        assert!(
            reply.get(field).is_some(),
            "{action} response needs {field}: {reply}"
        );
    }
    let admit = &operations["admit"];
    let mut record = admit["request"].as_object().unwrap().clone();
    record.remove("action");
    record.remove("parent");
    let line = format!("{}\n", Value::Object(record));
    let path = client
        .call(admit["session"].as_str().unwrap(), line.as_bytes())
        .unwrap();
    assert!(path.starts_with(b"/sessions/session-"));
    let index = root
        .read(operations["list"]["root"].as_str().unwrap())
        .unwrap();
    let entries: Vec<Value> = String::from_utf8(index)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(entries.len() >= 2, "{entries:?}");

    // The child has a session- id. An exact parent name must take
    // precedence over that prefix when walking from the root.
    client
        .call(
            "sessions/self/ctl",
            b"{\"op\":\"name\",\"name\":\"session-\"}\n",
        )
        .unwrap();
    let status: Value =
        serde_json::from_slice(&root.read("sessions/session-/status").unwrap()).unwrap();
    assert_eq!(status["id"], "a");
}

#[test]
fn an_admission_chooses_what_the_child_is_told_of_its_parent() {
    const MARKER: &str = "PARENT-COMMAND-MARKER";
    let runtime = Runtime::start_with_agent(true);
    let mut parent = Client::attach(&runtime.socket(), "a").unwrap();
    let mut root = Client::attach(&runtime.socket(), "").unwrap();
    let examples = session_examples();
    let send = format!("{}\n", ctl(&examples["operations"]["send"]).unwrap());
    parent.call("sessions/self/ctl", send.as_bytes()).unwrap();
    let command = json!({"op": "command", "record": {
        "id": "marked", "actor": "human", "session": "a",
        "command": format!("echo {MARKER}"), "cwd": "/",
        "started_ms": 1, "completed_ms": 2, "exit_code": 0,
        "outcome": "completed", "executed": true,
    }});
    parent
        .call("sessions/self/ctl", format!("{command}\n").as_bytes())
        .unwrap();

    // Admits a child on `client`'s session and returns its session ID.
    fn admit(client: &mut Client, record: &Value) -> std::io::Result<String> {
        let path = client.call("sessions/new", format!("{record}\n").as_bytes())?;
        Ok(String::from_utf8(path)
            .unwrap()
            .trim()
            .trim_start_matches("/sessions/")
            .to_owned())
    }
    // What the child was told and how the runtime says it was admitted.
    let mut told = |child: &str| -> (Value, Value) {
        let read = |root: &mut Client, file: &str| -> Value {
            serde_json::from_slice(&root.read(&format!("sessions/{child}/{file}")).unwrap())
                .unwrap()
        };
        (read(&mut root, "turns/1/input"), read(&mut root, "status"))
    };

    // Saying nothing keeps the brief, so existing clients see no change.
    let brief = admit(&mut parent, &json!({"objective": "review", "key": "brief"})).unwrap();
    let (envelope, status) = told(&brief);
    assert!(envelope["parent"]["brief"].to_string().contains(MARKER));
    assert_eq!(
        envelope["parent"]["history_reference"],
        "ansi show a --json"
    );
    assert!(status.get("parent_context").is_none(), "{status}");

    // The example admission selects its input and nothing of the parent.
    let example = &examples["explicit_admit"];
    let explicit = admit(&mut parent, example).unwrap();
    let (envelope, status) = told(&explicit);
    assert!(envelope.get("parent").is_none(), "{envelope}");
    assert!(!envelope.to_string().contains(MARKER));
    assert_eq!(envelope["instruction"], example["objective"]);
    assert_eq!(status["parent_context"], "explicit");
    assert_eq!(status["parent_session"], "a");
    assert_eq!(admit(&mut parent, example).unwrap(), explicit);
    let mut changed = example.clone();
    changed["parent_context"] = json!("brief");
    assert!(admit(&mut parent, &changed).is_err());
    changed["parent_context"] = json!("everything");
    changed["key"] = json!("unknown-mode");
    assert!(admit(&mut parent, &changed).is_err());

    // The explicit child passes its mode on and cannot widen it.
    let mut child = Client::attach(&runtime.socket(), &explicit).unwrap();
    assert!(
        admit(
            &mut child,
            &json!({"objective": "nested", "key": "wide", "parent_context": "brief"}),
        )
        .is_err()
    );
    let nested = admit(
        &mut child,
        &json!({"objective": "nested", "key": "inherited"}),
    )
    .unwrap();
    let (envelope, status) = told(&nested);
    assert!(envelope.get("parent").is_none(), "{envelope}");
    assert_eq!(status["parent_context"], "explicit");
    assert_eq!(status["parent_session"], explicit.as_str());
    assert_eq!(status["root_session"], "a");
}

#[test]
fn typed_inputs_are_validated_and_retained() {
    let runtime = Runtime::start_with_agent(true);
    let id = uuid::Uuid::new_v4().to_string();
    let mut client = Client::attach(&runtime.socket(), &id).unwrap();
    let mut record = json!({
        "op": "send",
        "agent": "reviewer",
        "text": "review",
        "key": "review-42",
    });
    let send = |client: &mut Client, record: &Value| {
        client.call("sessions/self/ctl", format!("{record}\n").as_bytes())
    };
    assert!(send(&mut client, &record).is_err());
    record["input"] = json!({"number": "42"});
    assert!(send(&mut client, &record).is_err());
    record["input"] = json!({"number": 42, "extra": true});
    assert!(send(&mut client, &record).is_err());
    record["input"] = json!({"number": 42});
    let reply: Value = serde_json::from_slice(&send(&mut client, &record).unwrap()).unwrap();
    assert_eq!(reply["queued"]["turn"], 1);
    let same: Value = serde_json::from_slice(&send(&mut client, &record).unwrap()).unwrap();
    assert_eq!(reply["queued"], same["queued"]);
    record["input"] = json!({"number": 43});
    assert!(send(&mut client, &record).is_err());
    assert_eq!(client.list("sessions/self/turns").unwrap(), vec!["1"]);
    let mut root = Client::attach(&runtime.socket(), "").unwrap();
    let event_id = reply["queued"]["event_id"].as_str().unwrap();
    let event: Value =
        serde_json::from_slice(&root.read(&format!("journal/events/{event_id}")).unwrap()).unwrap();
    assert_eq!(event["payload"]["input"], json!({"number": 42}));
    let followup = json!({"op": "send", "text": "Explain your review."});
    let reply: Value = serde_json::from_slice(&send(&mut client, &followup).unwrap()).unwrap();
    assert_eq!(reply["queued"]["turn"], 2);
}

/// Reads the durable intent, not the current worker status (which may race
/// with a test). Session, run and event identities legitimately differ.
fn intent(root: &mut Client, session: &str, turn: u64) -> Value {
    let item: Value = serde_json::from_slice(
        &root
            .read(&format!("sessions/{session}/turns/{turn}/item.json"))
            .unwrap(),
    )
    .unwrap();
    let event_id = item["event_id"].as_str().unwrap();
    let event: Value =
        serde_json::from_slice(&root.read(&format!("journal/events/{event_id}")).unwrap()).unwrap();
    json!({
        "event_type": event["type"],
        "message": event["payload"]["message"],
        "input": event["payload"]["input"],
        "agent": item["target_agent"],
        "revision": item["project_revision"],
        "context": event["payload"]["context"],
        "locks": item["lock_keys"],
    })
}

#[test]
fn namespace_transports_and_clients_have_equivalent_effects() {
    let runtime = Runtime::start_with_options(true, true);
    let endpoint = Endpoint::Tcp(runtime.tcp.unwrap());
    let mut root = Client::attach(&runtime.socket(), "").unwrap();
    let mut remote = Client::attach_endpoint(&endpoint, "").unwrap();
    assert_eq!(
        root.read("version").unwrap(),
        remote.read("version").unwrap()
    );

    let examples = session_examples();
    let record = &examples["typed_send"];
    let wire = format!("{record}\n");
    let submit = |client: &mut Client| {
        let receipt: Value =
            serde_json::from_slice(&client.call("sessions/self/ctl", wire.as_bytes()).unwrap())
                .unwrap();
        assert_eq!(receipt["queued"]["turn"], 1);
    };
    let mut local_session = Client::attach(&runtime.socket(), "equivalence-local").unwrap();
    submit(&mut local_session);
    let mut tcp_session = Client::attach_endpoint(&endpoint, "equivalence-tcp").unwrap();
    submit(&mut tcp_session);
    let output = runtime
        .command()
        .args([
            "9p",
            "--session",
            "equivalence-cli",
            "ctl",
            "sessions/self/ctl",
            &wire,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let expected = intent(&mut root, "equivalence-local", 1);
    assert_eq!(expected, intent(&mut root, "equivalence-tcp", 1));
    assert_eq!(expected, intent(&mut root, "equivalence-cli", 1));

    // The typed command and the raw control file share admission semantics.
    let followup = json!({"op": "send", "text": "again", "input": {"number": 43}, "key": "next"});
    local_session
        .call("sessions/self/ctl", format!("{followup}\n").as_bytes())
        .unwrap();
    let reply = tcp_session
        .invoke_action(
            ".actions/sessions/send",
            &ActionRequest {
                key: Some("next".to_owned()),
                input: json!({"session": "self", "text": "again", "input": {"number": 43}}),
            },
        )
        .unwrap();
    assert!(matches!(reply, ActionReply::Sync { .. }), "{reply:?}");
    assert_eq!(
        intent(&mut root, "equivalence-local", 2),
        intent(&mut root, "equivalence-tcp", 2)
    );

    // Cargo's library suite does not require Python; CI opts into the SDK
    // interoperability test, which uses the real runtime rather than a mock.
    if std::env::var_os("ANSI_TEST_PYTHON_SDK").is_some() {
        let output = Command::new("python3")
            .arg("-c")
            .arg(
                r#"import asyncio, json, sys
from ansi import Runtime
async def main():
    async with Runtime.connect(sys.argv[1]) as runtime:
        example = json.loads(sys.argv[2])
        session = await runtime.spawn(example["agent"], session_id="equivalence-python")
        turn = await session.send(example["text"], input=example["input"], key=example["key"])
        assert turn.id == 1
        assert await turn.input() == example["input"]
        assert (await session.status())["session_id"] == session.id
        assert (await session.fork(1)).id != session.id
        child = await session.delegate("check", input=example["input"], key="delegated")
        status = await child.status()
        assert status["parent_session"] == session.id, status
        assert status["parent_context"] == "explicit", status
        told = json.loads(await child.namespace.read("sessions/self/turns/1/input"))
        assert "parent" not in told and told["instruction"] == "check", told
        again = await session.delegate("check", input=example["input"], key="delegated")
        assert again.id == child.id
asyncio.run(main())
"#,
            )
            .arg(runtime.tcp.unwrap().to_string())
            .arg(record.to_string())
            .env(
                "PYTHONPATH",
                concat!(env!("CARGO_MANIFEST_DIR"), "/sdk/python"),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(expected, intent(&mut root, "equivalence-python", 1));
    }
}

#[test]
fn standalone_clients_share_sessions_without_a_local_runtime_or_workspace() {
    let (url, model) = support::scripted_model(
        [
            "ready",
            "first answer",
            "second answer",
            "third answer",
            "fourth answer",
        ]
        .map(|text| support::answer_stream(&[text]))
        .into(),
        Duration::from_millis(20),
    );
    let runtime = Runtime::with_model(true, true, &url);
    let tcp = format!("tcp://{}", runtime.tcp.unwrap());
    let unix = format!("unix://{}", runtime.socket().display());
    let isolated = TempDir::new().unwrap();
    let cli = Path::new(env!("CARGO_BIN_EXE_ansi"));
    for name in ["ansi", "ansi-acp"] {
        fs::copy(cli.with_file_name(name), isolated.path().join(name)).unwrap();
    }
    let command = |name: &str| {
        let mut cmd = Command::new(isolated.path().join(name));
        cmd.current_dir(isolated.path())
            .env_clear()
            .stdin(Stdio::null());
        cmd
    };
    let run = |args: &[&str]| {
        let output = command("ansi").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let submitted = run(&[
        "--connect",
        &tcp,
        "--agent",
        "reviewer",
        "--key",
        "first",
        "--input",
        r#"{"number":42}"#,
        "--no-wait",
        "first prompt",
    ]);
    let receipt: Value = serde_json::from_str(&submitted).unwrap();
    let id = receipt["session"].as_str().unwrap();
    let mut actor = Client::attach(&runtime.socket(), id).unwrap();
    assert_eq!(
        actor
            .read("sessions/self/turns/1/answer")
            .unwrap()
            .trim_ascii(),
        b"first answer"
    );
    let retry = run(&[
        "--connect",
        &unix,
        "--resume",
        id,
        "--key",
        "first",
        "--input",
        r#"{"number":42}"#,
        "--no-wait",
        "first prompt",
    ]);
    assert_eq!(serde_json::from_str::<Value>(&retry).unwrap(), receipt);
    let mut acp = acp::AcpClient::spawn(command("ansi-acp").args([
        "--connect",
        &tcp,
        "--agent",
        "researcher",
        "-C",
        "/nonexistent/editor/path",
    ]));
    let mut request = |id, method: &str, params| {
        let (reply, updates) = acp.request(id, method, params);
        assert!(reply.get("error").is_none(), "{reply}");
        (reply["result"].clone(), updates)
    };
    request(1, "initialize", json!({"protocolVersion":1}));
    let (_, history) = request(
        2,
        "session/load",
        json!({"sessionId":id,"cwd":"/never/mounted"}),
    );
    assert!(json!(history).to_string().contains("first answer"));
    let prompt =
        |name: &str| json!({"sessionId":name,"prompt":[{"type":"text","text":"continue"}]});
    let (result, updates) = request(3, "session/prompt", prompt(id));
    assert_eq!(result["stopReason"], "end_turn");
    assert!(json!(updates).to_string().contains("second answer"));
    let (created, _) = request(4, "session/new", json!({"cwd":"/never/mounted"}));
    let other = created["sessionId"].as_str().unwrap();
    let (result, _) = request(5, "session/prompt", prompt(other));
    assert_eq!(result["stopReason"], "end_turn");
    acp.finish();
    let history = run(&["--connect", &unix, "show", id]);
    assert!(history.contains("second answer"), "{history}");
    assert!(run(&["--connect", &tcp, "show", other]).contains("third answer"));
    let answer = run(&["--connect", &unix, "--resume", other, "another turn"]);
    assert_eq!(answer.trim(), "fourth answer");
    let requests = model.join().unwrap();
    assert_eq!(requests[0]["messages"][0]["content"], "Reply with ready.");
    assert_eq!(requests.len(), 5);
    assert_eq!(fs::read_dir(isolated.path()).unwrap().count(), 2);
}
