//! Reproduces, through the public API, the defects the TLA+ model found.
//!
//! Each test asserts the defective behavior, so it passes while the defect is
//! present and fails once it is fixed; see verification/README.md.
use ansi_dispatch::{
    AttemptCompletion, AttemptCompletionDisposition, AttemptFailure, AttemptFailureCode,
    AttemptStatus, CancellationFinalizationIdentities, CancellationIdentities, CancellationStatus,
    ClaimToken, Dispatch, DispatchError, QueueItemStatus, RetryPolicy, RuntimeEventIdentity,
    SessionActivityStatus, SessionMessageIdentities, SessionMessageRequest,
};
use serde_json::Map;

fn id(name: &str, ts: i64) -> RuntimeEventIdentity {
    RuntimeEventIdentity::new(name, ts).unwrap()
}

fn submit(d: &mut Dispatch, n: &str, locks: &[&str]) -> ansi_dispatch::QueueItemId {
    let req = SessionMessageRequest::new(
        format!("msg {n}"),
        "worker",
        "session".parse().unwrap(),
        "revision",
        format!("run-{n}").parse().unwrap(),
    )
    .with_lock_keys(locks.iter().map(|s| s.to_string()).collect());
    d.submit_session_message(
        &req,
        SessionMessageIdentities::new(
            id(&format!("wait-{n}"), 1),
            id(&format!("req-{n}"), 2),
            id(&format!("avail-{n}"), 3),
        ),
    )
    .unwrap()
    .queue_item_id()
    .clone()
}

fn completion(disposition: AttemptCompletionDisposition) -> AttemptCompletion {
    AttemptCompletion::new("2026-01-01T00:00:10Z", disposition, Map::new(), vec![])
}

/// Mirrors the host sequence refresh.rs:360-398 (renew fails -> cancel_queue_item)
/// followed by refresh.rs:38 (reconcile) after a lease expired while the
/// item was `claimed`: the item is left `available` + cancel-requested, is
/// never claimable again, and blocks every later item of its session.
#[test]
fn cancel_intent_after_lease_expiry_strands_item_and_session() {
    let mut d = Dispatch::open_in_memory().unwrap();
    let first = submit(&mut d, "a", &[]);
    let second = submit(&mut d, "b", &[]);
    let claim = d
        .claim_next_queue_item("agent", ClaimToken::new("t1").unwrap(), 1_000, 100)
        .unwrap()
        .unwrap();
    assert_eq!(claim.queue_item_id(), &first);
    d.start_claimed_attempt(
        &claim,
        100,
        id("c1", 100),
        id("s1", 100),
        "2026-01-01T00:00:00Z",
        None,
    )
    .unwrap();
    // The actor stalls (e.g. machine sleep) past the lease deadline.
    let now = 5_000;
    assert!(!d.renew_claim(&claim, 1_000, now).unwrap());
    let outcome = d
        .cancel_queue_item(
            &first,
            Some("session"),
            Some("runtime lease expired"),
            CancellationIdentities::new(id("cr", now), id("cx", now)),
        )
        .unwrap();
    assert_eq!(outcome.status(), CancellationStatus::Cancelling);
    assert_eq!(d.reconcile_expired_claims(now).unwrap(), 1);
    // The worker thread finishes; both commit paths are fenced.
    let err = d
        .complete_claimed_attempt(
            &claim,
            now,
            &[id("x1", now), id("x2", now)],
            &completion(AttemptCompletionDisposition::Cancelled),
        )
        .unwrap_err();
    assert!(matches!(err, DispatchError::ClaimNotCurrent { .. }));
    let err = d
        .fail_claimed_attempt(
            &claim,
            now,
            [id("f1", now), id("f2", now)],
            &AttemptFailure::new(
                "2026-01-01T00:00:10Z",
                "x",
                AttemptFailureCode::AgentExecutionFailed,
                RetryPolicy::default(),
            ),
        )
        .unwrap_err();
    assert!(matches!(err, DispatchError::ClaimNotCurrent { .. }));
    // Nothing can be claimed any more, forever.
    for (i, t) in [now + 1, now + 100_000, now + 10_000_000]
        .into_iter()
        .enumerate()
    {
        d.reconcile_expired_claims(t).unwrap();
        let next = d
            .claim_next_queue_item(
                "agent",
                ClaimToken::new(format!("t-later-{i}")).unwrap(),
                1_000,
                t,
            )
            .unwrap();
        assert!(next.is_none(), "expected the session to be stuck");
    }
    let item1 = d.queue_item(&first).unwrap().unwrap();
    let item2 = d.queue_item(&second).unwrap().unwrap();
    assert_eq!(item1.status(), QueueItemStatus::Available);
    assert!(item1.cancellation_requested_event_id().is_some());
    assert_eq!(item2.status(), QueueItemStatus::Available);
    let attempts = d.list_attempts().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status(), AttemptStatus::Running);
    let session = d.session_status(&"session".parse().unwrap()).unwrap();
    assert_eq!(session.status(), SessionActivityStatus::Running);
    // Only finalize_next_requested_cancellation (called by the host solely
    // from recover.rs:162-176, when `interrupted` is non-empty) releases it.
    let fin = d
        .finalize_next_requested_cancellation(
            CancellationFinalizationIdentities::new(id("fa", now), id("fq", now)),
            "2026-01-01T00:00:11Z",
        )
        .unwrap();
    assert!(fin.is_some());
    let next = d
        .claim_next_queue_item(
            "agent",
            ClaimToken::new("t-after-finalize").unwrap(),
            1_000,
            now + 2,
        )
        .unwrap()
        .unwrap();
    assert_eq!(next.queue_item_id(), &second);
}

