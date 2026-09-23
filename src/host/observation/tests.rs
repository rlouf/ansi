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
                event_type: super::super::projection::MODEL_CALL_EVENT.into(),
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
