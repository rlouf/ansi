use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ansi_ninep::action::cli::exit_code;
use ansi_ninep::invoke::{InvokeTransport, run_invoke};
use ansi_ninep::{
    ACTION_SPEC_VERSION, Action, ActionErrorCode, ActionOutcome, ActionReply, ActionRequest,
    ActionSpec, Client, Entry, Invocation, InvocationState, Listing, Server, action_entry,
    validate_input,
};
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

struct SyncCommand;

impl Action for SyncCommand {
    fn spec(&self) -> ActionSpec {
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "context.compact".parse().unwrap(),
            description: "Compact context components.".to_owned(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["components", "summary"],
                "properties": {
                    "components": { "type": "array", "items": { "type": "string" } },
                    "summary": { "type": "string", "minLength": 1 }
                }
            }),
            command_path: Some("/context/compact".to_owned()),
            permission: None,
            synchronous: true,
        }
    }

    fn invoke(&self, _key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        if let Err(error) = validate_input(&self.spec().input_schema, &input) {
            return Ok(ActionOutcome::Refused(error));
        }
        Ok(ActionOutcome::Sync(json!({"ok": true, "input": input})))
    }
}

#[derive(Default)]
struct DemoAction {
    invocations: Mutex<BTreeMap<String, Arc<Invocation>>>,
}

impl Action for DemoAction {
    fn spec(&self) -> ActionSpec {
        ActionSpec {
            schema_version: ACTION_SPEC_VERSION,
            id: "demo.search".parse().unwrap(),
            description: "Typed search action.".to_owned(),
            input_schema: json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "minLength": 1 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 10 },
                    "delay_ms": { "type": "integer", "minimum": 0 }
                }
            }),
            command_path: None,
            permission: Some("read".to_owned()),
            synchronous: false,
        }
    }

    fn invoke(&self, key: Option<&str>, input: Value) -> io::Result<ActionOutcome> {
        if let Err(error) = validate_input(&self.spec().input_schema, &input) {
            return Ok(ActionOutcome::Refused(error));
        }
        let id = key
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut map = self.invocations.lock().unwrap();
        if let Some(existing) = map.get(&id) {
            return Ok(ActionOutcome::Admitted {
                invocation: Arc::clone(existing),
                resource_path: None,
            });
        }
        let inv = Arc::new(Invocation::new(id.clone(), input.clone()));
        map.insert(id, Arc::clone(&inv));
        drop(map);

        let delay_ms = input.get("delay_ms").and_then(Value::as_u64).unwrap_or(5);
        let worker = Arc::clone(&inv);
        thread::spawn(move || {
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            if worker
                .cancellation()
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                worker.finish(json!({"cancelled": true}), "cancelled");
            } else {
                worker.finish(json!({"echo": input, "value": 42}), "succeeded");
            }
        });
        Ok(ActionOutcome::Admitted {
            invocation: inv,
            resource_path: None,
        })
    }

    fn invocation(&self, id: &str) -> Option<Arc<Invocation>> {
        self.invocations.lock().unwrap().get(id).cloned()
    }

    fn invocations(&self) -> Vec<Arc<Invocation>> {
        self.invocations.lock().unwrap().values().cloned().collect()
    }
}

fn mount_actions(server: &Server, actor: &str) {
    let mut demo = BTreeMap::new();
    demo.insert(
        "search".to_owned(),
        action_entry(Arc::new(DemoAction::default()), "/.actions/demo/search"),
    );
    let mut context = BTreeMap::new();
    context.insert(
        "compact".to_owned(),
        action_entry(Arc::new(SyncCommand), "/.actions/context/compact"),
    );
    let mut actions = BTreeMap::new();
    actions.insert(
        "demo".to_owned(),
        Entry::Directory(Arc::new(StaticDir(demo))),
    );
    actions.insert(
        "context".to_owned(),
        Entry::Directory(Arc::new(StaticDir(context))),
    );
    server
        .mount(
            actor,
            ".actions",
            Entry::Directory(Arc::new(StaticDir(actions))),
        )
        .unwrap();
}

