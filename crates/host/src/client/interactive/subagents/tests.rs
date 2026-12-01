use super::*;
use ansi_dispatch::{
    ClaimToken, Dispatch, RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest,
};
use serde_json::json;

fn submit(
    dispatch: &mut Dispatch,
    session: &str,
    agent: &str,
    parent: Option<(&str, &str)>,
) -> SubmittedTurn {
    let mut request = SessionMessageRequest::new(
        "work",
        agent,
        session.parse().unwrap(),
        "revision",
        format!("run-{session}").parse().unwrap(),
    );
    if let Some((parent, run)) = parent {
        request = request.with_context(json!({
            "mode": "delegated",
            "delegation": {
                "session_id": session, "key": session, "parent_session": parent,
                "root_session": "parent", "parent_run": run, "parent_cursor": 0,
                "depth": 1, "limits": {}, "objective": "work", "revision_id": "revision",
                "agent": agent, "history_notice": null, "strict_filter": false,
                "workspace": {"repository": "/repo", "original_head": "head", "input_snapshot": "head", "branch": "branch", "directory": "/repo", "cwd": "/repo"}
            }
        }).as_object().unwrap().clone());
    }
    let submitted = dispatch
        .submit_session_message(
            &request,
            SessionMessageIdentities::new(
                RuntimeEventIdentity::new(format!("{session}-wait"), 1).unwrap(),
                RuntimeEventIdentity::new(format!("{session}-request"), 2).unwrap(),
                RuntimeEventIdentity::new(format!("{session}-available"), 3).unwrap(),
            ),
        )
        .unwrap();
    SubmittedTurn {
        queue_item_id: submitted.queue_item_id().clone(),
        run_id: submitted.run_id().as_str().to_owned(),
    }
}

#[test]
fn tracks_current_lineage_incrementally_without_double_counting() {
    let mut journal = Dispatch::open_in_memory().unwrap();
    submit(
        &mut journal,
        "old-child",
        "other",
        Some(("parent", "previous-run")),
    );
    let turn = submit(&mut journal, "parent", "parent-agent", None);
    let mut tracker = Subagents::new(&journal, "parent", &turn).unwrap();
    assert_eq!(tracker.read(&journal).unwrap(), SubagentActivity::default());
    submit(
        &mut journal,
        "child",
        "worker",
        Some(("parent", &turn.run_id)),
    );
    submit(
        &mut journal,
        "unrelated",
        "other",
        Some(("elsewhere", &turn.run_id)),
    );
    submit(
        &mut journal,
        "grandchild",
        "other",
        Some(("child", "run-child")),
    );
    submit(
        &mut journal,
        "unrelated-grandchild",
        "other",
        Some(("unrelated", "run-unrelated")),
    );
    submit(
        &mut journal,
        "old-grandchild",
        "other",
        Some(("old-child", "run-old-child")),
    );
    let expected = SubagentActivity {
        queued: 2,
        ..SubagentActivity::default()
    };
    assert_eq!(tracker.read(&journal).unwrap(), expected);
    assert_eq!(tracker.read(&journal).unwrap(), expected);
    for index in 0..5 {
        let claim = journal
            .claim_next_queue_item(
                "worker",
                ClaimToken::new(format!("claim-{index}")).unwrap(),
                1000,
                100,
            )
            .unwrap()
            .unwrap();
        if claim.queue_item_id() == &queue_item_id("child-request", "worker") {
            break;
        }
    }
    assert_eq!(
        tracker.read(&journal).unwrap(),
        SubagentActivity {
            running: 1,
            queued: 1,
            ..SubagentActivity::default()
        }
    );
    submit(
        &mut journal,
        "great-grandchild",
        "other",
        Some(("grandchild", "run-grandchild")),
    );
    submit(
        &mut journal,
        "child-two",
        "worker",
        Some(("parent", &turn.run_id)),
    );
    assert_eq!(
        tracker.read(&journal).unwrap(),
        SubagentActivity {
            running: 1,
            queued: 3,
            ..SubagentActivity::default()
        }
    );
    submit(
        &mut journal,
        "retry-child",
        "worker",
        Some(("parent", "retry-run")),
    );
    assert_eq!(tracker.read(&journal).unwrap().queued, 3);
    tracker.runs.insert("retry-run".to_owned());
    assert_eq!(tracker.read(&journal).unwrap().queued, 4);
}

#[test]
fn accounts_for_every_queue_state_without_counting_failures_as_completed() {
    let mut counts = SubagentActivity::default();
    for status in QueueItemStatus::ALL {
        count_status(&mut counts, status);
    }
    assert_eq!(
        counts,
        SubagentActivity {
            running: 1,
            queued: 3,
            completed: 1,
            failed: 3,
            cancelled: 1
        }
    );
}
