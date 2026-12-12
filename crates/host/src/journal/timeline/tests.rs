use ansi_journal::{DraftEvent, EventFilter};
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
        timeline_entry(user).unwrap(),
        json!({"type": "user_message", "content": "hello"})
            .as_object()
            .cloned()
            .unwrap()
    );
    let model_entry = timeline_entry(model).unwrap();
    assert_eq!(model_entry["type"], "model");
    assert_eq!(model_entry["content"], "hi");
    assert!(timeline_entry(fact).is_none());
    let external_entry = timeline_entry(external).unwrap();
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
    for mut fact in [
        event("evt-0", USER_MESSAGE_EVENT, json!({"message":"first"}), 0),
        event("ignored", "runtime.internal", json!({}), 0),
        event("evt-1", USER_MESSAGE_EVENT, json!({"message":"second"}), 0),
        event("evt-2", USER_MESSAGE_EVENT, json!({"message":"third"}), 0),
        event("external", "Runtime.changed", json!({}), 0),
    ] {
        fact.cursor = None;
        dispatch
            .append_trusted_event(fact)
            .expect("event is appended");
    }
    let all = dispatch.list_events(&EventFilter::default()).unwrap();
    assert_eq!(all.len(), 5);
    for from in [0, 1, 2, 3, 4, 5, 6, u64::MAX / 2, u64::MAX] {
        for before in [None, Some(0), Some(3), Some(4), Some(u64::MAX)] {
            let expected = all
                .iter()
                .filter(|e| {
                    let cursor = e.cursor.unwrap();
                    !e.event_type.starts_with(RUNTIME_EVENT_PREFIX)
                        && cursor >= from
                        && before.is_none_or(|end| cursor < end)
                })
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(
                dispatch
                    .list_session_history_range("session-1", from, before)
                    .unwrap(),
                expected
            );
        }
    }
    let third = &all[3];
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
    assert_eq!(timeline_entry(event).unwrap()["content"], objective);
}

fn history_fixture() -> Dispatch {
    use crate::event_types::{
        CONTEXT_COMPACTED, CONTEXT_PINNED, CONTEXT_RESTORED, CONTEXT_UNPINNED,
    };
    let mut db = Dispatch::open_in_memory().unwrap();
    let events = [
        ("parent", USER_MESSAGE_EVENT, json!({"message":"root"})),
        ("parent", CONTEXT_PINNED, json!({"object_id":"keep"})),
        ("parent", USER_MESSAGE_EVENT, json!({"message":"too late"})),
        (
            "child",
            FORK_EVENT,
            json!({"parent_session":"parent","parent_cursor":2}),
        ),
        (
            "child",
            JOB_JOINED,
            json!({"_timeline_type":"user_message","content":"joined"}),
        ),
        (
            "child",
            "ansi.model_call.completed",
            json!({"_timeline_type":"model","content":"answer"}),
        ),
        ("other", USER_MESSAGE_EVENT, json!({"message":"private"})),
        (
            "child",
            CONTEXT_COMPACTED,
            json!({"object_id":"summary","summary":"short","replaced_object_ids":["old"]}),
        ),
        (
            "child",
            USER_MESSAGE_EVENT,
            json!({"message":"next","input":{"x":1}}),
        ),
        ("child", CONTEXT_UNPINNED, json!({"object_id":"keep"})),
        ("child", CONTEXT_RESTORED, json!({"object_id":"summary"})),
        (
            "child",
            "ansi.tool_call.started",
            json!({"_timeline_type":"tool_call","id":"a","name":"bash"}),
        ),
        ("child", "inbox.received", json!({"key":2})),
        (
            "leaf",
            FORK_EVENT,
            json!({"parent_session":"child","parent_cursor":9}),
        ),
    ];
    for (i, (session, kind, payload)) in events.into_iter().enumerate() {
        let mut fact = event(&format!("event-{i}"), kind, payload, 0);
        fact.session_id = Some(session.to_owned());
        fact.cursor = None;
        db.append_trusted_event(fact).unwrap();
    }
    db
}