#[test]
fn typed_action_validates_returns_structured_errors_and_streams_async_results() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("ninep.sock");
    let server = Server::bind(&socket).unwrap();
    server.add_actor("actor-1", "help\n").unwrap();
    mount_actions(&server, "actor-1");

    let mut client = Client::connect(&socket, "actor-1").unwrap();
    assert_eq!(
        client.list_actions().unwrap(),
        vec![
            "context.compact".parse().unwrap(),
            "demo.search".parse().unwrap()
        ]
    );

    let spec = client.describe_action("/.actions/demo/search").unwrap();
    assert_eq!(spec.id.as_str(), "demo.search");

    // Validation failure returns structured JSON refusal, not raw POSIX EINVAL.
    let refused = client
        .invoke_action(
            "/.actions/demo/search",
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

    // Async call admits, then reading `result` blocks until worker finishes.
    let admitted = client
        .invoke_action(
            "/.actions/demo/search",
            &ActionRequest {
                key: Some("k-async".to_owned()),
                input: json!({"query": "9p", "delay_ms": 20}),
            },
        )
        .unwrap();
    let resource_path = match admitted {
        ActionReply::Async {
            ok,
            invocation_id,
            resource_path,
            state,
        } => {
            assert!(ok);
            assert_eq!(invocation_id, "k-async");
            assert_eq!(state, InvocationState::Running);
            resource_path
        }
        other => panic!("expected Async, got {other:?}"),
    };

    let result_json: Value =
        serde_json::from_slice(&client.read(&format!("{resource_path}/result")).unwrap()).unwrap();
    assert_eq!(result_json["value"], 42);
    assert_eq!(result_json["echo"]["query"], "9p");
    let status_json: Value =
        serde_json::from_slice(&client.read(&format!("{resource_path}/status")).unwrap()).unwrap();
    assert_eq!(status_json["state"], "succeeded");
}

#[test]
fn ansi_invoke_runs_sync_and_async_commands_help_describe_flags_and_atomic_output() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("ninep.sock");
    let server = Server::bind(&socket).unwrap();
    server.add_actor("actor-1", "help\n").unwrap();
    mount_actions(&server, "actor-1");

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

    // list prints each action's actual executable path
    let (code, out, err) = invoke(&["list"], b"");
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    assert_eq!(out, "/context/compact\n/tools/demo/search\n");

    // Sync command with custom command_path omits async-only ANSI options
    let (code, out, _) = invoke(&["/context/compact", "--help"], b"");
    assert_eq!(code, exit_code::SUCCESS);
    assert!(out.contains("Usage: /context/compact --components ITEM --summary STRING"));
    assert!(!out.contains("--ansi-no-wait"), "{out}");

    // Missing required flags report usage and --help hint without hitting 9P
    let (code, out, err) = invoke(&["/context/compact"], b"");
    assert_eq!(code, exit_code::USAGE);
    assert!(out.is_empty());
    assert!(
        err.contains("missing required option(s): --components, --summary"),
        "stderr: {err}"
    );
    assert!(
        err.contains("Usage: /context/compact --components ITEM --summary STRING"),
        "stderr: {err}"
    );
    assert!(
        err.contains("Run `/context/compact --help` for full usage."),
        "stderr: {err}"
    );

    let (code, out, err) = invoke(
        &[
            "/context/compact",
            "--components",
            "[\"2..5\",\"b3:abc\"]",
            "--summary",
            "done",
        ],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["input"]["components"], json!(["2..5", "b3:abc"]));

    // --help on external tool includes numeric range and async ANSI options
    let (code, out, _) = invoke(&["/tools/demo/search", "--help"], b"");
    assert_eq!(code, exit_code::SUCCESS);
    assert!(out.contains("Usage: /tools/demo/search --query STRING"));
    assert!(out.contains("[range: 1..=10]"), "{out}");
    assert!(out.contains("--ansi-no-wait"), "{out}");
    assert!(out.contains("Action: demo.search"));
    assert!(out.contains("Permission: read"));

    // --ansi-describe
    let (code, out, _) = invoke(&["/tools/demo/search", "--ansi-describe"], b"");
    assert_eq!(code, exit_code::SUCCESS);
    let described: ActionSpec = serde_json::from_str(&out).unwrap();
    assert_eq!(described.id.as_str(), "demo.search");

    // Schema flag execution
    let (code, out, err) = invoke(
        &["/tools/demo/search", "--query", "hello", "--limit", "3"],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["echo"]["query"], "hello");
    assert_eq!(body["echo"]["limit"], 3);

    // Validation failure surfaces field message and exits USAGE (2)
    let (code, out, err) = invoke(
        &["/tools/demo/search", "--query", "hello", "--limit", "99"],
        b"",
    );
    assert_eq!(code, exit_code::USAGE);
    assert!(out.is_empty());
    assert!(err.contains("limit"), "stderr: {err}");

    // --ansi-input - reads raw JSON from stdin
    let (code, out, err) = invoke(
        &["/tools/demo/search", "--ansi-input", "-"],
        br#"{"query":"stdin-json","limit":1}"#,
    );
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["echo"]["query"], "stdin-json");

    // Async --ansi-no-wait + wait + atomic --ansi-output
    let (code, receipt, err) = invoke(
        &[
            "/tools/demo/search",
            "--query",
            "async",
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
    assert_eq!(receipt, "/.actions/demo/search/inv-42");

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
