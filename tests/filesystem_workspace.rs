use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use harness::actions::Edit;
use harness::observations::{EditRejectionReason, ObservedFile, WorkspaceObserved};
use harness::types::{FileId, FileRef, RelativePath, Revision, WorkspaceRevision};
use harness::workspace::{EditExecutionResult, FilesystemWorkspace, Workspace, WorkspaceError};
use tempfile::TempDir;

fn create_workspace(root: &Path, editable_paths: &[&str]) -> FilesystemWorkspace {
    let mut editable = Vec::new();
    for path in editable_paths {
        editable.push(RelativePath::new(*path));
    }
    FilesystemWorkspace::new(root, editable).expect("the temporary workspace should be valid")
}

fn files_by_path(observation: &WorkspaceObserved) -> BTreeMap<&str, &ObservedFile> {
    let mut files = BTreeMap::new();
    for observed in &observation.files {
        files.insert(observed.file.path.as_str(), observed);
    }
    files
}

fn file_ref(observation: &WorkspaceObserved, path: &str) -> FileRef {
    let files = files_by_path(observation);
    let Some(observed) = files.get(path) else {
        panic!("expected {path} in the ambient inventory");
    };
    observed.file.reference()
}

fn content_revision(content: &[u8]) -> Revision {
    Revision::new(format!("blake3:{}", blake3::hash(content).to_hex()))
}

fn aggregate_revision(observation: &WorkspaceObserved) -> WorkspaceRevision {
    let mut entries = Vec::new();
    for observed in &observation.files {
        entries.push((observed.file.path.as_str(), &observed.revision));
    }
    entries.sort_by(|left, right| left.0.cmp(right.0));

    let mut hasher = blake3::Hasher::new();
    for (path, revision) in entries {
        let path = path.as_bytes();
        hasher.update(&(path.len() as u64).to_be_bytes());
        hasher.update(path);
        hasher.update(revision.as_str().as_bytes());
    }
    WorkspaceRevision::new(format!("blake3:{}", hasher.finalize().to_hex()))
}

#[test]
fn ambient_observation_recursively_inventories_only_utf8_regular_files() {
    let root = TempDir::new().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/retry.rs"), b"pub fn retry() {}\n").unwrap();
    fs::write(root.path().join("README.md"), b"# Harness\n").unwrap();
    fs::write(root.path().join("binary.dat"), b"\xff\xfe").unwrap();
    for name in [".git", ".venv", ".pytest_cache", "__pycache__"] {
        let directory = root.path().join(name);
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("ignored.txt"), b"ignored\n").unwrap();
    }

    let mut workspace = create_workspace(root.path(), &[]);
    let observation = workspace.observe().unwrap();
    let repeated = workspace.observe().unwrap();
    let files = files_by_path(&observation);
    let mut paths = Vec::new();
    for path in files.keys() {
        paths.push(*path);
    }

    assert_eq!(paths, vec!["README.md", "src/retry.rs"]);
    assert_eq!(
        files["src/retry.rs"].revision,
        content_revision(b"pub fn retry() {}\n")
    );
    assert_eq!(
        observation.workspace_revision,
        aggregate_revision(&observation)
    );
    assert!(
        observation
            .workspace_revision
            .as_str()
            .starts_with("blake3:")
    );
    assert_eq!(repeated.workspace_revision, observation.workspace_revision);
    assert_eq!(repeated.files, observation.files);
    assert!(observation.editable_files.is_empty());
    assert!(observation.tests.is_empty());
}

#[test]
fn file_ids_remain_stable_across_refresh_deletion_and_recreation() {
    let root = TempDir::new().unwrap();
    let source = root.path().join("src.rs");
    fs::write(&source, b"pub fn source() {}\n").unwrap();
    let mut workspace = create_workspace(root.path(), &[]);

    let first = workspace.observe().unwrap();
    let source_ref = file_ref(&first, "src.rs");
    fs::write(root.path().join("aaa.rs"), b"pub fn added() {}\n").unwrap();
    let with_added_file = workspace.observe().unwrap();
    fs::remove_file(&source).unwrap();
    let without_source = workspace.observe().unwrap();
    fs::write(&source, b"pub fn recreated() {}\n").unwrap();
    let recreated = workspace.observe().unwrap();

    assert_eq!(file_ref(&with_added_file, "src.rs"), source_ref);
    assert!(!files_by_path(&without_source).contains_key("src.rs"));
    assert_eq!(file_ref(&recreated, "src.rs"), source_ref);
    assert_ne!(file_ref(&with_added_file, "aaa.rs"), source_ref);
}