/// A crashed worker's attempt stays `running` forever after the item is
/// re-claimed and completed, and attempt numbers exceed max_attempts.
#[test]
fn reclaim_after_expiry_orphans_running_attempt_and_exceeds_max_attempts() {
    let mut d = Dispatch::open_in_memory().unwrap();
    let first = submit(&mut d, "a", &[]);
    let c1 = d
        .claim_next_queue_item("agent", ClaimToken::new("t1").unwrap(), 1_000, 100)
        .unwrap()
        .unwrap();
    d.start_claimed_attempt(
        &c1,
        100,
        id("c1", 100),
        id("s1", 100),
        "2026-01-01T00:00:00Z",
        None,
    )
    .unwrap();
    // worker crashes; no renewal. Another claim after expiry:
    let c2 = d
        .claim_next_queue_item("agent", ClaimToken::new("t2").unwrap(), 1_000, 2_000)
        .unwrap()
        .unwrap();
    assert_eq!(c2.queue_item_id(), &first);
    let started = d
        .start_claimed_attempt(
            &c2,
            2_000,
            id("c2", 2_000),
            id("s2", 2_000),
            "2026-01-01T00:00:02Z",
            None,
        )
        .unwrap();
    assert_eq!(started.attempt().attempt_number(), 2);
    // max_attempts = 1 (interactive.rs:656 uses `max_attempts: 1`)
    let policy = RetryPolicy::new(1, 5.0, 2.0, 300.0).unwrap();
    d.fail_claimed_attempt(
        &c2,
        2_001,
        [id("f1", 2_001), id("f2", 2_001)],
        &AttemptFailure::new(
            "2026-01-01T00:00:03Z",
            "boom",
            AttemptFailureCode::AgentExecutionFailed,
            policy,
        ),
    )
    .unwrap();
    let item = d.queue_item(&first).unwrap().unwrap();
    assert_eq!(item.status(), QueueItemStatus::DeadLettered);
    assert_eq!(item.attempt_count(), 2); // > max_attempts = 1
    let attempts = d.list_attempts().unwrap();
    let running: Vec<_> = attempts
        .iter()
        .filter(|a| a.status() == AttemptStatus::Running)
        .collect();
    assert_eq!(running.len(), 1, "attempt 1 is orphaned in `running`");
    assert_eq!(running[0].attempt_number(), 1);
    // The terminal item's session still reports Running.
    let session = d.session_status(&"session".parse().unwrap()).unwrap();
    assert_eq!(session.status(), SessionActivityStatus::Running);
    // finalize cannot close it (item is terminal), and neither can cancel.
    assert!(
        d.finalize_next_requested_cancellation(
            CancellationFinalizationIdentities::new(id("fa", 3), id("fq", 3)),
            "2026-01-01T00:00:11Z",
        )
        .unwrap()
        .is_none()
    );
}

/// Cancelling between claim and start only records intent (observed status is
/// `claimed` while a claim row exists, routing.rs:762); start_claimed_attempt
/// does not consult the cancellation request and still opens a new attempt.
#[test]
fn cancel_between_claim_and_start_is_intent_only_and_start_still_runs() {
    let mut d = Dispatch::open_in_memory().unwrap();
    let first = submit(&mut d, "a", &["repo"]);
    let claim = d
        .claim_next_queue_item("agent", ClaimToken::new("t1").unwrap(), 1_000, 100)
        .unwrap()
        .unwrap();
    let out = d
        .cancel_queue_item(
            &first,
            None,
            Some("user"),
            CancellationIdentities::new(id("cr", 101), id("cx", 101)),
        )
        .unwrap();
    assert_eq!(out.status(), CancellationStatus::Cancelling);
    let started = d
        .start_claimed_attempt(
            &claim,
            103,
            id("c1", 103),
            id("s1", 103),
            "2026-01-01T00:00:00Z",
            None,
        )
        .unwrap();
    assert_eq!(started.attempt().attempt_number(), 1);
    // Completion under the same fence records cancellation, not success.
    d.complete_claimed_attempt(
        &claim,
        104,
        &[id("x1", 104), id("x2", 104)],
        &completion(AttemptCompletionDisposition::Succeeded),
    )
    .unwrap();
    assert_eq!(
        d.queue_item(&first).unwrap().unwrap().status(),
        QueueItemStatus::Cancelled
    );
    assert!(d.list_locks().unwrap().is_empty());
}
