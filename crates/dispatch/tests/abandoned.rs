//! Attempts an expired claim left running, and ingress ids that overlap.
//!
//! A TLA+ model of the runtime found each of these histories; before the
//! fix, an expired lease stranded an item and its session, left attempts
//! running beside their successors, and let re-claims exceed the retry
//! limit, and an ingress id extending another's by `_` made one event
//! silently unroutable.

use std::str::FromStr;

use ansi_dispatch::{
    AttemptCompletion, AttemptCompletionDisposition, AttemptStatus, CancellationIdentities,
    CancellationStatus, ClaimToken, Dispatch, DispatchError, EventPattern, QueueClaim, QueueItemId,
    QueueItemStatus, RetryPolicy, Route, RuntimeEventIdentity, SessionActivityStatus,
    SessionMessageIdentities, SessionMessageRequest, SessionRule,
};
use ansi_journal::Event;
use serde_json::Map;

const LEASE_MS: u64 = 1_000;

fn id(name: &str, timestamp_ms: i64) -> RuntimeEventIdentity {
    RuntimeEventIdentity::new(name, timestamp_ms).unwrap()
}

fn submit(dispatch: &mut Dispatch, name: &str) -> QueueItemId {
    let request = SessionMessageRequest::new(
        format!("message {name}"),
        "worker",
        "session".parse().unwrap(),
        "revision",
        format!("run-{name}").parse().unwrap(),
    );
    dispatch
        .submit_session_message(
            &request,
            SessionMessageIdentities::new(
                id(&format!("wait-{name}"), 1),
                id(&format!("request-{name}"), 2),
                id(&format!("available-{name}"), 3),
            ),
        )
        .unwrap()
        .queue_item_id()
        .clone()
}

fn claim(dispatch: &mut Dispatch, token: &str, now_ms: i64) -> Option<QueueClaim> {
    dispatch
        .claim_next_queue_item("agent", ClaimToken::new(token).unwrap(), LEASE_MS, now_ms)
        .unwrap()
}

fn start(dispatch: &mut Dispatch, claim: &QueueClaim, name: &str, now_ms: i64) {
    dispatch
        .start_claimed_attempt(
            claim,
            now_ms,
            id(&format!("claimed-{name}"), now_ms),
            id(&format!("started-{name}"), now_ms),
            "2026-01-01T00:00:00Z",
            None,
        )
        .unwrap();
}

fn recover(dispatch: &mut Dispatch, name: &str, now_ms: i64, max_attempts: u32) -> bool {
    let policy = RetryPolicy::new(max_attempts, 0.0, 1.0, 0.0).unwrap();
    dispatch
        .recover_next_abandoned_attempt(
            now_ms,
            [
                id(&format!("abandoned-{name}"), now_ms),
                id(&format!("disposed-{name}"), now_ms),
            ],
            "2026-01-01T00:00:05Z",
            |_agent| policy,
        )
        .unwrap()
        .is_some()
}

fn running_attempts(dispatch: &Dispatch) -> usize {
    dispatch
        .list_attempts()
        .unwrap()
        .iter()
        .filter(|attempt| attempt.status() == AttemptStatus::Running)
        .count()
}

/// A lease lost mid-turn, with the cancellation the host then requests,
/// ends in a cancelled item and releases the rest of the session.
#[test]
fn a_lost_lease_with_cancellation_requested_releases_its_session() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let first = submit(&mut dispatch, "a");
    let second = submit(&mut dispatch, "b");
    let held = claim(&mut dispatch, "t1", 100).unwrap();
    start(&mut dispatch, &held, "a", 100);

    let now = 5_000;
    assert!(!dispatch.renew_claim(&held, LEASE_MS, now).unwrap());
    let requested = dispatch
        .cancel_queue_item(
            &first,
            Some("session"),
            Some("runtime lease expired"),
            CancellationIdentities::new(id("requested", now), id("cancelled", now)),
        )
        .unwrap();
    assert_eq!(requested.status(), CancellationStatus::Cancelling);
    assert!(claim(&mut dispatch, "t2", now).is_none());

    assert!(recover(&mut dispatch, "a", now, 3));
    assert!(!recover(&mut dispatch, "again", now, 3));
    let item = dispatch.queue_item(&first).unwrap().unwrap();
    assert_eq!(item.status(), QueueItemStatus::Cancelled);
    assert_eq!(running_attempts(&dispatch), 0);
    let late = dispatch.complete_claimed_attempt(
        &held,
        now,
        &[id("late-attempt", now), id("late-queue", now)],
        &AttemptCompletion::new(
            "2026-01-01T00:00:06Z",
            AttemptCompletionDisposition::Succeeded,
            Map::new(),
            Vec::new(),
        ),
    );
    assert!(matches!(late, Err(DispatchError::ClaimNotCurrent { .. })));
    let next = claim(&mut dispatch, "t3", now + 1).unwrap();
    assert_eq!(next.queue_item_id(), &second);
}

