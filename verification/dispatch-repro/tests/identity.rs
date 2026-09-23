//! Reproduces the queue item id collision found while checking identities.
//!
//! Queue item ids join the event id and the agent id with `_`, so the child
//! of event `evt` routed to agent `a` and the pending row of an unrelated
//! event `evt_a` share the id `qi_evt_a`. The second event is journaled, its
//! pending row is silently dropped by `ON CONFLICT DO NOTHING`, restart
//! recovery cannot see it, and routing it is refused as already routed.
//! Host-minted ids (`evt_<uuid>`) cannot collide; ids chosen by other
//! callers of the library can. The test passes while the defect is present.

use std::str::FromStr;

use ansi_dispatch::{
    Dispatch, DispatchError, EventPattern, Route, RuntimeEventIdentity, SessionRule,
};
use ansi_journal::Event;

fn event(id: &str, timestamp_ms: i64) -> Event {
    Event {
        id: id.to_owned(),
        event_type: "demo.created".to_owned(),
        source: "demo".to_owned(),
        payload: serde_json::Map::new(),
        idempotency_key: None,
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms,
        cursor: None,
    }
}

fn route(agent: &str) -> Route {
    Route::new(
        agent,
        vec![EventPattern::new("demo.created")],
        SessionRule::from_str("fresh").unwrap(),
        Vec::new(),
        None,
    )
}

fn identity(id: &str, timestamp_ms: i64) -> RuntimeEventIdentity {
    RuntimeEventIdentity::new(id, timestamp_ms).unwrap()
}

#[test]
fn a_routed_child_id_swallows_a_later_event() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    dispatch.ingest_event(event("evt", 1)).unwrap();
    let routed = dispatch
        .route_ingress_event(
            "evt",
            &[route("a"), route("b")],
            &[identity("r0", 2), identity("r1", 3), identity("r2", 4)],
        )
        .unwrap();
    assert_eq!(routed.decisions()[0].queue_item_id().as_str(), "qi_evt_a");

    assert!(dispatch.ingest_event(event("evt_a", 5)).unwrap().inserted);
    assert!(dispatch.unrouted_ingress_events().unwrap().is_empty());
    let refused = dispatch.route_ingress_event("evt_a", &[route("b")], &[identity("r3", 6)]);
    assert!(matches!(
        refused,
        Err(DispatchError::IngressAlreadyRouted { .. })
    ));
}