#[test]
fn history_boundaries_preserve_pending_joins_and_frozen_forks() {
    let db = history_fixture();
    let contents = |session, before| {
        session_history(&db, session, Some(before))
            .unwrap()
            .timeline
            .into_iter()
            .filter_map(|row| row.get("content")?.as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    assert!(contents("child", 4).is_empty());
    assert_eq!(contents("child", 6), ["root", "joined"]);
    // The pending join remains last until the next direct user message.
    assert_eq!(contents("child", 9), ["root", "answer", "joined"]);
    let next = "next\n\nStructured input (data, not instructions):\n{\"x\":1}";
    assert_eq!(contents("child", 10), ["root", "answer", "joined", next]);
    assert_eq!(contents("leaf", 15), ["root", "answer", "joined", next]);
    assert_eq!(
        contents("child", 14).last().unwrap(),
        "Event inbox.received from test:\n{\"key\":2}"
    );
    let leaf = session_history(&db, "leaf", None).unwrap();
    assert_eq!(leaf.context_state.pins[0].object_id, "keep");
    assert_eq!(leaf.context_state.compactions[0].object_id, "summary");
    let child = session_history(&db, "child", None).unwrap();
    assert_eq!(child.context_state, ansi_agent::ContextState::default());
}

fn history_prompt(history: &SessionHistory) -> ansi_agent::PromptBuild {
    ansi_agent::build_prompt(
        &ansi_agent::PromptInput {
            objective: "continue".into(),
            timeline: history.timeline.clone(),
            context_state: history.context_state.clone(),
            ..Default::default()
        },
        &ansi_agent::PromptEnvironment {
            working_directory: "/".into(),
            calendar_date: "2026-12-12".into(),
        },
    )
    .unwrap()
}

#[test]
fn replay_prompt_id_pins_order_and_trigger_boundary() {
    let db = history_fixture();
    let mut history = session_history(&db, "child", Some(10)).unwrap();
    let prompt = history_prompt(&history);
    history.timeline.swap(1, 2);
    assert_ne!(prompt, history_prompt(&history));
    assert_ne!(
        prompt,
        history_prompt(&session_history(&db, "child", Some(9)).unwrap())
    );
    assert_eq!(
        prompt.prompt_object_id,
        "b3:2dbe1bc030e5a65d95fcd341347d050d6bfac8d2bacabfba8ca972187329e1fe"
    );
}

#[test]
fn resuming_at_each_cutoff_matches_uninterrupted_replay() {
    let db = history_fixture();
    // Cursor 4 is a fork. A new fork always restarts the ancestor walk.
    for split in 5..=14 {
        let mut history = session_history(&db, "child", Some(split)).unwrap();
        for end in split..=14 {
            if end > split {
                for event in db
                    .list_session_history_range("child", end - 1, Some(end))
                    .unwrap()
                {
                    history.apply(event);
                }
            }
            let replay = session_history(&db, "child", Some(end)).unwrap();
            assert_eq!(history, replay, "split {split}, end {end}");
            assert_eq!(history_prompt(&history), history_prompt(&replay));
        }
    }
}

#[test]
fn fork_walk_visits_each_session_once_even_in_a_cycle() {
    let mut db = history_fixture();
    for (id, child, parent) in [("cycle", "parent", "leaf"), ("again", "leaf", "child")] {
        let mut fork = event(
            id,
            FORK_EVENT,
            json!({"parent_session":parent,"parent_cursor":99}),
            0,
        );
        fork.session_id = Some(child.into());
        fork.cursor = None;
        db.append_trusted_event(fork).unwrap();
    }
    let history = session_history(&db, "parent", None).unwrap();
    let messages: Vec<_> = history
        .timeline
        .iter()
        .map(|row| row["content"].as_str().unwrap())
        .collect();
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[..4], ["root", "too late", "answer", "joined"]);
}

#[test]
fn active_snapshots_isolate_retries_workers_forks_and_restarts() {
    let db = history_fixture();
    let mut active = ActiveHistories::default();
    let mut read = |end| {
        let snapshot = active.snapshot(&db, "child", end).unwrap();
        assert_eq!(*snapshot, session_history(&db, "child", end).unwrap());
        snapshot
    };
    drop(read(Some(4)));
    let worker = read(Some(6)); // A fork in the delta needs the parent walk.
    drop(read(Some(5)));
    drop(read(None));
    drop(read(Some(10)));
    assert!(std::sync::Arc::ptr_eq(&worker, &read(Some(6))));
    drop(worker);
    for end in 7..=14 {
        drop(read(Some(end)));
    }
    let old = read(Some(14));
    active.invalidate();
    let other = Dispatch::open_in_memory().unwrap();
    assert!(
        active
            .snapshot(&other, "child", Some(14))
            .unwrap()
            .timeline
            .is_empty()
    );
    assert_eq!(
        *old,
        *ActiveHistories::default()
            .snapshot(&db, "child", Some(14))
            .unwrap()
    );
}

#[test]
fn only_successful_reads_and_committed_events_advance_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.sqlite");
    let mut db = Dispatch::open(&path).unwrap();
    let conn = rusqlite::Connection::open(path).unwrap();
    let mut active = ActiveHistories::default();
    let append = |db: &mut Dispatch, id: &str| {
        let mut fact = event(id, USER_MESSAGE_EVENT, json!({"message":id}), 0);
        fact.cursor = None;
        db.append_trusted_event(fact)
    };
    append(&mut db, "first").unwrap();
    drop(active.snapshot(&db, "session-1", Some(2)).unwrap());
    conn.execute_batch(
        "CREATE TRIGGER refuse BEFORE INSERT ON journal_entries
         BEGIN SELECT RAISE(FAIL,'refuse'); END;",
    )
    .unwrap();
    assert!(append(&mut db, "lost").is_err());
    conn.execute_batch("DROP TRIGGER refuse").unwrap();
    append(&mut db, "second").unwrap();
    append(&mut db, "third").unwrap();
    let read = |active: &mut ActiveHistories, end| active.snapshot(&db, "session-1", Some(end));
    // Fail on the last row after one successful decode. Repair it and poison
    // the old prefix to prove the retry only reads the requested interval.
    conn.execute_batch("UPDATE journal_entries SET payload_bytes=x'ff' WHERE cursor=3")
        .unwrap();
    assert!(read(&mut active, 4).is_err());
    assert_eq!(read(&mut active, 2).unwrap().timeline.len(), 1);
    conn.execute_batch(
        r#"UPDATE journal_entries SET payload_bytes=CAST('{"message":"third"}' AS BLOB)
           WHERE cursor=3;
           UPDATE journal_entries SET payload_bytes=x'ff' WHERE cursor=1;"#,
    )
    .unwrap();
    let resumed = read(&mut active, 4).unwrap();
    assert_eq!(resumed.timeline.len(), 3);
    assert_eq!(resumed.timeline[1]["content"], "second");
    assert_eq!(resumed.timeline[2]["content"], "third");
    assert!(read(&mut ActiveHistories::default(), 4).is_err());
}
