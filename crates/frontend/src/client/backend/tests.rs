use super::*;
use serde_json::json;

fn event(event_type: &str, payload: Value) -> Event {
    Event::from_draft(
        "evt-1",
        0,
        ansi_journal::DraftEvent {
            event_type: event_type.to_owned(),
            source: "test".to_owned(),
            payload: payload.as_object().cloned().unwrap_or_default(),
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        },
    )
}

#[test]
fn journal_events_replay_as_the_progress_a_live_run_reports() {
    let started = progress_from_event(
        &event(
            TOOL_STARTED_EVENT,
            json!({"name": "bash", "capability_id": "ansi.bash", "input": {"command": "ls"}}),
        ),
        "q-1",
    );
    assert!(matches!(
        started.as_slice(),
        [TurnProgress::Observation(Observation::ToolCallStarted { name, input, .. })]
            if name == "bash" && input["command"] == "ls"
    ));
    let finished = progress_from_event(
        &event(
            TOOL_FAILED_EVENT,
            json!({"name": "bash", "result": {"ok": false}}),
        ),
        "q-1",
    );
    assert!(matches!(
        finished.as_slice(),
        [TurnProgress::Observation(Observation::ToolCallFinished { status, .. })]
            if status == "failed"
    ));
    let message = progress_from_event(&event(MODEL_CALL_EVENT, json!({"content": "Done."})), "q-1");
    assert!(matches!(message.as_slice(), [TurnProgress::Message(text)] if text == "Done."));
    assert!(
        progress_from_event(&event(MODEL_CALL_EVENT, json!({"content": ""})), "q-1").is_empty()
    );
    let failed = progress_from_event(
        &event(TURN_FAILED_EVENT, json!({"reason": "budget"})),
        "q-1",
    );
    assert!(
        matches!(failed.as_slice(), [TurnProgress::Failed(text)] if text == "turn aborted: budget")
    );
}

#[test]
fn attempt_starts_count_only_for_the_followed_queue_item() {
    let mine = progress_from_event(
        &event(
            ATTEMPT_STARTED_EVENT,
            json!({"queue_item_id": "q-1", "attempt_number": 2}),
        ),
        "q-1",
    );
    assert!(matches!(
        mine.as_slice(),
        [TurnProgress::AttemptStarted { attempt: 2 }]
    ));
    let other = progress_from_event(
        &event(
            ATTEMPT_STARTED_EVENT,
            json!({"queue_item_id": "q-2", "attempt_number": 2}),
        ),
        "q-1",
    );
    assert!(other.is_empty());
}
