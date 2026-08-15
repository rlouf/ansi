use harness::actions::{Action, Read};
use harness::context::project_context;
use harness::contract::build_action_contract;
use harness::knowledge::{KnowledgeState, reduce_knowledge};
use harness::observations::{ObservedFile, ReadResult, WorkspaceObserved};
use harness::types::{
    FileId, FileRef, FileSnapshot, KnownFile, KnownTest, RelativePath, Revision, TestId, TestRef,
    WorkspaceId, WorkspaceRevision,
};

fn known_file(id: u64, path: &str) -> KnownFile {
    KnownFile::new(FileRef::new(FileId::new(id)), RelativePath::new(path))
}

#[test]
fn context_is_lossy_while_contract_retains_complete_file_domain() {
    let mut observed_files = Vec::new();
    let mut source_references = Vec::new();
    let mut tests = Vec::new();

    for index in 0..20 {
        let file = known_file(index, &format!("src/module_{index}.rs"));
        source_references.push(file.reference());
        observed_files.push(ObservedFile::new(file, Revision::new("1")));
    }

    let manifest = known_file(20, "Cargo.toml");
    observed_files.push(ObservedFile::new(manifest.clone(), Revision::new("1")));
    for index in 0..12 {
        tests.push(KnownTest::new(
            TestRef::new(TestId::new(index)),
            format!("tests/generated.rs::case_{index}"),
        ));
    }

    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed_files,
            source_references.clone(),
            tests,
        ),
    );

    let context = project_context("Fix retry behavior", &state);
    let contract = build_action_contract(&state);
    let rendered = context.render();

    assert_eq!(context.task(), "Fix retry behavior");
    assert_eq!(
        context.workspace_revision(),
        Some(&WorkspaceRevision::new("workspace-revision-1"))
    );
    assert!(rendered.contains("src/"));
    assert!(rendered.contains("Cargo.toml"));

    for index in 0..20 {
        assert!(!rendered.contains(&format!("src/module_{index}.rs")));
    }

    assert_eq!(contract.readable_files().len(), 21);
    assert_eq!(contract.readable_file_labels.len(), 21);
    assert_eq!(contract.runnable_test_labels.len(), 12);
    assert!(contract.readable_files().contains(&manifest.reference()));
    assert_eq!(
        contract.readable_file_labels.get(&manifest.reference()),
        Some(&manifest.path)
    );

    for file in source_references {
        assert!(contract.readable_files().contains(&file));
    }
    for index in 0..12 {
        assert!(!rendered.contains(&format!("tests/generated.rs::case_{index}")));
    }
}

#[test]
fn model_visible_text_does_not_mint_an_authoritative_file_reference() {
    let inspected = known_file(1, "src/retry.rs");
    let inspected_reference = inspected.reference();
    let revision = Revision::new("1");
    let state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            vec![ObservedFile::new(inspected, revision.clone())],
            vec![inspected_reference],
            Vec::new(),
        ),
    );
    let state = reduce_knowledge(
        state,
        ReadResult::new(FileSnapshot::new(
            inspected_reference,
            revision,
            "// src/unknown.rs is mentioned here\n",
        )),
    );

    let context = project_context("Inspect src/unknown.rs", &state);
    let contract = build_action_contract(&state);
    let unknown = FileRef::new(FileId::new(999));

    assert!(context.render().contains("src/retry.rs"));
    assert!(context.render().contains("src/unknown.rs"));
    assert!(!contract.readable_files().contains(&unknown));
    assert!(!contract.allows(&Action::Read(Read::new(unknown))));
}

#[test]
fn flat_repository_and_inspected_history_are_bounded_in_context() {
    let mut observed_files = Vec::new();
    let mut references = Vec::new();
    for index in 0..20 {
        let file = known_file(index, &format!("file_{index:02}.rs"));
        references.push(file.reference());
        observed_files.push(ObservedFile::new(file, Revision::new("1")));
    }
    let mut state = reduce_knowledge(
        KnowledgeState::default(),
        WorkspaceObserved::new(
            WorkspaceId::new("workspace-1"),
            "/workspace",
            WorkspaceRevision::new("workspace-revision-1"),
            observed_files,
            references.clone(),
            Vec::new(),
        ),
    );
    for file in references {
        state = reduce_knowledge(
            state,
            ReadResult::new(FileSnapshot::new(file, Revision::new("1"), "content")),
        );
    }

    let rendered = project_context("Inspect the flat repository", &state).render();

    assert!(rendered.contains("... 12 more workspace entries"));
    assert!(rendered.contains("... 10 more inspected files"));
    assert!(rendered.contains("file_00.rs"));
    assert!(!rendered.contains("file_19.rs"));
}
