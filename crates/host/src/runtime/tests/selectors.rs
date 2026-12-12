//! How a child is named from outside: exact ids first and unique prefixes
//! resolved to canonical ids.

use super::*;

#[test]
fn public_child_selectors_prefer_exact_ids_and_reject_ambiguous_or_missing() {
    let (_temporary, runtime, mut request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    request["key"] = Value::String("request-2".to_owned());
    let second = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let second_id = second["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("session-") && second_id.starts_with("session-"));

    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], id);
    assert_eq!(shown["status"], "queued");
    assert_eq!(shown["context"]["session_id"], id);
    assert_eq!(shown.get("answer"), Some(&Value::Null));
    for field in ["waiting_on", "queued", "result"] {
        assert!(shown.get(field).is_none());
    }

    let before = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    for action in ["show", "send", "cancel"] {
        for (selector, diagnostic) in [
            ("session-", "ambiguous session ID"),
            ("missing-session", "unknown session ID"),
        ] {
            let error = runtime
                .session_control(
                    serde_json::json!({"action": action, "id": selector,
                        "text": "must not be submitted"})
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{action}: {error}");
            use std::error::Error;
            let nested = error.context("test adapter");
            let cause = nested.source().unwrap().source().unwrap();
            assert!(cause.is::<session_control::Rejection>());
        }
    }
    let after = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
    runtime.shutdown().unwrap();
}

#[test]
fn public_child_prefixes_persist_canonical_ids() {
    let (_temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = child["id"].as_str().unwrap().to_owned();
    let prefix = &id[..12];
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": prefix})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], id);
    let sent = runtime
        .session_control(
            serde_json::json!({"action": "send", "id": prefix, "text": "follow up"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["id"], id);
    let cancelled = runtime
        .session_control(
            serde_json::json!({"action": "cancel", "id": prefix})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(cancelled["id"], id);
    let events = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    let mut messages = 0;
    let mut cancellations = 0;
    for event in events {
        match event.event_type.as_str() {
            "session.message.requested" => {
                messages += 1;
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
                assert_eq!(event.payload["context"]["delegation"]["session_id"], id);
            }
            "ansi.job.cancelled" => {
                cancellations += 1;
                assert_eq!(event.payload["session_id"], id);
            }
            _event_type => {}
        }
    }
    assert_eq!(messages, 2);
    assert_eq!(cancellations, 1);
    runtime.shutdown().unwrap();
}

#[test]
fn transport_and_actor_agree_on_reads_and_reject_bad_envelopes() {
    let (_temp, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    for params in [
        serde_json::json!({"action":"list"}),
        serde_json::json!({"action":"show","id":child["id"]}),
    ] {
        let params = params.as_object().unwrap().clone();
        assert!(session_read_action(&params));
        let answer = runtime.session_control(params.clone()).unwrap();
        assert_eq!(
            runtime
                .query(move |db| answer_session_read(db, params))
                .unwrap()
                .unwrap(),
            answer
        );
    }
    for bad in [
        serde_json::json!({"action":"send","id":"child","text":""}),
        serde_json::json!({"action":"list","origin":1}),
        serde_json::json!({"action":"unknown"}),
    ] {
        let bad = bad.as_object().unwrap().clone();
        assert!(!session_read_action(&bad));
        let err = runtime.session_control(bad.clone()).unwrap_err();
        let other = runtime
            .query(move |db| answer_session_read(db, bad))
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), other.to_string());
    }
    let params = request.as_object().unwrap().clone();
    assert!(
        runtime
            .query(move |db| answer_session_read(db, params))
            .unwrap()
            .is_err()
    );
    runtime.shutdown().unwrap();
}

#[test]
fn guest_writes_require_verified_ownership_before_any_changes() {
    let (_temp, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = &child["id"];
    let history = || {
        runtime
            .query(|db| db.list_events(&EventFilter::default()).unwrap())
            .unwrap()
    };
    let before = history();
    for (action, caller) in [
        ("cancel", None),
        ("cancel", Some("other")),
        ("send", Some("other")),
        ("name", Some("parent")),
        ("fork", Some("parent")),
    ] {
        let v = serde_json::json!({"origin":"guest","caller_session":caller,"id":id,"action":action,"turn":1,"text":"next","name":"wrong"});
        runtime
            .session_control(v.as_object().unwrap().clone())
            .unwrap_err();
    }
    assert_eq!(before, history());
    let permitted =
        serde_json::json!({"origin":"guest","caller_session":"parent","id":id,"action":"cancel"});
    assert_eq!(
        runtime
            .session_control(permitted.as_object().unwrap().clone())
            .unwrap()["status"],
        "cancelled"
    );
    runtime.shutdown().unwrap();
}