/// An item whose claim expired is not claimed again until its abandoned
/// attempt is closed, so two attempts never run at once, and a finished
/// item never leaves one running.
#[test]
fn an_abandoned_attempt_is_closed_before_its_item_runs_again() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let item = submit(&mut dispatch, "a");
    let first = claim(&mut dispatch, "t1", 100).unwrap();
    start(&mut dispatch, &first, "a1", 100);

    assert!(claim(&mut dispatch, "t2", 2_000).is_none());
    assert!(recover(&mut dispatch, "a1", 2_000, 3));
    let failed = dispatch.list_attempts().unwrap();
    assert_eq!(failed[0].status(), AttemptStatus::Failed);

    let second = claim(&mut dispatch, "t3", 2_001).unwrap();
    assert_eq!(second.queue_item_id(), &item);
    start(&mut dispatch, &second, "a2", 2_001);
    assert_eq!(running_attempts(&dispatch), 1);
    dispatch
        .complete_claimed_attempt(
            &second,
            2_002,
            &[id("done-attempt", 2_002), id("done-queue", 2_002)],
            &AttemptCompletion::new(
                "2026-01-01T00:00:06Z",
                AttemptCompletionDisposition::Succeeded,
                Map::new(),
                Vec::new(),
            ),
        )
        .unwrap();
    assert_eq!(running_attempts(&dispatch), 0);
    let session = dispatch
        .session_status(&"session".parse().unwrap())
        .unwrap();
    assert_ne!(session.status(), SessionActivityStatus::Running);
}

/// A claim that expires counts against the retry limit like any failure:
/// with one attempt allowed, the item is dead-lettered, not re-run.
#[test]
fn expired_claims_count_against_the_retry_limit() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let item = submit(&mut dispatch, "a");
    let held = claim(&mut dispatch, "t1", 100).unwrap();
    start(&mut dispatch, &held, "a1", 100);

    assert!(recover(&mut dispatch, "a1", 2_000, 1));
    let item = dispatch.queue_item(&item).unwrap().unwrap();
    assert_eq!(item.status(), QueueItemStatus::DeadLettered);
    assert_eq!(item.attempt_count(), 1);
    assert!(claim(&mut dispatch, "t2", 10_000).is_none());
}

/// Cancelling an item after its expired claim was already reconciled away
/// closes its attempt with it instead of leaving the attempt running.
#[test]
fn cancelling_after_reconciliation_closes_the_abandoned_attempt() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let item = submit(&mut dispatch, "a");
    let held = claim(&mut dispatch, "t1", 100).unwrap();
    start(&mut dispatch, &held, "a1", 100);
    assert_eq!(dispatch.reconcile_expired_claims(2_000).unwrap(), 1);

    let requested = dispatch
        .cancel_queue_item(
            &item,
            None,
            Some("stopped"),
            CancellationIdentities::new(id("requested", 2_000), id("cancelled", 2_000)),
        )
        .unwrap();
    assert_eq!(requested.status(), CancellationStatus::Cancelling);
    assert!(recover(&mut dispatch, "a1", 2_000, 3));
    let item = dispatch.queue_item(&item).unwrap().unwrap();
    assert_eq!(item.status(), QueueItemStatus::Cancelled);
    assert_eq!(running_attempts(&dispatch), 0);
}

/// Replay reaches the same state the live transactions recorded.
#[test]
fn recovered_histories_replay_to_the_same_projection() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let item = submit(&mut dispatch, "a");
    let held = claim(&mut dispatch, "t1", 100).unwrap();
    start(&mut dispatch, &held, "a1", 100);
    assert!(recover(&mut dispatch, "a1", 2_000, 1));
    let before = dispatch.queue_item(&item).unwrap().unwrap().status();
    dispatch.rebuild_projections().unwrap();
    assert_eq!(
        dispatch.queue_item(&item).unwrap().unwrap().status(),
        before
    );
    assert_eq!(running_attempts(&dispatch), 0);
}

fn event(event_id: &str, timestamp_ms: i64) -> Event {
    Event {
        id: event_id.to_owned(),
        event_type: "demo.created".to_owned(),
        source: "demo".to_owned(),
        payload: Map::new(),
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

/// The child of `evt` routed to `a` and the pending item of `evt_a` would
/// both be `qi_evt_a`, so whichever id arrives second is refused, and every
/// event accepted stays routable.
#[test]
fn ingress_ids_extending_another_by_underscore_are_refused() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    dispatch.ingest_event(event("evt", 1)).unwrap();
    dispatch
        .route_ingress_event(
            "evt",
            &[route("a"), route("b")],
            &[id("r0", 2), id("r1", 3), id("r2", 4)],
        )
        .unwrap();
    let extended = dispatch.ingest_event(event("evt_a", 5)).unwrap_err();
    assert!(matches!(
        extended,
        DispatchError::IngressEventIdOverlaps { ref existing_event_id, .. }
            if existing_event_id == "evt"
    ));

    dispatch.ingest_event(event("job_1", 6)).unwrap();
    let prefix = dispatch.ingest_event(event("job", 7)).unwrap_err();
    assert!(matches!(
        prefix,
        DispatchError::IngressEventIdOverlaps { ref existing_event_id, .. }
            if existing_event_id == "job_1"
    ));

    // Neither refusal reached the journal, and a retry of an accepted event
    // is still a duplicate rather than an overlap.
    assert!(dispatch.get_event("evt_a").unwrap().is_none());
    assert!(!dispatch.ingest_event(event("job_1", 6)).unwrap().inserted);
    assert!(dispatch.ingest_event(event("evt-a", 8)).unwrap().inserted);
    assert_eq!(
        dispatch.unrouted_ingress_events().unwrap(),
        ["job_1", "evt-a"]
    );
}
