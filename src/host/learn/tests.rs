//! Unit tests for `ansi learn`: friction extraction, watermarks, CoW staging,
//! write-scope enforcement, and static validation.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use ansi_dispatch::{
    DeliveryAborted, DeliveryConflicted, DeliveryPrepared, Dispatch, RuntimeEventIdentity,
    SessionMessageIdentities, SessionMessageRequest,
};
use ansi_journal::Event;
use serde_json::{Map, json};
use tempfile::TempDir;

use super::{
    FrictionKind, LearnFilter, LearnStage, LearnTarget, LearnWatermarkStore, extract_friction,
    parse_since_duration, validate_staged_changes,
};
use crate::host::ProjectRevisionStore;

fn obj(value: serde_json::Value) -> Map<String, serde_json::Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn event(
    id: &str,
    ts: i64,
    event_type: &str,
    session_id: &str,
    payload: serde_json::Value,
) -> Event {
    Event {
        id: id.to_owned(),
        event_type: event_type.to_owned(),
        source: "agent:coder".to_owned(),
        payload: obj(payload),
        idempotency_key: None,
        caused_by: None,
        session_id: Some(session_id.to_owned()),
        run_id: Some("run-1".to_owned()),
        turn_id: None,
        timestamp_ms: ts,
        cursor: None,
    }
}

#[test]
fn parses_since_durations_and_persists_watermarks() {
    assert_eq!(
        parse_since_duration("7d").unwrap(),
        Duration::from_secs(7 * 86_400)
    );
    assert_eq!(
        parse_since_duration("24h").unwrap(),
        Duration::from_secs(24 * 3_600)
    );
    assert_eq!(
        parse_since_duration("30m").unwrap(),
        Duration::from_secs(1_800)
    );
    assert_eq!(
        parse_since_duration("45s").unwrap(),
        Duration::from_secs(45)
    );
    assert!(parse_since_duration("0d").is_err());
    assert!(parse_since_duration("5w").is_err());

    let dir = TempDir::new().unwrap();
    let db = dir.path().join("ansi.sqlite");
    let mut store = LearnWatermarkStore::load(&db).unwrap();
    assert_eq!(store.get(Some(dir.path()), "coder"), None);
    store.advance(Some(dir.path()), "coder", 42);
    store.advance(Some(dir.path()), "coder", 10);
    store.save(&db).unwrap();

    let reloaded = LearnWatermarkStore::load(&db).unwrap();
    assert_eq!(reloaded.get(Some(dir.path()), "coder"), Some(42));
}

