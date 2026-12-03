use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use ansi_action::{
    ACTION_SPEC_VERSION, ActionErrorCode, ActionReply, ActionRequest, ActionSpec,
    DeliverySemantics, Effect, InvocationState,
};
use ansi_ninep::{Action, ActionOutcome, Client, Entry, Invocation, Listing, Server, action_entry};
use serde_json::{Value, json};

struct StaticDir(BTreeMap<String, Entry>);

impl Listing for StaticDir {
    fn entries(&self) -> io::Result<Vec<(String, Entry)>> {
        Ok(self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
    fn lookup(&self, name: &str) -> io::Result<Option<Entry>> {
        Ok(self.0.get(name).cloned())
    }
}

struct SyncAction;

impl Action for SyncAction {
    fn spec(&self) -> ActionSpec {
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "demo.sync".parse().unwrap(),
            description: "Synchronous typed action.".to_owned(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 10 }
                }
            }),
            output_schema: None,
            effects: vec![Effect::runtime_observe()],
            delivery: DeliverySemantics::Idempotent,
        }
    }

    fn invoke(&self, _key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        Ok(ActionOutcome::Sync {
            result: json!({"echo": input}),
        })
    }
}

struct AsyncAction;

impl Action for AsyncAction {
    fn spec(&self) -> ActionSpec {
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "demo.async".parse().unwrap(),
            description: "Asynchronous typed action.".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": { "delay_ms": { "type": "integer", "minimum": 0 } }
            }),
            output_schema: None,
            effects: vec![Effect::external_observe()],
            delivery: DeliverySemantics::IdempotentWithKey,
        }
    }

    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        let id = key.unwrap_or("inv-1").to_owned();
        let inv = Arc::new(Invocation::new(id, input.clone()));
        let delay_ms = input.get("delay_ms").and_then(Value::as_u64).unwrap_or(20);
        let worker = Arc::clone(&inv);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(delay_ms));
            if worker
                .cancellation()
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                worker.finish(json!({"cancelled": true}), "cancelled");
            } else {
                worker.finish(json!({"ok": true, "value": 42}), "succeeded");
            }
        });
        Ok(ActionOutcome::Async {
            invocation: inv,
            state: InvocationState::Running,
            resource_path: None,
        })
    }
}

#[test]
fn typed_action_validates_returns_structured_errors_and_streams_async_results() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("ninep.sock");
    let server = Server::bind(&socket).unwrap();
    server.add_actor("actor-1", "help\n").unwrap();

    let mut demo = BTreeMap::new();
    demo.insert(
        "sync".to_owned(),
        action_entry(Arc::new(SyncAction), "/.actions/demo/sync"),
    );
    demo.insert(
        "async".to_owned(),
        action_entry(Arc::new(AsyncAction), "/.actions/demo/async"),
    );
    let mut actions = BTreeMap::new();
    actions.insert(
        "demo".to_owned(),
        Entry::Directory(Arc::new(StaticDir(demo))),
    );
    server
        .mount(
            "actor-1",
            ".actions",
            Entry::Directory(Arc::new(StaticDir(actions))),
        )
        .unwrap();

    let mut client = Client::connect(&socket, "actor-1").unwrap();
    let listed = client.list_actions().unwrap();
    assert_eq!(
        listed,
        vec!["demo.async".parse().unwrap(), "demo.sync".parse().unwrap(),]
    );

    let spec = client.describe_action("/.actions/demo/sync").unwrap();
    assert_eq!(spec.id.as_str(), "demo.sync");

    // Validation failure returns structured JSON refusal, not raw POSIX EINVAL.
    let refused = client
        .invoke_action(
            "/.actions/demo/sync",
            &ActionRequest {
                key: None,
                input: json!({"query": "ok", "limit": 99}),
            },
        )
        .unwrap();
    match refused {
        ActionReply::Refused { ok, error } => {
            assert!(!ok);
            assert_eq!(error.code, ActionErrorCode::ValidationFailed);
            assert_eq!(error.field.as_deref(), Some("limit"));
        }
        other => panic!("expected Refused, got {other:?}"),
    }

    // Valid sync call returns result and resource ref.
    let ok = client
        .invoke_action(
            "/.actions/demo/sync",
            &ActionRequest {
                key: None,
                input: json!({"query": "9p", "limit": 2}),
            },
        )
        .unwrap();
    match ok {
        ActionReply::Sync { ok, result } => {
            assert!(ok);
            assert_eq!(result["echo"]["query"], "9p");
        }
        other => panic!("expected Sync, got {other:?}"),
    }

    // Async call admits, then reading `result` blocks until worker finishes.
    let admitted = client
        .invoke_action(
            "/.actions/demo/async",
            &ActionRequest {
                key: Some("k-async".to_owned()),
                input: json!({"delay_ms": 30}),
            },
        )
        .unwrap();
    let resource_path = match admitted {
        ActionReply::Async {
            ok,
            invocation_id,
            resource_path,
            state,
            ..
        } => {
            assert!(ok);
            assert_eq!(invocation_id, "k-async");
            assert_eq!(state, InvocationState::Running);
            resource_path
        }
        other => panic!("expected Async, got {other:?}"),
    };

    let result_bytes = client.read(&format!("{resource_path}/result")).unwrap();
    let result_json: Value = serde_json::from_slice(&result_bytes).unwrap();
    assert_eq!(result_json["value"], 42);
    let status_bytes = client.read(&format!("{resource_path}/status")).unwrap();
    let status_json: Value = serde_json::from_slice(&status_bytes).unwrap();
    assert_eq!(status_json["state"], "succeeded");
}

