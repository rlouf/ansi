use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use ansi_action::{ACTION_SPEC_VERSION, ActionErrorCode, ActionSpec, DeliverySemantics, Effect};
use ansi_dispatch::Dispatch;
use ansi_journal::EventFilter;
use ansi_ninep::ActionOutcome;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    ACTION_ADMITTED, ACTION_FINISHED, ActionBroker, ActionContext, ActionExecutionResult,
    ActionHandler,
};

struct DummyHandler {
    spec: ActionSpec,
    calls: Arc<AtomicUsize>,
}

impl ActionHandler for DummyHandler {
    fn spec(&self) -> ActionSpec {
        self.spec.clone()
    }

    fn execute(
        &self,
        _ctx: &ActionContext,
        input: Value,
        _cancellation: Arc<AtomicBool>,
    ) -> io::Result<ActionExecutionResult> {
        let count = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ActionExecutionResult::Succeeded(
            json!({"ok": true, "call": count, "input": input}),
        ))
    }
}

fn spec(id: &str, schema: Value, effect: Effect) -> ActionSpec {
    ActionSpec {
        schema_version: ACTION_SPEC_VERSION,
        id: id.parse().unwrap(),
        description: format!("Test action {id}"),
        input_schema: schema,
        output_schema: None,
        effects: vec![effect],
        delivery: DeliverySemantics::IdempotentWithKey,
    }
}

fn test_ctx(dir: &TempDir, session: &str) -> ActionContext {
    let db = dir.path().join("ansi.sqlite");
    let _ = Dispatch::open(&db).unwrap();
    ActionContext {
        actor: format!("p-{session}"),
        session: session.to_owned(),
        run: "run-1".to_owned(),
        database: db,
        sink: None,
    }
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
    let handler: Arc<dyn ActionHandler> = Arc::new(DummyHandler {
        spec: spec(
            "web.search",
            json!({"type": "object", "required": ["limit"], "properties": {"limit": {"type": "integer", "minimum": 1}}}),
            Effect::external_observe(),
        ),
        calls: Arc::clone(&calls),
    });

    let refused = broker
        .submit(&ctx, &handler, Some("bad"), json!({"limit": 0}))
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
    let events = dispatch.list_events(&EventFilter::default()).unwrap();
    assert!(
        events.is_empty(),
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
    let handler: Arc<dyn ActionHandler> = Arc::new(DummyHandler {
        spec: spec(
            "gmail.search_threads",
            json!({"type": "object", "required": ["query"], "properties": {"query": {"type": "string"}}}),
            Effect::external_observe(),
        ),
        calls: Arc::clone(&calls),
    });

    let first = broker
        .submit(&ctx, &handler, Some("k-1"), json!({"query": "inbox"}))
        .unwrap();
    let (first_inv, path) = match first {
        ActionOutcome::Async {
            invocation,
            resource_path,
            ..
        } => (invocation, resource_path.unwrap()),
        _ => panic!("expected async outcome"),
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
        .submit(&ctx, &handler, Some("k-1"), json!({"query": "inbox"}))
        .unwrap();
    let retry_inv = match retry {
        ActionOutcome::Async { invocation, .. } => invocation,
        _ => panic!("expected recovered async outcome"),
    };
    assert_eq!(retry_inv.id(), first_inv.id());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Reusing the same key with different input returns KeyConflict.
    let conflict = broker
        .submit(&ctx, &handler, Some("k-1"), json!({"query": "other"}))
        .unwrap();
    match conflict {
        ActionOutcome::Refused(err) => assert_eq!(err.code, ActionErrorCode::KeyConflict),
        _ => panic!("expected key conflict"),
    }

    // A fresh broker instance recovers the finished result from the durable journal.
    let restarted = Arc::new(ActionBroker::new());
    let recovered = restarted
        .submit(&ctx, &handler, Some("k-1"), json!({"query": "inbox"}))
        .unwrap();
    let recovered_inv = match recovered {
        ActionOutcome::Async { invocation, .. } => invocation,
        _ => panic!("expected journal-recovered async outcome"),
    };
    assert_eq!(wait_for_terminal_state(&recovered_inv), "succeeded");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn interrupted_async_admission_recovers_as_unknown_without_replay() {
    let dir = TempDir::new().unwrap();
    let ctx = test_ctx(&dir, "sess-crash");
    let calls = Arc::new(AtomicUsize::new(0));
    let handler: Arc<dyn ActionHandler> = Arc::new(DummyHandler {
        spec: spec(
            "gmail.send_message",
            json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}),
            Effect::external_mutate(),
        ),
        calls: Arc::clone(&calls),
    });

    // Simulate a durable admission recorded before a crash (no ACTION_FINISHED).
    let input = json!({"to": "a@example.test"});
    let (input_id, input_obj) = super::make_object("input", input.clone()).unwrap();
    let invocation_id = blake3::hash(
        serde_json::to_vec(&json!([ctx.session, "gmail.send_message", "send-1"]))
            .unwrap()
            .as_slice(),
    )
    .to_hex()
    .to_string();
    ctx.persist(&input_id, input_obj).unwrap();
    ctx.record(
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
        .submit(&ctx, &handler, Some("send-1"), input)
        .unwrap();
    let inv = match outcome {
        ActionOutcome::Async { invocation, .. } => invocation,
        _ => panic!("expected async recovery handle"),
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
}
