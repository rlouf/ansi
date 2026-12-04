use std::io::Cursor;

use ansi_dispatch::{
    AttemptCompletion, AttemptCompletionDisposition, ClaimToken, Dispatch, DispatchError,
    EventPattern, JOURNAL_EXPORT_FORMAT, JournalExportRecord, Route, RunId, RuntimeEventIdentity,
    SessionId, SessionMessageIdentities, SessionMessageRequest, SessionRule,
};
use ansi_journal::{Event, EventFilter, HeadExpectation, VerificationErrorKind};
use serde_json::{Map, json};
use tempfile::tempdir;

fn make_event(id: &str, event_type: &str, timestamp_ms: i64) -> Event {
    Event {
        id: id.to_owned(),
        event_type: event_type.to_owned(),
        source: "export-test".to_owned(),
        payload: serde_json::from_value(json!({
            "z": 2,
            "a": 1,
            "ratio": 1.25,
            "nested": {"flag": true, "tags": ["alpha", "beta"]}
        }))
        .unwrap(),
        idempotency_key: Some(format!("idem:{id}")),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
        timestamp_ms,
        cursor: None,
    }
}

fn populate_rich_store(dispatch: &mut Dispatch) {
    // 1. External ingress event + routed queue item.
    let ingress = make_event("evt_ingress_1", "webhook.received", 1_000);
    dispatch.ingest_event(ingress).unwrap();
    let route = Route::new(
        "triage",
        vec![EventPattern::new("webhook.received")],
        SessionRule::PerEvent,
        vec!["repo:ansi".to_owned()],
        Some("rev_1".to_owned()),
    );
    dispatch
        .route_ingress_event(
            "evt_ingress_1",
            &[route],
            &[RuntimeEventIdentity::new("evt_route_1", 1_001).unwrap()],
        )
        .unwrap();

    // 2. Trusted event with causal linkage and session/run/turn metadata.
    let mut trusted = make_event("evt_trusted_1", "ansi.custom.note", 1_002);
    trusted.caused_by = Some("evt_ingress_1".to_owned());
    trusted.session_id = Some("sess_alpha".to_owned());
    trusted.run_id = Some("run_1".to_owned());
    trusted.turn_id = Some("turn_1".to_owned());
    dispatch.append_trusted_event(trusted).unwrap();

    // 3. Session message that runs through claim -> start -> complete.
    let session_alpha: SessionId = "sess_alpha".parse().unwrap();
    let run_1: RunId = "run_1".parse().unwrap();
    let request_1 = SessionMessageRequest::new(
        "hello world",
        "coder",
        session_alpha.clone(),
        "rev_1",
        run_1,
    );
    dispatch
        .submit_session_message(
            &request_1,
            SessionMessageIdentities::new(
                RuntimeEventIdentity::new("evt_wait_cancel_1", 2_000).unwrap(),
                RuntimeEventIdentity::new("evt_msg_1", 2_001).unwrap(),
                RuntimeEventIdentity::new("evt_avail_1", 2_002).unwrap(),
            ),
        )
        .unwrap();

    let claim = dispatch
        .claim_next_queue_item("worker-1", ClaimToken::new("tok_1").unwrap(), 30_000, 2_010)
        .unwrap()
        .expect("expected an available queue item");
    let _started = dispatch
        .start_claimed_attempt(
            &claim,
            2_011,
            RuntimeEventIdentity::new("evt_q_claimed_1", 2_011).unwrap(),
            RuntimeEventIdentity::new("evt_attempt_start_1", 2_012).unwrap(),
            "2026-11-24T12:00:00Z",
            None,
        )
        .unwrap();
    let completion = AttemptCompletion::new(
        "2026-11-24T12:00:05Z",
        AttemptCompletionDisposition::Succeeded,
        Map::new(),
        Vec::new(),
    );
    dispatch
        .complete_claimed_attempt(
            &claim,
            2_020,
            &[
                RuntimeEventIdentity::new("evt_attempt_done_1", 2_020).unwrap(),
                RuntimeEventIdentity::new("evt_q_done_1", 2_021).unwrap(),
            ],
            &completion,
        )
        .unwrap();

    // 4. Second session with a queued message.
    let session_beta: SessionId = "sess_beta".parse().unwrap();
    let run_2: RunId = "run_2".parse().unwrap();
    let request_2 = SessionMessageRequest::new("follow up", "coder", session_beta, "rev_1", run_2);
    dispatch
        .submit_session_message(
            &request_2,
            SessionMessageIdentities::new(
                RuntimeEventIdentity::new("evt_wait_cancel_2", 3_000).unwrap(),
                RuntimeEventIdentity::new("evt_msg_2", 3_001).unwrap(),
                RuntimeEventIdentity::new("evt_avail_2", 3_002).unwrap(),
            ),
        )
        .unwrap();
}

