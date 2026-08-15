use harness::actions::{Action, ActionKind, Edit, Finish, FinishStatus, Read, RunTests, Search};
use harness::types::{FileId, FileRef, Revision, TestId, TestRef};

#[test]
fn action_serialization_preserves_the_typed_tool_algebra() {
    let action = Action::Edit(Edit {
        file: FileRef::new(FileId::new(7)),
        base_revision: Revision::new("rev_42"),
        search: "retry(3)".to_owned(),
        replacement: "retry(4)".to_owned(),
    });

    let serialized = serde_json::to_value(action).expect("action should serialize");

    assert_eq!(
        serialized,
        serde_json::json!({
            "tool": "edit",
            "arguments": {
                "file": "file_7",
                "base_revision": "rev_42",
                "search": "retry(3)",
                "replacement": "retry(4)"
            }
        })
    );
}

#[test]
fn action_deserialization_restores_category_specific_references() {
    let serialized = serde_json::json!({
        "tool": "run_tests",
        "arguments": {"tests": ["test_3", "test_9"]}
    });

    let action: Action = serde_json::from_value(serialized).expect("action should deserialize");

    assert_eq!(
        action,
        Action::RunTests(RunTests {
            tests: vec![TestRef::new(TestId::new(3)), TestRef::new(TestId::new(9)),],
        })
    );
}

#[test]
fn file_references_reject_test_reference_tokens() {
    let serialized = serde_json::json!({
        "tool": "read",
        "arguments": {"file": "test_3"}
    });

    let error = serde_json::from_value::<Action>(serialized)
        .expect_err("a test token must not deserialize as a file reference");

    assert!(error.to_string().contains("file_"));
}

#[test]
fn finish_is_an_explicit_typed_action() {
    let action = Action::Finish(Finish {
        status: FinishStatus::NoChangeRequired,
        summary: "The existing behavior is correct.".to_owned(),
    });

    let serialized = serde_json::to_value(action).expect("finish should serialize");

    assert_eq!(serialized["tool"], "finish");
    assert_eq!(serialized["arguments"]["status"], "no_change_required");
}

#[test]
fn read_and_edit_use_the_same_static_file_reference_type() {
    let file = FileRef::new(FileId::new(23));
    let read = Read { file };
    let edit = Edit {
        file,
        base_revision: Revision::new("rev_1"),
        search: "old".to_owned(),
        replacement: "new".to_owned(),
    };

    assert_eq!(read.file, edit.file);
}

#[test]
fn every_action_variant_reports_its_canonical_action_kind() {
    let file = FileRef::new(FileId::new(7));
    let test = TestRef::new(TestId::new(3));
    let cases = [
        (Action::Read(Read::new(file)), ActionKind::Read),
        (Action::Search(Search::new("retry")), ActionKind::Search),
        (
            Action::Edit(Edit::new(file, Revision::new("rev_42"), "false", "true")),
            ActionKind::Edit,
        ),
        (
            Action::RunTests(RunTests::new(vec![test])),
            ActionKind::RunTests,
        ),
        (
            Action::Finish(Finish::new(FinishStatus::Fixed, "Retry is fixed.")),
            ActionKind::Finish,
        ),
    ];

    for (action, expected) in cases {
        assert_eq!(action.kind(), expected);
    }
}
