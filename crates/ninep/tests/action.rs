use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ansi_ninep::action::cli::exit_code;
use ansi_ninep::invoke::{InvokeTransport, run_call, run_invoke};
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
            permission: Some("read".to_owned()),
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

fn mount_demo(server: &Server, actor: &str) {
    let mut demo = BTreeMap::new();
    demo.insert(
        "search".to_owned(),
        action_entry(Arc::new(DemoAction::default()), "/.actions/demo/search"),
    );
    let mut actions = BTreeMap::new();
    actions.insert(
        "demo".to_owned(),
        Entry::Directory(Arc::new(StaticDir(demo))),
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
    mount_demo(&server, "actor-1");

    let mut client = Client::connect(&socket, "actor-1").unwrap();
    assert_eq!(
        client.list_actions().unwrap(),
        vec!["demo.search".parse().unwrap()]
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
fn ansi_invoke_and_call_run_help_describe_flags_async_wait_and_atomic_output() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("ninep.sock");
    let server = Server::bind(&socket).unwrap();
    server.add_actor("actor-1", "help\n").unwrap();
    mount_demo(&server, "actor-1");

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
    let call = |args: &[&str], stdin_bytes: &[u8]| -> (u8, String, String) {
        let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut stdin = stdin_bytes;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_call(
            &transport,
            &argv,
            &mut stdin,
            false,
            &mut stdout,
            &mut stderr,
            false,
        );
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    };

    // list
    let (code, out, err) = invoke(&["list"], b"");
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    assert_eq!(out, "/tools/demo/search\n");

    // --help
    let (code, out, _) = invoke(&["/tools/demo/search", "--help"], b"");
    assert_eq!(code, exit_code::SUCCESS);
    assert!(out.contains("Usage: /tools/demo/search --query STRING"));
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

    // `call` compatibility mode
    let (code, out, err) = call(&["--list"], b"");
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    assert_eq!(out, "/tools/demo/search\n");

    let (code, out, err) = call(&["demo/search", "--schema"], b"");
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let schema: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(schema["required"], json!(["query"]));

    let (code, out, err) = call(&["demo/search", r#"{"query":"via-call"}"#], b"");
    assert_eq!(code, exit_code::SUCCESS, "stderr: {err}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(body["echo"]["query"], "via-call");
}
