//! Tests for causal graph queries (`causal_root`, `causal_descendants`) and
//! terminal queue-item requeuing (`requeue_queue_item`) in `ansi-dispatch`.

use ansi_dispatch::{
    AttemptFailure, AttemptFailureCode, ClaimToken, Dispatch, EventPattern, QueueItemStatus,
    RetryPolicy, Route, RuntimeEventIdentity, SessionRule,
};
use ansi_journal::Event;
use serde_json::Map;

fn identity(id: &str, ts: i64) -> RuntimeEventIdentity {
    RuntimeEventIdentity::new(id, ts).expect("valid identity")
}

fn event(id: &str, event_type: &str, caused_by: Option<&str>, ts: i64) -> Event {
    Event {
        id: id.to_owned(),
        event_type: event_type.to_owned(),
        source: "test".to_owned(),
        payload: Map::new(),
        idempotency_key: None,
        caused_by: caused_by.map(str::to_owned),
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms: ts,
        cursor: None,
    }
}

#[test]
fn causal_root_and_descendants_traverse_branching_trees_in_cursor_order() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    dispatch
        .append_trusted_event(event("evt_root", "hook.received", None, 1))
        .unwrap();
    dispatch
        .append_trusted_event(event("evt_child_a", "triage.done", Some("evt_root"), 2))
        .unwrap();
    dispatch
        .append_trusted_event(event("evt_child_b", "audit.logged", Some("evt_root"), 3))
        .unwrap();
    dispatch
        .append_trusted_event(event("evt_grand", "reply.posted", Some("evt_child_a"), 4))
        .unwrap();
    dispatch
        .append_trusted_event(event("evt_unrelated", "other.event", None, 5))
        .unwrap();

    assert_eq!(
        dispatch.causal_root("evt_grand").unwrap().unwrap().id,
        "evt_root"
    );
    assert_eq!(
        dispatch.causal_root("evt_root").unwrap().unwrap().id,
        "evt_root"
    );
    assert!(dispatch.causal_root("evt_missing").unwrap().is_none());

    let descendants: Vec<String> = dispatch
        .causal_descendants("evt_root", None)
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(descendants, vec!["evt_child_a", "evt_child_b", "evt_grand"]);

    let limited: Vec<String> = dispatch
        .causal_descendants("evt_root", Some(2))
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(limited, vec!["evt_child_a", "evt_child_b"]);
}

#[test]
fn requeue_restores_dead_lettered_item_and_survives_projection_rebuild() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    dispatch
        .ingest_event(event("evt_1", "docs.sync", None, 100))
        .unwrap();
    let routes = vec![Route::new(
        "writer",
        vec![EventPattern::new("docs.sync")],
        SessionRule::PerEvent,
        Vec::new(),
        Some("rev_1".to_owned()),
    )];
    let routed = dispatch
        .route_ingress_event("evt_1", &routes, &[identity("rt_route_1", 101)])
        .unwrap();
    let qi_id = routed.decisions()[0].queue_item_id().clone();

    // Claim, start, and dead-letter with 1-attempt policy.
    let claim = dispatch
        .claim_next_queue_item("worker", ClaimToken::new("tok_1").unwrap(), 60_000, 110)
        .unwrap()
        .unwrap();
    dispatch
        .start_claimed_attempt(
            &claim,
            111,
            identity("rt_claim_1", 111),
            identity("rt_start_1", 111),
            "2026-11-25T09:00:00Z",
            None,
        )
        .unwrap();
    let policy = RetryPolicy::new(1, 0.0, 1.0, 0.0).unwrap();
    let failure = AttemptFailure::new(
        "2026-11-25T09:00:01Z",
        "boom",
        AttemptFailureCode::AgentExecutionFailed,
        policy,
    );
    dispatch
        .fail_claimed_attempt(
            &claim,
            120,
            [identity("rt_fail_1", 120), identity("rt_dlq_1", 120)],
            &failure,
        )
        .unwrap();
    assert_eq!(
        dispatch.queue_item(&qi_id).unwrap().unwrap().status(),
        QueueItemStatus::DeadLettered
    );

    // Requeue makes the item available again and replays cleanly.
    let requeued = dispatch
        .requeue_queue_item(&qi_id, identity("rt_requeue_1", 130), false)
        .unwrap();
    assert_eq!(requeued.event_type, "runtime.queue_item.available");
    assert_eq!(
        dispatch.queue_item(&qi_id).unwrap().unwrap().status(),
        QueueItemStatus::Available
    );

    // Non-terminal items refuse requeue.
    assert!(
        dispatch
            .requeue_queue_item(&qi_id, identity("rt_requeue_2", 140), false)
            .is_err()
    );

    // Projection rebuild preserves Available status from the journal.
    dispatch.rebuild_projections().unwrap();
    assert_eq!(
        dispatch.queue_item(&qi_id).unwrap().unwrap().status(),
        QueueItemStatus::Available
    );
}
