//! Unit tests for `ansi learn`: friction extraction, watermarks, CoW staging,
//! write-scope enforcement, and static validation.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use ansi_dispatch::{
    Dispatch, RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest,
};
use ansi_journal::Event;
use serde_json::{Map, json};
use tempfile::TempDir;

use super::{
    FrictionKind, LearnFilter, LearnWatermarkStore, extract_friction, parse_since_duration,
    validate_agent_target,
};
use ansi_host::ProjectRevisionStore;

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
    let _submitted = dispatch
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

    let report = extract_friction(&dispatch, &revisions, &LearnFilter::default()).unwrap();
    assert_eq!(report.sessions.len(), 1);
    assert_eq!(report.inferred_agent.as_deref(), Some("coder"));
    let kinds: Vec<FrictionKind> = report.items.iter().map(|i| i.kind).collect();
    assert!(
        kinds.contains(&FrictionKind::MechanicalFailure),
        "{kinds:?}"
    );
    assert!(kinds.contains(&FrictionKind::ToolRetry), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::OutputTruncation), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::UserCorrection), "{kinds:?}");
    assert!(kinds.contains(&FrictionKind::RecurringCommand), "{kinds:?}");
}

#[test]
fn static_validation_catches_non_executable_hooks_and_passes_when_fixed() {
    let dir = TempDir::new().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join("agents/coder/hooks")).unwrap();
    fs::write(root.join("agents/coder/AGENT.md"), "---\n---\nBase.\n").unwrap();

    // Non-executable hook triggers static validation error.
    let hook = root.join("agents/coder/hooks/pre-finish");
    fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o644)).unwrap();
    let report = validate_agent_target(&root, "coder");
    assert!(!report.is_ok(), "{report:?}");
    assert!(report.errors.iter().any(|e| e.contains("not executable")));

    // Making hook executable passes validation cleanly.
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let report = validate_agent_target(&root, "coder");
    assert!(report.is_ok(), "{report:?}");
}