#[test]
fn round_trip_preserves_journal_and_all_projections() {
    let dir = tempdir().unwrap();
    let source_path = dir.path().join("source.sqlite");
    let target_path = dir.path().join("target.sqlite");

    let mut source = Dispatch::open(&source_path).unwrap();
    populate_rich_store(&mut source);

    let expected_head = source.head().unwrap();
    let expected_events = source.list_events(&EventFilter::default()).unwrap();
    let expected_queue = source.list_queue_items().unwrap();
    let expected_attempts = source.list_attempts().unwrap();
    let expected_sessions = source.list_sessions().unwrap();
    assert!(!expected_events.is_empty());
    assert!(!expected_queue.is_empty());
    assert!(!expected_attempts.is_empty());
    assert!(!expected_sessions.is_empty());

    // Export through a read-only handle just as `ansi runtime journal export` does.
    let reader_handle = Dispatch::open_read_only(&source_path).unwrap();
    let mut exported = Vec::new();
    let exported_count = reader_handle.export_journal(&mut exported).unwrap();
    assert_eq!(exported_count, expected_events.len());

    // Verify every emitted line is a well-formed journal-v0 record.
    let exported_text = String::from_utf8(exported.clone()).unwrap();
    let lines: Vec<&str> = exported_text.lines().collect();
    assert_eq!(lines.len(), exported_count);
    for (index, line) in lines.iter().enumerate() {
        let record: JournalExportRecord = serde_json::from_str(line).unwrap();
        assert_eq!(record.format, JOURNAL_EXPORT_FORMAT);
        assert_eq!(record.cursor, (index + 1) as u64);
    }

    // Import into a brand-new database and compare every view.
    let mut target = Dispatch::open(&target_path).unwrap();
    let mut cursor = Cursor::new(&exported);
    let imported_count = target.import_journal(&mut cursor).unwrap();
    assert_eq!(imported_count, exported_count);

    assert_eq!(target.head().unwrap(), expected_head);
    target
        .verify_journal(HeadExpectation::Exact(expected_head.as_ref()))
        .unwrap();
    assert_eq!(
        target.list_events(&EventFilter::default()).unwrap(),
        expected_events
    );
    assert_eq!(target.list_queue_items().unwrap(), expected_queue);
    assert_eq!(target.list_attempts().unwrap(), expected_attempts);
    assert_eq!(target.list_sessions().unwrap(), expected_sessions);

    // Re-exporting the imported database yields byte-identical JSONL.
    let mut reexported = Vec::new();
    let reexported_count = target.export_journal(&mut reexported).unwrap();
    assert_eq!(reexported_count, exported_count);
    assert_eq!(reexported, exported);
}

#[test]
fn empty_journal_export_and_import_returns_zero() {
    let source = Dispatch::open_in_memory().unwrap();
    let mut exported = Vec::new();
    assert_eq!(source.export_journal(&mut exported).unwrap(), 0);
    assert!(exported.is_empty());

    let mut target = Dispatch::open_in_memory().unwrap();
    let mut reader = Cursor::new(b"\n   \n".as_slice());
    assert_eq!(target.import_journal(&mut reader).unwrap(), 0);
    assert_eq!(target.head().unwrap(), None);
    assert!(
        target
            .list_events(&EventFilter::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn tampered_payload_or_entry_hash_is_rejected_atomically() {
    let mut source = Dispatch::open_in_memory().unwrap();
    source
        .append_trusted_event(make_event("evt_1", "ansi.note", 10))
        .unwrap();
    source
        .append_trusted_event(make_event("evt_2", "ansi.note", 20))
        .unwrap();
    source
        .append_trusted_event(make_event("evt_3", "ansi.note", 30))
        .unwrap();

    let mut exported = Vec::new();
    assert_eq!(source.export_journal(&mut exported).unwrap(), 3);
    let mut records: Vec<JournalExportRecord> = String::from_utf8(exported)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    // Case 1: tampered payload on entry 2 -> PayloadAddressMismatch, DB stays empty.
    {
        let mut tampered = records.clone();
        tampered[1]
            .payload
            .insert("tampered".to_owned(), json!("yes"));
        let jsonl = serialize_records(&tampered);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Verification(ref report)
                if matches!(report.kind, VerificationErrorKind::PayloadAddressMismatch { .. })
        ));
        assert_eq!(target.head().unwrap(), None);
        assert!(
            target
                .list_events(&EventFilter::default())
                .unwrap()
                .is_empty()
        );
    }

    // Case 2: tampered entry_address on entry 2 -> EntryAddressMismatch, DB stays empty.
    {
        let mut tampered = records.clone();
        tampered[1].entry_address = ansi_substrate::hash_bytes(b"forged-entry");
        let jsonl = serialize_records(&tampered);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Verification(ref report)
                if matches!(report.kind, VerificationErrorKind::EntryAddressMismatch { .. })
        ));
        assert_eq!(target.head().unwrap(), None);
        assert!(
            target
                .list_events(&EventFilter::default())
                .unwrap()
                .is_empty()
        );
    }

    // Case 3: tampered previous_address on entry 2 -> PreviousAddressMismatch, DB stays empty.
    {
        let mut tampered = records.clone();
        tampered[1].previous_address = Some(ansi_substrate::hash_bytes(b"wrong-prev"));
        let jsonl = serialize_records(&tampered);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Verification(ref report)
                if matches!(report.kind, VerificationErrorKind::PreviousAddressMismatch { .. })
        ));
        assert_eq!(target.head().unwrap(), None);
        assert!(
            target
                .list_events(&EventFilter::default())
                .unwrap()
                .is_empty()
        );
    }

    // Case 4: unsupported format version on entry 2 -> rejected, DB stays empty.
    {
        records[1].format = "journal-v99".to_owned();
        let jsonl = serialize_records(&records);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(err, DispatchError::Transport { .. }));
        assert_eq!(target.head().unwrap(), None);
        assert!(
            target
                .list_events(&EventFilter::default())
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn export_rejects_tampered_database() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("tampered.sqlite");
    {
        let mut store = Dispatch::open(&db_path).unwrap();
        store
            .append_trusted_event(make_event("evt_1", "ansi.note", 10))
            .unwrap();
        store
            .append_trusted_event(make_event("evt_2", "ansi.note", 20))
            .unwrap();
    }

    // Corrupt payload_bytes directly in SQLite.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE journal_entries SET payload_bytes = ?1 WHERE cursor = 2",
        [br#"{"tampered":true}"#.as_slice()],
    )
    .unwrap();
    drop(conn);

    let store = Dispatch::open_read_only(&db_path).unwrap();
    let mut output = Vec::new();
    let err = store.export_journal(&mut output).unwrap_err();
    assert!(matches!(
        err,
        DispatchError::Verification(ref report)
            if matches!(report.kind, VerificationErrorKind::PayloadAddressMismatch { .. })
    ));
    assert!(output.is_empty());
}