#[test]
fn read_and_search_lazily_return_exact_revisioned_content() {
    let root = TempDir::new().unwrap();
    let content = "fn retry() {\n    retry();\n}\n";
    fs::write(root.path().join("retry.rs"), content).unwrap();
    let mut workspace = create_workspace(root.path(), &[]);
    let observation = workspace.observe().unwrap();
    let file = file_ref(&observation, "retry.rs");
    let expected_revision = content_revision(content.as_bytes());

    let read = workspace.read(file).unwrap();
    let search = workspace.search("retry").unwrap();

    assert_eq!(read.snapshot.file, file);
    assert_eq!(read.snapshot.revision, expected_revision);
    assert_eq!(read.snapshot.content, content);
    assert_eq!(search.query, "retry");
    assert_eq!(search.matches.len(), 2);
    for found in search.matches {
        assert_eq!(found.file, file);
        assert_eq!(found.revision, expected_revision);
    }
}

#[test]
fn edit_allow_list_is_ambient_and_enforced_at_execution() {
    let root = TempDir::new().unwrap();
    fs::write(
        root.path().join("editable.rs"),
        b"const RETRY: bool = false;\n",
    )
    .unwrap();
    fs::write(
        root.path().join("locked.rs"),
        b"const RETRY: bool = false;\n",
    )
    .unwrap();
    let mut workspace = create_workspace(root.path(), &["editable.rs"]);
    let observation = workspace.observe().unwrap();
    let editable = file_ref(&observation, "editable.rs");
    let locked = file_ref(&observation, "locked.rs");
    let editable_revision = workspace.current_revision(editable).unwrap().unwrap();
    let locked_revision = workspace.current_revision(locked).unwrap().unwrap();

    assert_eq!(observation.editable_files, vec![editable]);

    let rejected = workspace
        .apply_edit(Edit::new(locked, locked_revision, "false", "true"))
        .unwrap();
    match rejected {
        EditExecutionResult::Applied(result) => {
            panic!(
                "locked file unexpectedly changed to {}",
                result.new_revision
            );
        }
        EditExecutionResult::Rejected(result) => {
            assert_eq!(result.reason, EditRejectionReason::NotEditable);
        }
        EditExecutionResult::Stale(result) => {
            panic!(
                "locked file was rejected as stale at {}",
                result.workspace_revision
            );
        }
    }

    let applied = workspace
        .apply_edit(Edit::new(
            editable,
            editable_revision.clone(),
            "false",
            "true",
        ))
        .unwrap();
    match applied {
        EditExecutionResult::Applied(result) => {
            assert_eq!(result.previous_revision, editable_revision);
            assert_eq!(
                result.new_revision,
                content_revision(b"const RETRY: bool = true;\n")
            );
        }
        EditExecutionResult::Rejected(result) => {
            panic!("editable file was rejected: {:?}", result.reason);
        }
        EditExecutionResult::Stale(result) => {
            panic!("editable file was stale at {}", result.workspace_revision);
        }
    }
    assert_eq!(
        fs::read_to_string(root.path().join("editable.rs")).unwrap(),
        "const RETRY: bool = true;\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("locked.rs")).unwrap(),
        "const RETRY: bool = false;\n"
    );
}

#[test]
fn editable_filesystem_mode_tracks_every_current_ordinary_file() {
    let root = TempDir::new().unwrap();
    fs::write(
        root.path().join("first.rs"),
        b"const FIRST: bool = false;\n",
    )
    .unwrap();
    let mut workspace = FilesystemWorkspace::new_editable(root.path())
        .expect("the temporary workspace should be valid");

    let first_observation = workspace.observe().unwrap();
    let first = file_ref(&first_observation, "first.rs");
    assert_eq!(first_observation.editable_files, vec![first]);

    fs::write(
        root.path().join("second.rs"),
        b"const SECOND: bool = false;\n",
    )
    .unwrap();
    let second_observation = workspace.observe().unwrap();
    let second = file_ref(&second_observation, "second.rs");
    assert_eq!(second_observation.editable_files, vec![first, second]);

    let revision = workspace.current_revision(second).unwrap().unwrap();
    let result = workspace
        .apply_edit(Edit::new(second, revision, "false", "true"))
        .unwrap();
    let EditExecutionResult::Applied(result) = result else {
        panic!("an observed ordinary file should be editable in CLI mode")
    };
    assert_eq!(
        result.new_revision,
        content_revision(b"const SECOND: bool = true;\n")
    );
}