#[test]
fn ansi_invoke_runs_help_describe_flags_async_wait_and_atomic_output() {
    use ansi_action::cli::exit_code;
    use ansi_ninep::invoke::{InvokeTransport, run_invoke};

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("ninep.sock");
    let server = Server::bind(&socket).unwrap();
    server.add_actor("actor-1", "help\n").unwrap();

    let mut demo = BTreeMap::new();
    demo.insert(
        "sync".to_owned(),
        action_entry(Arc::new(SyncAction), "/.actions/demo/sync"),
    );
    demo.insert(
        "async".to_owned(),
        action_entry(Arc::new(AsyncAction), "/.actions/demo/async"),
    );
    let mut actions = BTreeMap::new();
    actions.insert(
        "demo".to_owned(),
        Entry::Directory(Arc::new(StaticDir(demo))),
    );
    server
        .mount(
            "actor-1",
            ".actions",
            Entry::Directory(Arc::new(StaticDir(actions))),
        )
        .unwrap();

    let transport = InvokeTransport::NinepSocket {
        socket,
        actor: "actor-1".to_owned(),
    };
    let invoke = |args: &[&str], stdin_bytes: &[u8]| -> (u8, String, String) {
        let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut stdin = stdin_bytes;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_invoke(&transport, &argv, &mut stdin, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    };

    // list
    let (code, out, err) = invoke(&["list"], b"");
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    assert_eq!(out, "/tools/demo/async\n/tools/demo/sync\n");

    // --help
    let (code, out, _) = invoke(&["/tools/demo/sync", "--help"], b"");
    assert_eq!(code, exit_code::SUCCESS);
    assert!(out.contains("Usage: /tools/demo/sync --query STRING"));
    assert!(out.contains("Action: demo.sync"));

    // --ansi-describe
    let (code, out, _) = invoke(&["/tools/demo/sync", "--ansi-describe"], b"");
    assert_eq!(code, exit_code::SUCCESS);
    let described: ActionSpec = serde_json::from_str(&out).unwrap();
    assert_eq!(described.id.as_str(), "demo.sync");

    // Schema flag execution
    let (code, out, err) = invoke(
        &["/tools/demo/sync", "--query", "hello", "--limit", "3"],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["echo"]["query"], "hello");
    assert_eq!(body["echo"]["limit"], 3);

    // Validation failure surfaces field message and exits USAGE (2)
    let (code, out, err) = invoke(
        &["/tools/demo/sync", "--query", "hello", "--limit", "99"],
        b"",
    );
    assert_eq!(code, exit_code::USAGE);
    assert!(out.is_empty());
    assert!(err.contains("limit"), "stderr: {err}");

    // --ansi-input - reads raw JSON from stdin
    let (code, out, err) = invoke(
        &["/tools/demo/sync", "--ansi-input", "-"],
        br#"{"query":"stdin-json","limit":1}"#,
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["echo"]["query"], "stdin-json");

    // Async --ansi-no-wait + wait + atomic --ansi-output
    let (code, receipt, err) = invoke(
        &[
            "/tools/demo/async",
            "--delay-ms",
            "20",
            "--ansi-no-wait",
            "--ansi-key",
            "inv-42",
        ],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let receipt = receipt.trim();
    assert_eq!(receipt, "/.actions/demo/async/inv-42");

    let out_file = dir.path().join("result.json");
    let (code, out, err) = invoke(
        &["wait", receipt, "--ansi-output", out_file.to_str().unwrap()],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    assert!(out.is_empty());
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    assert_eq!(saved["value"], 42);

    // Without --ansi-force, refuses overwriting existing file
    let (code, _, _) = invoke(
        &["wait", receipt, "--ansi-output", out_file.to_str().unwrap()],
        b"",
    );
    assert_eq!(code, exit_code::REFUSED);
}
