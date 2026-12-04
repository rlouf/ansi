use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use ansi_dispatch::Dispatch;
use ansi_ninep::{ActionId, ActionReply, ActionRequest, Entry, InvocationState};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::ActionCatalog;
use crate::broker::ActionBroker;
use crate::namespace::services::{Context, Operation, Outcome};

struct FakeGmailSearchOp;

impl Operation for FakeGmailSearchOp {
    fn help(&self) -> String {
        "Search Gmail threads.\n".to_owned()
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["query"],
            "properties": {
                "query": { "type": "string", "minLength": 1 }
            }
        })
    }

    fn validate(&self, _input: &Value) -> io::Result<()> {
        Ok(())
    }

    fn execute(&self, input: Value, _cancelled: Arc<AtomicBool>) -> io::Result<Outcome> {
        Ok(Outcome::Succeeded(json!({
            "threads": [{ "id": "t-42", "query": input["query"] }]
        })))
    }
}

#[test]
fn external_tool_exposes_executable_stub_and_broker_backed_invocation() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("ansi.sqlite");
    let _ = Dispatch::open(&db).unwrap();
    let broker = Arc::new(ActionBroker::new());
    let catalog = Arc::new(ActionCatalog::new());

    let id = ActionId::new("gmail", "search_threads").unwrap();
    let ctx = Context::new("sess-gmail".to_owned(), "run-1".to_owned(), db);
    catalog.register(
        id.clone(),
        broker.wrap_operation(
            id.clone(),
            Some("read".to_owned()),
            Some("p-actor".to_owned()),
            ctx,
            Arc::new(FakeGmailSearchOp),
        ),
    );
    catalog.set_group_help(
        "gmail",
        Some("Search and read Gmail.".to_owned()),
        Some("Prefer minimal thread views before fetching full bodies.".to_owned()),
    );

    // /tools/help and /tools/gmail/help surface shared invocation flags and plugin help.
    let Entry::Directory(tools) = catalog.executable_tools_directory() else {
        unreachable!()
    };
    let Entry::View(tools_help) = tools.lookup("help").unwrap().unwrap() else {
        unreachable!()
    };
    let tools_help_text = String::from_utf8(tools_help.read().unwrap()).unwrap();
    assert!(tools_help_text.contains("--input"), "{tools_help_text}");
    assert!(
        tools_help_text.contains("/tools/gmail/help  Search and read Gmail."),
        "{tools_help_text}"
    );
    assert!(
        tools_help_text.contains("/tools/gmail/search_threads"),
        "{tools_help_text}"
    );

    // Executable stub and group help under /tools/gmail/
    let Entry::Directory(gmail_tools) = tools.lookup("gmail").unwrap().unwrap() else {
        unreachable!()
    };
    let gmail_tool_names: Vec<String> = gmail_tools
        .entries()
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(gmail_tool_names, vec!["help", "search_threads"]);
    let Entry::View(gmail_help) = gmail_tools.lookup("help").unwrap().unwrap() else {
        unreachable!()
    };
    let gmail_help_text = String::from_utf8(gmail_help.read().unwrap()).unwrap();
    assert!(
        gmail_help_text.contains("/tools/gmail — Search and read Gmail."),
        "{gmail_help_text}"
    );
    assert!(
        gmail_help_text.contains("/tools/gmail/search_threads  Search Gmail threads."),
        "{gmail_help_text}"
    );
    assert!(
        gmail_help_text.contains("Prefer minimal thread views before fetching full bodies."),
        "{gmail_help_text}"
    );
    let Entry::Executable(stub) = gmail_tools.lookup("search_threads").unwrap().unwrap() else {
        unreachable!()
    };
    assert_eq!(
        ansi_ninep::action::cli::parse_stub_action_id(&stub),
        Some(id)
    );

    // Invoke via /.actions/gmail/search_threads/call (and /.actions/gmail has no help file)
    let Entry::Directory(actions_root) = catalog.actions_directory() else {
        unreachable!()
    };
    let Entry::Directory(gmail_actions) = actions_root.lookup("gmail").unwrap().unwrap() else {
        unreachable!()
    };
    assert!(gmail_actions.lookup("help").unwrap().is_none());
    let Entry::Directory(search_dir) = gmail_actions.lookup("search_threads").unwrap().unwrap()
    else {
        unreachable!()
    };
    let Entry::Control(call_ctl) = search_dir.lookup("call").unwrap().unwrap() else {
        unreachable!()
    };
    let mut frame = serde_json::to_vec(&ActionRequest {
        key: Some("k-search".to_owned()),
        input: json!({"query": "is:unread"}),
    })
    .unwrap();
    frame.push(b'\n');
    let reply_bytes = call_ctl.write(&frame).unwrap();
    let reply: ActionReply = serde_json::from_slice(&reply_bytes).unwrap();
    let (inv_id, resource_path) = match reply {
        ActionReply::Async {
            invocation_id,
            resource_path,
            state,
            ..
        } => {
            assert_eq!(state, InvocationState::Running);
            (invocation_id, resource_path)
        }
        other => panic!("expected async reply, got {other:?}"),
    };
    assert_eq!(
        resource_path,
        format!("/.actions/gmail/search_threads/{inv_id}")
    );

    // Re-lookup through a fresh directory walk finds the broker-retained invocation.
    let Entry::Directory(fresh_gmail) = actions_root.lookup("gmail").unwrap().unwrap() else {
        unreachable!()
    };
    let Entry::Directory(fresh_search) = fresh_gmail.lookup("search_threads").unwrap().unwrap()
    else {
        unreachable!()
    };
    let Entry::Directory(inv_dir) = fresh_search.lookup(&inv_id).unwrap().unwrap() else {
        unreachable!()
    };
    let mut final_result = None;
    for _ in 0..200 {
        let Entry::View(status_view) = inv_dir.lookup("status").unwrap().unwrap() else {
            unreachable!()
        };
        let status: Value = serde_json::from_slice(&status_view.read().unwrap()).unwrap();
        if status["state"] == "succeeded" {
            let Entry::Stream(res_stream) = inv_dir.lookup("result").unwrap().unwrap() else {
                unreachable!()
            };
            let mut reader = res_stream.open().unwrap();
            let bytes = reader.read(0, 65536).unwrap().unwrap();
            final_result = Some(serde_json::from_slice::<Value>(&bytes).unwrap());
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let result = final_result.expect("worker finished");
    assert_eq!(result["threads"][0]["id"], "t-42");
    assert_eq!(result["threads"][0]["query"], "is:unread");
}

#[test]
fn empty_catalog_matches_v1_namespace_vector() {
    let vector_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/vectors/namespace/tree.json"
    );
    let vector: Value = serde_json::from_str(&std::fs::read_to_string(vector_path).unwrap())
        .expect("valid namespace tree vector");
    assert_eq!(vector["version"], "ansi-namespace-v1");

    let catalog = Arc::new(ActionCatalog::new());
    let Entry::Directory(actions_dir) = catalog.actions_directory() else {
        unreachable!()
    };
    assert!(actions_dir.entries().unwrap().is_empty());

    let Entry::Directory(tools_dir) = catalog.executable_tools_directory() else {
        unreachable!()
    };
    let tool_names: Vec<String> = tools_dir
        .entries()
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(tool_names, vec!["help"]);

    let session_entries: Vec<(&str, &str)> = vector["session"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row[0].as_str().unwrap(), row[1].as_str().unwrap()))
        .collect();
    assert!(session_entries.contains(&(".actions", "directory")));
    assert!(session_entries.contains(&("context/compact", "file")));
    assert!(session_entries.contains(&("context/status", "file")));
    assert!(session_entries.contains(&("events/publish", "file")));
    assert!(session_entries.contains(&("sessions/spawn", "file")));
    assert!(session_entries.contains(&("tools", "directory")));
    assert!(session_entries.contains(&("tools/help", "file")));
    assert!(!session_entries.iter().any(|(p, _)| *p == "resources"));
    assert!(!session_entries.iter().any(|(p, _)| *p == "actions"));

    let root_entries: Vec<(&str, &str)> = vector["root"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| (row[0].as_str().unwrap(), row[1].as_str().unwrap()))
        .collect();
    assert!(!root_entries.iter().any(|(p, _)| *p == "actions"));
    assert!(!root_entries.iter().any(|(p, _)| *p == "tools"));
}

