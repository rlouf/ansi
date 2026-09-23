//! Cancelling sessions and subtrees, and what a restarted runtime does
//! with the cancellations and claimed children the last one left behind.

use super::*;

#[test]
fn session_cancellation_preserves_children_and_accepts_followups_after_restart() {
    let (temporary, runtime, request) = child_runtime();
    let parent = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = parent["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("session-"));
    let binding = id.clone();
    let cwd = PathBuf::from(parent["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child_request = request.clone();
    child_request["parent"] = id.clone().into();
    child_request["cwd"] = parent["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child_request.as_object().unwrap().clone())
        .unwrap();
    let cancelled = runtime
        .session_control(
            serde_json::json!({"action":"cancel", "id":id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    let shown = runtime
        .session_control(
            serde_json::json!({"action":"show", "id":child["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["status"], "queued");
    let sent = runtime
        .session_control(
            serde_json::json!({"action":"send", "id":id, "text":"Try again"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["id"], id);
    assert_eq!(sent["status"], "queued");
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    let turns = crate::host::Projection::new(&dispatch).turns(&id).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    assert_ne!(turns[1].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    let child_turns = crate::host::Projection::new(&dispatch)
        .turns(child["id"].as_str().unwrap())
        .unwrap();
    assert_ne!(
        child_turns[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled
    );
}

#[test]
fn session_tree_cancellation_is_explicit_and_followups_remain_possible() {
    let (_temporary, runtime, request) = child_runtime();
    let parent = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = parent["id"].as_str().unwrap().to_owned();
    let binding = id.clone();
    let cwd = PathBuf::from(parent["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child_request = request.clone();
    child_request["parent"] = id.clone().into();
    child_request["cwd"] = parent["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child_request.as_object().unwrap().clone())
        .unwrap();
    runtime
        .session_control(
            serde_json::json!({"action":"cancel", "id":id, "cascade":true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    let shown = runtime
        .session_control(
            serde_json::json!({"action":"show", "id":child["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["status"], "cancelled");
    let sent = runtime
        .session_control(
            serde_json::json!({"action":"send", "id":child["id"], "text":"Try again"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["status"], "queued");
    runtime.shutdown().unwrap();
}

#[test]
fn recovery_finishes_a_durable_subtree_cancellation_without_cancelling_other_children() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child = request.clone();
    child["parent"] = Value::String(id.clone());
    child["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child.as_object().unwrap().clone())
        .unwrap();
    let mut other = request.clone();
    other["key"] = Value::String("independent".to_owned());
    let other = runtime
        .session_control(other.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    append_child_fact(
        &mut dispatch,
        "cancelled",
        &id,
        &id,
        serde_json::json!({"reason": "explicit subtree cancellation"}),
        Some(format!("job-cancel:{id}")),
    )
    .unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    for session in [&first["id"], &child["id"]] {
        let turns = crate::host::Projection::new(&dispatch)
            .turns(session.as_str().unwrap())
            .unwrap();
        assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    }
    let turns = crate::host::Projection::new(&dispatch)
        .turns(other["id"].as_str().unwrap())
        .unwrap();
    assert_ne!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
}

#[test]
fn recovery_interrupts_claimed_children_and_cancels_their_orphaned_children() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child = request.clone();
    child["parent"] = Value::String(id.clone());
    child["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child.as_object().unwrap().clone())
        .unwrap();
    let mut other = request.clone();
    other["key"] = Value::String("independent".to_owned());
    let other = runtime
        .session_control(other.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    // The lost runtime had claimed the parent's turn but recorded no
    // running attempt, which is what a crash mid-claim leaves behind.
    let claim = dispatch
        .claim_next_queue_item_in_lane(
            AGENT_WORKER_NAME,
            ClaimToken::new("claim-lost").unwrap(),
            AGENT_LEASE_MS,
            current_time_ms().unwrap(),
            QueueLane::Any,
        )
        .unwrap()
        .expect("the parent's turn is claimable");
    let claimed = dispatch
        .queue_item(claim.queue_item_id())
        .unwrap()
        .expect("claimed item");
    assert_eq!(
        claimed.session_id().map(|session| session.as_str()),
        Some(id.as_str())
    );
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    let projection = crate::host::Projection::new(&dispatch);
    assert_eq!(
        projection.turns(&id).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled
    );
    assert_eq!(
        projection.turns(child["id"].as_str().unwrap()).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled,
        "a child of an interrupted parent never starts"
    );
    assert_ne!(
        projection.turns(other["id"].as_str().unwrap()).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled,
        "an unrelated queued job is left to run"
    );
    let events = dispatch.list_events(&EventFilter::default()).unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "ansi.job.interrupted"
                && event.session_id.as_deref() == Some(id.as_str()))
    );
    assert!(events.iter().any(|event| {
        event.event_type == "ansi.job.cancelled"
            && event.session_id.as_deref() == child["id"].as_str()
            && event.payload["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("runtime loss"))
    }));
}