#[test]
fn importing_into_non_empty_database_is_refused() {
    let mut source = Dispatch::open_in_memory().unwrap();
    source
        .append_trusted_event(make_event("evt_source_1", "ansi.note", 10))
        .unwrap();
    let mut exported = Vec::new();
    assert_eq!(source.export_journal(&mut exported).unwrap(), 1);

    let mut target = Dispatch::open_in_memory().unwrap();
    target
        .append_trusted_event(make_event("evt_existing_1", "ansi.note", 99))
        .unwrap();
    let original_head = target.head().unwrap();
    let original_events = target.list_events(&EventFilter::default()).unwrap();

    let err = target
        .import_journal(&mut Cursor::new(&exported))
        .unwrap_err();
    assert!(matches!(err, DispatchError::Transport { .. }));
    assert_eq!(target.head().unwrap(), original_head);
    assert_eq!(
        target.list_events(&EventFilter::default()).unwrap(),
        original_events
    );
}

#[test]
fn out_of_order_and_gapped_cursors_are_rejected() {
    let mut source = Dispatch::open_in_memory().unwrap();
    source
        .append_trusted_event(make_event("evt_1", "ansi.note", 10))
        .unwrap();
    source
        .append_trusted_event(make_event("evt_2", "ansi.note", 20))
        .unwrap();
    source
        .append_trusted_event(make_event("evt_3", "ansi.note", 30))
        .unwrap();

    let mut exported = Vec::new();
    assert_eq!(source.export_journal(&mut exported).unwrap(), 3);
    let records: Vec<JournalExportRecord> = String::from_utf8(exported)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    // Case 1: out-of-order (swap entries 2 and 3).
    {
        let mut swapped = records.clone();
        swapped.swap(1, 2);
        let jsonl = serialize_records(&swapped);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Verification(ref report)
                if matches!(report.kind, VerificationErrorKind::CursorOrder { .. })
        ));
        assert_eq!(target.head().unwrap(), None);
    }

    // Case 2: gapped cursor (drop entry 2 so cursors jump 1 -> 3).
    {
        let gapped = vec![records[0].clone(), records[2].clone()];
        let jsonl = serialize_records(&gapped);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Verification(ref report)
                if matches!(report.kind, VerificationErrorKind::CursorOrder { .. })
        ));
        assert_eq!(target.head().unwrap(), None);
    }

    // Case 3: first entry starts at cursor 2 instead of 1.
    {
        let shifted = vec![records[1].clone()];
        let jsonl = serialize_records(&shifted);
        let mut target = Dispatch::open_in_memory().unwrap();
        let err = target
            .import_journal(&mut Cursor::new(jsonl.as_bytes()))
            .unwrap_err();
        assert!(matches!(
            err,
            DispatchError::Verification(ref report)
                if matches!(report.kind, VerificationErrorKind::CursorOrder { .. })
        ));
        assert_eq!(target.head().unwrap(), None);
    }
}

fn serialize_records(records: &[JournalExportRecord]) -> String {
    let mut output = String::new();
    for record in records {
        output.push_str(&serde_json::to_string(record).unwrap());
        output.push('\n');
    }
    output
}
