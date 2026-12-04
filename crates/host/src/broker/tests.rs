use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use ansi_dispatch::Dispatch;
use ansi_journal::EventFilter;
use ansi_ninep::{ActionErrorCode, ActionId, ActionOutcome};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    ACTION_ADMITTED, ACTION_FINISHED, ActionBroker, MAX_RETAINED_INVOCATIONS, make_object,
    persist_object, record_event,
};
use crate::namespace::services::{Context, Operation, Outcome};

struct DummyOp {
    schema: Value,
    calls: Arc<AtomicUsize>,
}

impl Operation for DummyOp {
    fn help(&self) -> String {
        "Test operation.\n".to_owned()
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    fn validate(&self, _input: &Value) -> io::Result<()> {
        Ok(())
    }

    fn execute(&self, input: Value, _cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Outcome::Succeeded(
            json!({"ok": true, "call": count, "input": input}),
        ))
    }
}

fn test_ctx(dir: &TempDir, session: &str) -> Context {
    let db = dir.path().join("ansi.sqlite");
    let _ = Dispatch::open(&db).unwrap();
    Context::new(session.to_owned(), "run-1".to_owned(), db)
}

fn wait_for_terminal_state(invocation: &Arc<ansi_ninep::Invocation>) -> String {
    let ansi_ninep::Entry::Directory(dir) = invocation.as_entry() else {
        unreachable!()
    };
    let ansi_ninep::Entry::View(view) = dir.lookup("status").unwrap().unwrap() else {
        unreachable!()
    };
    for _ in 0..200 {
        let status: Value = serde_json::from_slice(&view.read().unwrap()).unwrap();
        let state = status["state"].as_str().unwrap_or("running");
        if state != "running" {
            return state.to_owned();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for invocation terminal state");
}

#[test]
fn validation_refuses_invalid_input_without_running_or_journaling() {
    let dir = TempDir::new().unwrap();
    let ctx = test_ctx(&dir, "sess-1");
    let broker = Arc::new(ActionBroker::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let id: ActionId = "web.search".parse().unwrap();
    let op: Arc<dyn Operation> = Arc::new(DummyOp {
        schema: json!({
            "type": "object",
            "required": ["limit"],
            "properties": {"limit": {"type": "integer", "minimum": 1}}
        }),
        calls: Arc::clone(&calls),
    });

    let refused = broker
        .submit(
            &id,
            Some("read"),
            Some("p-sess-1"),
            &ctx,
            &op,
            Some("bad"),
            json!({"limit": 0}),
        )
        .unwrap();
    match refused {
        ActionOutcome::Refused(err) => {
            assert_eq!(err.code, ActionErrorCode::ValidationFailed);
            assert_eq!(err.field.as_deref(), Some("limit"));
        }
        _ => panic!("expected validation refusal"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let dispatch = Dispatch::open(&ctx.database).unwrap();
    assert!(
        dispatch
            .list_events(&EventFilter::default())
            .unwrap()
            .is_empty(),
        "rejected input should not write journal events"
    );
}

#[test]
fn async_idempotency_recovers_matching_key_and_isolates_sessions() {
    let dir = TempDir::new().unwrap();
    let ctx = test_ctx(&dir, "sess-idem");
    let other_ctx = test_ctx(&dir, "sess-other");
    let broker = Arc::new(ActionBroker::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let id: ActionId = "gmail.search_threads".parse().unwrap();
    let op: Arc<dyn Operation> = Arc::new(DummyOp {
        schema: json!({
            "type": "object",
            "required": ["query"],
            "properties": {"query": {"type": "string"}}
        }),
        calls: Arc::clone(&calls),
    });

    let first = broker
        .submit(
            &id,
            Some("read"),
            Some("p-idem"),
            &ctx,
            &op,
            Some("k-1"),
            json!({"query": "inbox"}),
        )
        .unwrap();
    let (first_inv, path) = match first {
        ActionOutcome::Admitted {
            invocation,
            resource_path,
        } => (invocation, resource_path.unwrap()),
        _ => panic!("expected admitted outcome"),
    };
    assert_eq!(
        path,
        format!("/.actions/gmail/search_threads/{}", first_inv.id())
    );
    assert_eq!(wait_for_terminal_state(&first_inv), "succeeded");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Retained invocation is visible only to its owning session.
    assert!(
        broker
            .invocation(&ctx.session, "gmail.search_threads", first_inv.id())
            .is_some()
    );
    assert!(
        broker
            .invocation(&other_ctx.session, "gmail.search_threads", first_inv.id())
            .is_none()
    );

    // Repeating the same key with identical input recovers without re-executing.
    let retry = broker
        .submit(
            &id,
            Some("read"),
            Some("p-idem"),
            &ctx,
            &op,
            Some("k-1"),
            json!({"query": "inbox"}),
        )
        .unwrap();
    let retry_inv = match retry {
        ActionOutcome::Admitted { invocation, .. } => invocation,
        _ => panic!("expected recovered outcome"),
    };
    assert_eq!(retry_inv.id(), first_inv.id());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Reusing the same key with different input returns KeyConflict.
    let conflict = broker
        .submit(
            &id,
            Some("read"),
            Some("p-idem"),
            &ctx,
            &op,
            Some("k-1"),
            json!({"query": "other"}),
        )
        .unwrap();
    match conflict {
        ActionOutcome::Refused(err) => assert_eq!(err.code, ActionErrorCode::KeyConflict),
        _ => panic!("expected key conflict"),
    }

    // A fresh broker instance recovers the finished result from the durable journal.
    let restarted = Arc::new(ActionBroker::new());
    let recovered = restarted
        .submit(
            &id,
            Some("read"),
            Some("p-idem"),
            &ctx,
            &op,
            Some("k-1"),
            json!({"query": "inbox"}),
        )
        .unwrap();
    let recovered_inv = match recovered {
        ActionOutcome::Admitted { invocation, .. } => invocation,
        _ => panic!("expected journal-recovered outcome"),
    };
    assert_eq!(wait_for_terminal_state(&recovered_inv), "succeeded");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn interrupted_async_admission_recovers_as_unknown_without_replay() {
    let dir = TempDir::new().unwrap();
    let ctx = test_ctx(&dir, "sess-crash");
    let calls = Arc::new(AtomicUsize::new(0));
    let id: ActionId = "gmail.send_message".parse().unwrap();
    let op: Arc<dyn Operation> = Arc::new(DummyOp {
        schema: json!({
            "type": "object",
            "required": ["to"],
            "properties": {"to": {"type": "string"}}
        }),
        calls: Arc::clone(&calls),
    });

    // Simulate a durable admission recorded before a crash (no ACTION_FINISHED).
    let input = json!({"to": "a@example.test"});
    let (input_id, input_obj) = make_object("input", input.clone()).unwrap();
    let invocation_id = blake3::hash(
        serde_json::to_vec(&json!([ctx.session, "gmail.send_message", "send-1"]))
            .unwrap()
            .as_slice(),
    )
    .to_hex()
    .to_string();
    persist_object(&ctx, &input_id, input_obj).unwrap();
    record_event(
        &ctx,
        ACTION_ADMITTED,
        &invocation_id,
        json!({
            "action": "gmail.send_message",
            "invocation": invocation_id,
            "key": "send-1",
            "input_id": input_id,
        }),
        None,
    )
    .unwrap();

    let restarted = Arc::new(ActionBroker::new());
    let outcome = restarted
        .submit(
            &id,
            Some("write"),
            Some("p-crash"),
            &ctx,
            &op,
            Some("send-1"),
            input,
        )
        .unwrap();
    let inv = match outcome {
        ActionOutcome::Admitted { invocation, .. } => invocation,
        _ => panic!("expected recovery handle"),
    };
    assert_eq!(wait_for_terminal_state(&inv), "unknown");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "interrupted action must never silently replay"
    );

    let dispatch = Dispatch::open(&ctx.database).unwrap();
    let finished = dispatch
        .get_event(&format!("{ACTION_FINISHED}:{invocation_id}"))
        .unwrap()
        .expect("unknown outcome should be recorded in journal");
    assert_eq!(finished.payload["state"], "unknown");

    // Recovered invocation must hydrate the original input document, not null,
    // and reflect its terminal state cleanly.
    assert_eq!(inv.state(), ansi_ninep::InvocationState::Unknown);
    let ansi_ninep::Entry::Directory(inv_dir) = inv.as_entry() else {
        unreachable!()
    };
    let ansi_ninep::Entry::View(input_view) = inv_dir.lookup("input").unwrap().unwrap() else {
        unreachable!()
    };
    let recovered_input: Value = serde_json::from_slice(&input_view.read().unwrap()).unwrap();
    assert_eq!(recovered_input["to"], "a@example.test");
}

#[test]
fn broker_evicts_completed_invocations_past_retention_limit() {
    let dir = TempDir::new().unwrap();
    let ctx = test_ctx(&dir, "sess-evict");
    let broker = Arc::new(ActionBroker::new());
    let op: Arc<dyn Operation> = Arc::new(DummyOp {
        schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let id = ActionId::new("linear", "list_issues").unwrap();

    for index in 0..=MAX_RETAINED_INVOCATIONS {
        let outcome = broker
            .submit(
                &id,
                Some("read"),
                Some("p-evict"),
                &ctx,
                &op,
                Some(&format!("k-{index}")),
                json!({"query": format!("q-{index}")}),
            )
            .unwrap();
        let inv = match outcome {
            ActionOutcome::Admitted { invocation, .. } => invocation,
            ActionOutcome::Refused(err) => panic!("call {index} should not wedge: {err:?}"),
            ActionOutcome::Sync(_) => panic!("expected async admission"),
        };
        assert_eq!(wait_for_terminal_state(&inv), "succeeded");
    }
    assert!(
        broker.invocations("sess-evict", "linear.list_issues").len() <= MAX_RETAINED_INVOCATIONS
    );
}
