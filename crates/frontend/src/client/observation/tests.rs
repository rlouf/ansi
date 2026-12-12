use super::*;
use ansi_dispatch::Dispatch;
use ansi_journal::DraftEvent;
use serde_json::json;

fn append(dispatch: &mut Dispatch, session: &str, number: usize) {
    dispatch
        .append_trusted_event(Event::from_draft(
            &format!("{session}-{number}"),
            number as i64,
            DraftEvent {
                event_type: crate::projection::MODEL_CALL_EVENT.into(),
                source: "test".into(),
                payload: json!({"content":format!("message {number}")})
                    .as_object()
                    .unwrap()
                    .clone(),
                idempotency_key: None,
                caused_by: None,
                session_id: Some(session.into()),
                run_id: None,
                turn_id: None,
            },
        ))
        .unwrap();
}

#[test]
fn bounded_replay_advances_only_after_acceptance() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    for number in 0..300 {
        append(&mut dispatch, "first", number);
    }
    let mut subscription = Subscription::default();
    let batch = subscription
        .read(&dispatch, "first", "observer")
        .unwrap()
        .unwrap();
    assert_eq!(batch.items.len(), 256);
    let retry = subscription
        .read(&dispatch, "first", "observer")
        .unwrap()
        .unwrap();
    assert_eq!(retry.next, batch.next);
    subscription.acknowledge(&batch).unwrap();
    assert!(subscription.acknowledge(&retry).is_err());
    let tail = subscription
        .read(&dispatch, "first", "observer")
        .unwrap()
        .unwrap();
    assert_eq!(tail.items.len(), 44);
    subscription.acknowledge(&tail).unwrap();
    assert!(
        subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .is_none()
    );
    append(&mut dispatch, "first", 300);
    assert_eq!(
        read_events(&dispatch, Some("first"), tail.next)
            .unwrap()
            .events
            .len(),
        1
    );
}

#[test]
fn switching_sessions_does_not_accept_an_undelivered_batch() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    append(&mut dispatch, "first", 1);
    append(&mut dispatch, "second", 1);
    let mut subscription = Subscription::default();
    let first = subscription
        .read(&dispatch, "first", "observer")
        .unwrap()
        .unwrap();
    let second = subscription
        .read(&dispatch, "second", "observer")
        .unwrap()
        .unwrap();
    subscription.acknowledge(&second).unwrap();
    assert!(
        subscription
            .read(&dispatch, "second", "observer")
            .unwrap()
            .is_none()
    );
    let retry = subscription
        .read(&dispatch, "first", "observer")
        .unwrap()
        .unwrap();
    assert_eq!(first.next, retry.next);
    subscription.acknowledge(&retry).unwrap();
    assert!(
        subscription
            .read(&dispatch, "first", "observer")
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_later_page_keeps_queue_order_and_attributes_the_attempt_to_its_input() {
    use ansi_dispatch::{
        ClaimToken, RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest,
    };

    let mut db = Dispatch::open_in_memory().unwrap();
    let identity = |id| RuntimeEventIdentity::new(id, 1).unwrap();
    let submit = |db: &mut Dispatch, run: &str, frontend: &str| {
        let request = SessionMessageRequest::new(
            "hello",
            "worker",
            "session".parse().unwrap(),
            "revision",
            run.parse().unwrap(),
        )
        .with_context(
            json!({"frontend_id": frontend})
                .as_object()
                .unwrap()
                .clone(),
        );
        db.submit_session_message(
            &request,
            SessionMessageIdentities::new(
                identity(format!("wait-{run}")),
                identity(format!("input-{run}")),
                identity(format!("queued-{run}")),
            ),
        )
        .unwrap();
    };
    submit(&mut db, "original", "mine");
    let claim = db
        .claim_next_queue_item("worker", ClaimToken::new("claim").unwrap(), 1_000, 100)
        .unwrap()
        .unwrap();
    db.start_claimed_attempt(
        &claim,
        101,
        identity("claimed".into()),
        identity("started".into()),
        "2026-08-12T10:00:00Z",
        Some("replacement"),
    )
    .unwrap();
    let mut observer = Subscription::default();
    let initial = observer.read(&db, "session", "mine").unwrap().unwrap();
    assert!(initial.items.is_empty());
    observer.acknowledge(&initial).unwrap();

    for run in ["original", "replacement"] {
        db.append_trusted_event(Event::from_draft(
            &format!("answer-{run}"),
            102,
            DraftEvent {
                event_type: crate::projection::MODEL_CALL_EVENT.into(),
                source: "worker".into(),
                payload: json!({"content":"answer"}).as_object().unwrap().clone(),
                session_id: Some("session".into()),
                run_id: Some(run.into()),
                idempotency_key: None,
                caused_by: None,
                turn_id: None,
            },
        ))
        .unwrap();
    }
    submit(&mut db, "other", "theirs");
    let batch = observer.read(&db, "session", "mine").unwrap().unwrap();
    assert!(matches!(
        batch.items.as_slice(),
        [Item::Message { turn: 2, .. }]
    ));
    assert_eq!(batch.next_turn, 3);
    let theirs = observer.read(&db, "session", "theirs").unwrap().unwrap();
    assert!(matches!(
        theirs.items.as_slice(),
        [Item::Output(_), Item::Output(_)]
    ));
    let full = individual_reads(&db, "session", "mine").unwrap();
    let page = db
        .observation_context(&ObservationWindow {
            session: "session".into(),
            frontend: "mine".into(),
            after: 0,
            through: batch.next,
        })
        .unwrap();
    assert_eq!(page, full);
}