#[test]
fn extracts_mechanical_delivery_retry_truncation_correction_and_recurring_friction() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("ansi.sqlite");
    let revisions = ProjectRevisionStore::new(dir.path().join("revisions"));
    let mut dispatch = Dispatch::open(&db_path).unwrap();

    let session_id = "sess-friction-1";
    let request = SessionMessageRequest::new(
        "Fix parser",
        "coder",
        session_id.parse().unwrap(),
        "rev-1",
        "run-1".parse().unwrap(),
    );
    let submitted = dispatch
        .submit_session_message(
            &request,
            SessionMessageIdentities::new(
                RuntimeEventIdentity::new("unused-1", 1_000).unwrap(),
                RuntimeEventIdentity::new("input-1", 1_000).unwrap(),
                RuntimeEventIdentity::new("avail-1", 1_000).unwrap(),
            ),
        )
        .unwrap();

    // Model reply + follow-up user correction.
    dispatch
        .append_trusted_event(event(
            "evt-model-1",
            1_010,
            "ansi.model_call.completed",
            session_id,
            json!({"content": "Done."}),
        ))
        .unwrap();
    dispatch
        .append_trusted_event(event(
            "evt-user-2",
            1_020,
            ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED,
            session_id,
            json!({"message": "No, you forgot to run cargo test"}),
        ))
        .unwrap();

    // Pre-finish rejection.
    dispatch
        .append_trusted_event(event(
            "evt-pf-1",
            1_030,
            ansi_agent::PRE_FINISH_REJECTED_EVENT,
            session_id,
            json!({
                "attempt": 1,
                "max_retries": 2,
                "feedback": "cargo test failed"
            }),
        ))
        .unwrap();

    // Two identical pipeline tool calls, one failing and truncated.
    for (idx, ok, truncated) in [(1, false, true), (2, true, false)] {
        dispatch
            .append_trusted_event(event(
                &format!("evt-tool-{idx}"),
                1_040 + idx,
                "ansi.tool_call.completed",
                session_id,
                json!({
                    "name": "bash",
                    "result": {
                        "ok": ok,
                        "content": [{"type": "text", "text": "noisy test output"}],
                        "metadata": {
                            "command": "cargo test --workspace | tail -n 20",
                            "stdout_truncated": truncated,
                            "stderr_truncated": false,
                            "timed_out": false
                        }
                    }
                }),
            ))
            .unwrap();
    }

    // Delivery conflict and delivery abort signals (from daemon/writes runs).
    let qi = submitted.queue_item_id().clone();
    dispatch
        .record_delivery_prepared(
            RuntimeEventIdentity::new("evt-del-p1", 1_050).unwrap(),
            &DeliveryPrepared {
                delivery_id: "del-1".to_owned(),
                queue_item_id: qi.clone(),
                event_id: submitted.event_id().to_owned(),
                target_agent: "coder".to_owned(),
                session_id: Some(session_id.parse().unwrap()),
                run_id: Some("run-1".parse().unwrap()),
                stage_id: "stage1".to_owned(),
                stage_path: "/tmp/stage1".to_owned(),
                base_path: dir.path().display().to_string(),
                landing_policy: "apply".to_owned(),
                branch: None,
            },
        )
        .unwrap();
    dispatch
        .record_delivery_conflicted(
            RuntimeEventIdentity::new("evt-del-c1", 1_060).unwrap(),
            &DeliveryConflicted {
                delivery_id: "del-1".to_owned(),
                conflict_paths: vec!["src/main.rs".to_owned()],
                error: "path src/main.rs is outside writes scope".to_owned(),
            },
        )
        .unwrap();
    dispatch
        .record_delivery_prepared(
            RuntimeEventIdentity::new("evt-del-p2", 1_070).unwrap(),
            &DeliveryPrepared {
                delivery_id: "del-2".to_owned(),
                queue_item_id: qi,
                event_id: submitted.event_id().to_owned(),
                target_agent: "coder".to_owned(),
                session_id: Some(session_id.parse().unwrap()),
                run_id: Some("run-2".parse().unwrap()),
                stage_id: "stage2".to_owned(),
                stage_path: "/tmp/stage2".to_owned(),
                base_path: dir.path().display().to_string(),
                landing_policy: "apply".to_owned(),
                branch: None,
            },
        )
        .unwrap();
    dispatch
        .record_delivery_aborted(
            RuntimeEventIdentity::new("evt-del-a2", 1_080).unwrap(),
            &DeliveryAborted {
                delivery_id: "del-2".to_owned(),
                reason: "cancelled by user".to_owned(),
            },
        )
        .unwrap();

    let report = extract_friction(&dispatch, &revisions, &LearnFilter::default()).unwrap();
    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.inferred_agent.as_deref(), Some("coder"));
    let kinds: Vec<FrictionKind> = report.items.iter().map(|i| i.kind).collect();
    assert!(
        kinds.contains(&FrictionKind::MechanicalFailure),
        "{kinds:?}"
    );
    assert!(kinds.contains(&FrictionKind::DeliveryFailure), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::ToolRetry), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::OutputTruncation), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::UserCorrection), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::RecurringCommand), "{kinds:?}");
}

#[test]
fn learn_stage_enforces_write_scope_and_static_validation_catches_errors() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join("agents/coder/hooks")).unwrap();
    fs::write(root.join("agents/coder/AGENT.md"), "---\n---\nBase.\n").unwrap();
    fs::write(root.join("ansi.toml"), "[[models]]\n").unwrap();

    let stage = LearnStage::begin(LearnTarget {
        root: root.clone(),
        slug: "coder".to_owned(),
        is_global: false,
    })
    .unwrap();

    // Out-of-scope edit to ansi.toml must be rejected by WriteScope.
    fs::write(stage.work_path().join("ansi.toml"), "malicious = true\n").unwrap();
    assert!(stage.diff().is_err());
    // Revert ansi.toml and edit in-scope agent files instead.
    fs::write(stage.work_path().join("ansi.toml"), "[[models]]\n").unwrap();

    // Non-executable hook triggers static validation error.
    let hook = stage.work_path().join("agents/coder/hooks/pre-finish");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
    let diff = stage.diff().unwrap();
    let report =
        validate_staged_changes(&stage.work_path(), "coder", &diff.files, &diff.unified_diff);
    assert!(!report.is_ok(), "{report:?}");
    assert!(report.errors.iter().any(|e| e.contains("not executable")));

    // Making hook executable passes validation and lands cleanly via stagefs Apply.
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let diff = stage.diff().unwrap();
    let report =
        validate_staged_changes(&stage.work_path(), "coder", &diff.files, &diff.unified_diff);
    assert!(report.is_ok(), "{report:?}");

    let _outcome = stage.land_apply().unwrap();
    assert!(root.join("agents/coder/hooks/pre-finish").is_file());
    assert_eq!(
        fs::read_to_string(root.join("ansi.toml")).unwrap(),
        "[[models]]\n"
    );
}
