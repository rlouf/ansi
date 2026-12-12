use ansi_journal::DraftEvent;
use serde_json::json;

use super::*;

fn event(id: &str, event_type: &str, payload: Value, cursor: u64) -> Event {
    let mut event = Event::from_draft(
        id,
        1_000,
        DraftEvent {
            event_type: event_type.to_owned(),
            source: "test".to_owned(),
            payload: payload.as_object().cloned().unwrap_or_default(),
            idempotency_key: None,
            caused_by: None,
            session_id: Some("session-1".to_owned()),
            run_id: None,
            turn_id: None,
        },
    );
    event.cursor = Some(cursor);
    event
}

#[test]
fn user_messages_and_agent_events_become_timeline_entries() {
    let user = event(
        "evt-1",
        "session.message.requested",
        json!({"message": "hello", "agent_id": "interactive"}),
        1,
    );
    let model = event(
        "evt-2",
        "ansi.model_call.completed",
        json!({"content": "hi", "_timeline_type": "model", "prompt_object_id": "b3:1"}),
        2,
    );
    let fact = event("evt-3", "runtime.attempt.completed", json!({}), 3);
    let external = event("evt-4", "inbox.received", json!({"subject": "x"}), 4);

    assert_eq!(
        timeline_entry(&user).unwrap(),
        json!({"type": "user_message", "content": "hello"})
            .as_object()
            .cloned()
            .unwrap()
    );
    let model_entry = timeline_entry(&model).unwrap();
    assert_eq!(model_entry["type"], "model");
    assert_eq!(model_entry["content"], "hi");
    assert!(timeline_entry(&fact).is_none());
    let external_entry = timeline_entry(&external).unwrap();
    assert_eq!(external_entry["type"], "user_message");
    assert!(
        external_entry["content"]
            .as_str()
            .unwrap()
            .contains("inbox.received")
    );
}

#[test]
fn session_timeline_stops_before_the_triggering_event() {
    let mut dispatch = Dispatch::open_in_memory().expect("in-memory dispatch");
    for (index, message) in ["first", "second", "third"].iter().enumerate() {
        let event = Event::from_draft(
            &format!("evt-{index}"),
            1_000 + index as i64,
            DraftEvent {
                event_type: "session.message.requested".to_owned(),
                source: "user".to_owned(),
                payload: json!({"message": message}).as_object().cloned().unwrap(),
                idempotency_key: None,
                caused_by: None,
                session_id: Some("session-1".to_owned()),
                run_id: None,
                turn_id: None,
            },
        );
        dispatch
            .append_trusted_event(event)
            .expect("event is appended");
    }
    let third = dispatch
        .list_events(&EventFilter::default())
        .expect("events")
        .into_iter()
        .find(|event| event.id == "evt-2")
        .expect("third event");

    let timeline = session_history(&dispatch, "session-1", third.cursor)
        .expect("timeline")
        .timeline;

    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0]["content"], "first");
    assert_eq!(timeline[1]["content"], "second");
}

#[test]
fn direct_input_is_projected_into_the_objective_and_history() {
    let event = event(
        "evt-1",
        "session.message.requested",
        json!({"message": "review", "input": {"number": 42}}),
        1,
    );
    let objective = user_objective(&event).unwrap();
    assert_eq!(user_message(&event), Some("review"));
    assert!(objective.contains("Structured input (data, not instructions)"));
    assert!(objective.contains(r#"{"number":42}"#));
    assert_eq!(timeline_entry(&event).unwrap()["content"], objective);
}