struct FakeBuiltinSyncAction;

impl ansi_ninep::Action for FakeBuiltinSyncAction {
    fn spec(&self) -> ansi_ninep::ActionSpec {
        ansi_ninep::ActionSpec {
            schema_version: ansi_ninep::ACTION_SPEC_VERSION,
            id: ActionId::new("context", "compact").unwrap(),
            description: "Compact context components.".to_owned(),
            input_schema: json!({"type": "object"}),
            command_path: Some("/context/compact".to_owned()),
            permission: None,
            synchronous: true,
        }
    }

    fn invoke(&self, _key: Option<&str>, input: Value) -> io::Result<ansi_ninep::ActionOutcome> {
        Ok(ansi_ninep::ActionOutcome::Sync(
            json!({"echo": input, "ok": true}),
        ))
    }
}

#[test]
fn builtin_sync_actions_stay_out_of_tools_and_can_unregister_by_group() {
    let catalog = Arc::new(ActionCatalog::new());
    let id = ActionId::new("context", "compact").unwrap();
    catalog.register_action(id.clone(), Arc::new(FakeBuiltinSyncAction));

    // Built-in actions are hidden from /tools/ and list_ids().
    assert!(catalog.list_ids().is_empty());
    let Entry::Directory(tools) = catalog.executable_tools_directory() else {
        unreachable!()
    };
    assert!(tools.lookup("context").unwrap().is_none());

    // They are mounted under /.actions/<group>/<name>/ and reply synchronously.
    let Entry::Directory(actions_root) = catalog.actions_directory() else {
        unreachable!()
    };
    let Entry::Directory(ctx_dir) = actions_root.lookup("context").unwrap().unwrap() else {
        unreachable!()
    };
    let Entry::Directory(compact_dir) = ctx_dir.lookup("compact").unwrap().unwrap() else {
        unreachable!()
    };
    let Entry::Control(call_ctl) = compact_dir.lookup("call").unwrap().unwrap() else {
        unreachable!()
    };
    let mut frame = serde_json::to_vec(&ActionRequest {
        key: None,
        input: json!({"summary": "ok"}),
    })
    .unwrap();
    frame.push(b'\n');
    let reply: ActionReply = serde_json::from_slice(&call_ctl.write(&frame).unwrap()).unwrap();
    assert!(matches!(
        reply,
        ActionReply::Sync { ok: true, ref result } if result["echo"]["summary"] == "ok"
    ));

    // unregister_group removes the entire namespace cleanly.
    catalog.unregister_group("context");
    assert!(actions_root.lookup("context").unwrap().is_none());
}

#[test]
fn tools_help_lists_unavailable_tool_groups() {
    let catalog = Arc::new(ActionCatalog::new());
    catalog.set_unavailable_groups(vec![(
        "gmail".to_owned(),
        Some("Search and read Gmail.".to_owned()),
        "gmail is not connected; run: ansi plugins connect gmail".to_owned(),
    )]);
    let Entry::Directory(tools) = catalog.executable_tools_directory() else {
        unreachable!()
    };
    let Entry::View(help) = tools.lookup("help").unwrap().unwrap() else {
        unreachable!()
    };
    let text = String::from_utf8(help.read().unwrap()).unwrap();
    assert!(text.contains("Unavailable tool groups:"), "{text}");
    assert!(
        text.contains("gmail (Search and read Gmail.) — gmail is not connected; run: ansi plugins connect gmail"),
        "{text}"
    );
}