#[test]
fn unknown_file_references_and_noncanonical_paths_are_rejected() {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("known.rs"), b"pub fn known() {}\n").unwrap();
    let mut workspace = create_workspace(root.path(), &[]);
    workspace.observe().unwrap();
    let unknown = FileRef::new(FileId::new(u64::MAX));

    assert_eq!(
        workspace.current_revision(unknown),
        Err(WorkspaceError::UnknownFile(unknown))
    );

    for path in [
        ".",
        "./known.rs",
        "src/./known.rs",
        "src/",
        "../known.rs",
        "/tmp/known.rs",
        "src//known.rs",
        "src\\known.rs",
    ] {
        let result = FilesystemWorkspace::new(root.path(), vec![RelativePath::new(path)]);
        assert!(result.is_err(), "accepted unsafe path {path}");
    }
}

#[test]
fn missing_workspace_root_has_a_typed_invalid_root_error() {
    let root = TempDir::new().unwrap();
    let missing = root.path().join("missing");

    let result = FilesystemWorkspace::new(&missing, Vec::new());

    assert_eq!(
        result.expect_err("a missing root must not create a workspace"),
        WorkspaceError::InvalidRoot(missing.display().to_string())
    );
}

#[test]
fn external_mutation_invalidates_a_previously_read_edit_revision() {
    let root = TempDir::new().unwrap();
    let source = root.path().join("retry.rs");
    fs::write(&source, b"const RETRY: bool = false;\n").unwrap();
    let mut workspace = create_workspace(root.path(), &["retry.rs"]);
    let observation = workspace.observe().unwrap();
    let file = file_ref(&observation, "retry.rs");
    let snapshot = workspace.read(file).unwrap().snapshot;

    fs::write(&source, b"const RETRY: bool = external();\n").unwrap();

    let current = workspace.current_revision(file).unwrap().unwrap();
    assert_ne!(current, snapshot.revision);
    let result = workspace
        .apply_edit(Edit::new(file, snapshot.revision.clone(), "false", "true"))
        .unwrap();
    match result {
        EditExecutionResult::Applied(result) => {
            panic!("stale edit unexpectedly created {}", result.new_revision);
        }
        EditExecutionResult::Rejected(result) => {
            panic!("stale edit was semantically rejected: {:?}", result.reason);
        }
        EditExecutionResult::Stale(result) => {
            assert_eq!(result.expected_revision, snapshot.revision);
            assert_eq!(result.actual_revision, Some(current));
        }
    }
    assert_eq!(
        fs::read_to_string(source).unwrap(),
        "const RETRY: bool = external();\n"
    );
}

#[cfg(unix)]
#[test]
fn symlink_substitution_cannot_escape_the_workspace() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let source = root.path().join("retry.rs");
    let secret = outside.path().join("secret.rs");
    fs::write(&source, b"const RETRY: bool = false;\n").unwrap();
    fs::write(&secret, b"const SECRET: bool = true;\n").unwrap();
    let mut workspace = create_workspace(root.path(), &["retry.rs"]);
    let observation = workspace.observe().unwrap();
    let file = file_ref(&observation, "retry.rs");
    let revision = workspace.current_revision(file).unwrap().unwrap();

    fs::remove_file(&source).unwrap();
    symlink(&secret, &source).unwrap();

    assert!(workspace.read(file).is_err());
    let result = workspace
        .apply_edit(Edit::new(file, revision, "true", "false"))
        .unwrap();
    match result {
        EditExecutionResult::Applied(result) => {
            panic!("symlink edit unexpectedly created {}", result.new_revision);
        }
        EditExecutionResult::Rejected(result) => {
            panic!(
                "symlink edit was semantically rejected: {:?}",
                result.reason
            );
        }
        EditExecutionResult::Stale(result) => {
            assert_eq!(result.actual_revision, None);
        }
    }
    assert_eq!(
        fs::read_to_string(secret).unwrap(),
        "const SECRET: bool = true;\n"
    );
}

#[cfg(unix)]
#[test]
fn ambient_inventory_does_not_follow_symlinked_directories() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    fs::write(
        outside.path().join("secret.rs"),
        b"const SECRET: bool = true;\n",
    )
    .unwrap();
    symlink(outside.path(), root.path().join("escape")).unwrap();
    fs::write(root.path().join("local.rs"), b"pub fn local() {}\n").unwrap();
    let mut workspace = create_workspace(root.path(), &[]);

    let observation = workspace.observe().unwrap();
    let files = files_by_path(&observation);
    let mut paths = Vec::new();
    for path in files.keys() {
        paths.push(*path);
    }

    assert_eq!(paths, vec!["local.rs"]);
}
