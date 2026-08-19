use std::fs;
use std::time::{Duration, Instant};

use harness::coding_tools::{
    CODING_TOOL_NAMES, FilesystemCodingTools, PI_CODING_TOOL_NAMES, ToolErrorCode, ToolExecution,
};
use harness::conversation::ToolCall;
use harness::knowledge::KnowledgeState;
use harness::model_profile::{claude, pi};
use harness::observation::Observation;
use harness::presentation::{StructuredTool, ToolPresentation};
use harness::tool::ToolExecutor;
use harness::world::World;
use serde_json::{Value, json};
use tempfile::TempDir;

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall::new(
        format!("call_{name}"),
        name,
        serde_json::to_string(&arguments).unwrap(),
    )
}

fn execute(tools: &mut FilesystemCodingTools, name: &str, arguments: Value) -> ToolExecution {
    execute_observed(tools, name, arguments).0
}

fn execute_observed(
    tools: &mut FilesystemCodingTools,
    name: &str,
    arguments: Value,
) -> (ToolExecution, Vec<Observation>) {
    let presentation: StructuredTool = match name {
        "read" => pi::read(),
        "bash" => pi::bash(),
        "edit" => pi::edit(),
        "write" => pi::write(),
        "Read" => claude::read(),
        "Write" => claude::write(),
        "Edit" => claude::edit(),
        "Glob" => claude::glob(),
        "Grep" => claude::grep(),
        "Bash" => claude::bash(),
        _ => {
            return (
                ToolExecution::error(ToolErrorCode::UnknownTool, "unexposed test tool"),
                Vec::new(),
            );
        }
    };
    let invocation = presentation
        .decode_call(&call(name, arguments))
        .unwrap()
        .unwrap();
    let result = ToolExecutor::execute(tools, invocation);
    let (outcome, observations) = result.into_parts();
    (presentation.encode_result(outcome), observations)
}

#[test]
fn builtins_emit_typed_observations_separate_from_rendered_results() {
    let workspace = TempDir::new().unwrap();
    std::fs::write(workspace.path().join("input.txt"), "alpha\n").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();
    let mut knowledge = KnowledgeState::new();

    let ambient = vec![Observation::WorkspaceObserved(
        World::observe(&mut tools).unwrap(),
    )];
    assert!(matches!(
        ambient.as_slice(),
        [Observation::WorkspaceObserved(_)]
    ));
    for observation in &ambient {
        knowledge.apply(observation);
    }

    let (read, observations) =
        execute_observed(&mut tools, "Read", json!({"file_path": "input.txt"}));
    assert!(!read.is_error());
    assert!(matches!(
        observations.as_slice(),
        [Observation::FileRead(_)]
    ));
    for observation in &observations {
        knowledge.apply(observation);
    }

    let (edit, observations) = execute_observed(
        &mut tools,
        "Edit",
        json!({
            "file_path": "input.txt",
            "old_string": "alpha",
            "new_string": "beta"
        }),
    );
    assert!(!edit.is_error());
    assert!(matches!(
        observations.as_slice(),
        [
            Observation::EditApplied(_),
            Observation::WorkspaceObserved(_)
        ]
    ));
    for observation in &observations {
        knowledge.apply(observation);
    }

    let (search, observations) = execute_observed(
        &mut tools,
        "Grep",
        json!({"pattern": "beta", "output_mode": "content"}),
    );
    assert!(!search.is_error());
    assert!(matches!(
        observations.as_slice(),
        [Observation::SearchCompleted(_)]
    ));
    for observation in &observations {
        knowledge.apply(observation);
    }

    let (glob, observations) = execute_observed(&mut tools, "Glob", json!({"pattern": "*.txt"}));
    assert!(!glob.is_error());
    assert!(matches!(
        observations.as_slice(),
        [Observation::FilesFound(_)]
    ));
    for observation in &observations {
        knowledge.apply(observation);
    }

    let (write, observations) = execute_observed(
        &mut tools,
        "Write",
        json!({"file_path": "new.txt", "content": "new\n"}),
    );
    assert!(!write.is_error());
    assert!(matches!(
        observations.as_slice(),
        [
            Observation::FileWritten(_),
            Observation::WorkspaceObserved(_)
        ]
    ));
    for observation in &observations {
        knowledge.apply(observation);
    }

    let (bash, observations) = execute_observed(
        &mut tools,
        "Bash",
        json!({"command": "printf shell > shell.txt"}),
    );
    assert!(!bash.is_error());
    assert!(matches!(
        observations.as_slice(),
        [
            Observation::CommandFinished(_),
            Observation::WorkspaceObserved(_)
        ]
    ));
    for observation in &observations {
        knowledge.apply(observation);
    }
    assert_eq!(knowledge.searches().len(), 1);
    assert_eq!(knowledge.file_queries().len(), 1);
    assert_eq!(knowledge.commands().len(), 1);
    let new_file = knowledge
        .files()
        .values()
        .find(|file| file.path() == std::path::Path::new("new.txt"))
        .unwrap()
        .reference();
    assert_eq!(
        knowledge.fresh_snapshot(new_file).unwrap().contents(),
        "new\n"
    );
}

#[test]
fn provider_surface_contains_exactly_the_six_claude_style_tools() {
    let definitions = FilesystemCodingTools::definitions();
    let names = definitions
        .iter()
        .map(|definition| definition.name())
        .collect::<Vec<_>>();

    assert_eq!(names, CODING_TOOL_NAMES);
    for definition in &definitions {
        assert_eq!(definition.parameters()["type"], "object");
        assert_eq!(definition.parameters()["additionalProperties"], false);
    }
    let edit = definitions
        .iter()
        .find(|definition| definition.name() == "Edit")
        .unwrap();
    assert!(
        edit.parameters()["properties"]
            .get("base_revision")
            .is_none()
    );
    let bash = definitions
        .iter()
        .find(|definition| definition.name() == "Bash")
        .unwrap();
    assert!(
        bash.parameters()["properties"]
            .get("dangerouslyDisableSandbox")
            .is_none()
    );
}

#[test]
fn pi_surface_contains_four_lowercase_tools_with_pi_arguments() {
    let definitions = FilesystemCodingTools::pi_definitions();
    let names = definitions
        .iter()
        .map(|definition| definition.name())
        .collect::<Vec<_>>();

    assert_eq!(names, PI_CODING_TOOL_NAMES);
    let read = definitions
        .iter()
        .find(|definition| definition.name() == "read")
        .unwrap();
    assert!(read.parameters()["properties"].get("path").is_some());
    assert!(read.parameters()["properties"].get("file_path").is_none());
    let edit = definitions
        .iter()
        .find(|definition| definition.name() == "edit")
        .unwrap();
    assert_eq!(edit.parameters()["properties"]["edits"]["type"], "array");
}

#[test]
fn pi_tools_execute_lowercase_calls_and_batched_exact_edits() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("values.txt");
    fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();

    let read = execute(&mut tools, "read", json!({"path": "values.txt"}));
    assert!(!read.is_error(), "{}", read.content());
    let edit = execute(
        &mut tools,
        "edit",
        json!({
            "path": "values.txt",
            "edits": [
                {"oldText": "alpha", "newText": "ALPHA"},
                {"oldText": "gamma", "newText": "GAMMA"}
            ]
        }),
    );
    assert!(!edit.is_error(), "{}", edit.content());
    assert_eq!(fs::read_to_string(&path).unwrap(), "ALPHA\nbeta\nGAMMA\n");

    let write = execute(
        &mut tools,
        "write",
        json!({"path": "new.txt", "content": "created\n"}),
    );
    assert!(!write.is_error(), "{}", write.content());
    assert_eq!(
        fs::read_to_string(workspace.path().join("new.txt")).unwrap(),
        "created\n"
    );
}

#[test]
fn pi_bash_timeout_is_measured_in_seconds() {
    let workspace = TempDir::new().unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();
    let started = Instant::now();

    let timeout = execute(
        &mut tools,
        "bash",
        json!({"command": "sleep 5", "timeout": 0.05}),
    );

    assert_eq!(timeout.error_code(), Some(ToolErrorCode::Timeout));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn read_is_ranged_and_authorizes_atomic_edit_and_overwrite() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("notes.txt");
    fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();

    let before_read = execute(
        &mut tools,
        "Edit",
        json!({"file_path": "notes.txt", "old_string": "beta", "new_string": "BETA"}),
    );
    assert_eq!(
        before_read.error_code(),
        Some(ToolErrorCode::MustReadBeforeEdit)
    );

    let read = execute(
        &mut tools,
        "Read",
        json!({"file_path": path, "offset": 2, "limit": 1}),
    );
    assert!(!read.is_error());
    assert!(read.content().contains("2\tbeta"));
    assert!(read.content().contains("Continue with offset=3"));

    let edit = execute(
        &mut tools,
        "Edit",
        json!({"file_path": "notes.txt", "old_string": "beta", "new_string": "BETA"}),
    );
    assert!(!edit.is_error(), "{}", edit.content());
    assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\nBETA\ngamma\n");

    let overwrite = execute(
        &mut tools,
        "Write",
        json!({"file_path": "notes.txt", "content": "replacement\n"}),
    );
    assert!(!overwrite.is_error(), "{}", overwrite.content());
    assert_eq!(fs::read_to_string(path).unwrap(), "replacement\n");
}

#[test]
fn write_creates_parents_but_existing_files_require_a_current_read() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("existing.txt"), "old").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();

    let refused = execute(
        &mut tools,
        "Write",
        json!({"file_path": "existing.txt", "content": "new"}),
    );
    assert_eq!(
        refused.error_code(),
        Some(ToolErrorCode::MustReadBeforeWrite)
    );
    assert_eq!(
        fs::read_to_string(workspace.path().join("existing.txt")).unwrap(),
        "old"
    );

    let created = execute(
        &mut tools,
        "Write",
        json!({"file_path": "nested/deep/new.txt", "content": "hello"}),
    );
    assert!(!created.is_error(), "{}", created.content());
    assert_eq!(
        fs::read_to_string(workspace.path().join("nested/deep/new.txt")).unwrap(),
        "hello"
    );
}

#[test]
fn mutations_reject_stale_reads_and_ambiguous_targets() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("values.txt");
    fs::write(&path, "same\nsame\n").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();
    assert!(!execute(&mut tools, "Read", json!({"file_path": "values.txt"})).is_error());

    let ambiguous = execute(
        &mut tools,
        "Edit",
        json!({"file_path": "values.txt", "old_string": "same", "new_string": "other"}),
    );
    assert_eq!(
        ambiguous.error_code(),
        Some(ToolErrorCode::AmbiguousEditTarget)
    );

    let all = execute(
        &mut tools,
        "Edit",
        json!({"file_path": "values.txt", "old_string": "same", "new_string": "other", "replace_all": true}),
    );
    assert!(!all.is_error(), "{}", all.content());
    assert_eq!(fs::read_to_string(&path).unwrap(), "other\nother\n");

    fs::write(&path, "external change\n").unwrap();
    let stale = execute(
        &mut tools,
        "Write",
        json!({"file_path": "values.txt", "content": "model change\n"}),
    );
    assert_eq!(stale.error_code(), Some(ToolErrorCode::StaleRevision));
    assert_eq!(fs::read_to_string(path).unwrap(), "external change\n");
}

#[cfg(unix)]
#[test]
fn atomic_edit_breaks_hard_links_instead_of_modifying_external_content() {
    let container = TempDir::new().unwrap();
    let workspace = container.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let outside = container.path().join("outside.txt");
    fs::write(&outside, "shared\n").unwrap();
    fs::hard_link(&outside, workspace.join("inside.txt")).unwrap();
    let mut tools = FilesystemCodingTools::new(&workspace).unwrap();

    assert!(!execute(&mut tools, "Read", json!({"file_path": "inside.txt"})).is_error());
    let edit = execute(
        &mut tools,
        "Edit",
        json!({"file_path": "inside.txt", "old_string": "shared", "new_string": "private"}),
    );

    assert!(!edit.is_error(), "{}", edit.content());
    assert_eq!(
        fs::read_to_string(workspace.join("inside.txt")).unwrap(),
        "private\n"
    );
    assert_eq!(fs::read_to_string(outside).unwrap(), "shared\n");
}

#[cfg(unix)]
#[test]
fn paths_cannot_traverse_symlinks_or_a_replaced_root() {
    use std::os::unix::fs::symlink;

    let container = TempDir::new().unwrap();
    let workspace = container.path().join("workspace");
    let outside = container.path().join("outside");
    fs::create_dir(&workspace).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "secret").unwrap();
    symlink(&outside, workspace.join("escape")).unwrap();
    let mut tools = FilesystemCodingTools::new(&workspace).unwrap();

    let traversal = execute(
        &mut tools,
        "Read",
        json!({"file_path": "../outside/secret.txt"}),
    );
    assert_eq!(traversal.error_code(), Some(ToolErrorCode::InvalidPath));
    let symlinked = execute(
        &mut tools,
        "Read",
        json!({"file_path": "escape/secret.txt"}),
    );
    assert_eq!(symlinked.error_code(), Some(ToolErrorCode::InvalidPath));

    fs::rename(&workspace, container.path().join("moved")).unwrap();
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("decoy.txt"), "decoy").unwrap();
    let replaced = execute(&mut tools, "Read", json!({"file_path": "decoy.txt"}));
    assert_eq!(replaced.error_code(), Some(ToolErrorCode::InvalidPath));
}

#[test]
fn glob_and_grep_are_scoped_sorted_and_bounded() {
    let workspace = TempDir::new().unwrap();
    fs::create_dir_all(workspace.path().join("src/nested")).unwrap();
    fs::create_dir_all(workspace.path().join(".github")).unwrap();
    fs::write(workspace.path().join("src/a.rs"), "fn Alpha() {}\nneedle\n").unwrap();
    fs::write(
        workspace.path().join("src/nested/b.rs"),
        "before\nNEEDLE\nafter\n",
    )
    .unwrap();
    fs::write(workspace.path().join("src/ignored.txt"), "needle\n").unwrap();
    fs::write(workspace.path().join(".github/workflow.yml"), "needle\n").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();

    let glob = execute(
        &mut tools,
        "Glob",
        json!({"pattern": "**/*.rs", "path": "src"}),
    );
    assert!(!glob.is_error(), "{}", glob.content());
    let a = workspace.path().join("src/a.rs").display().to_string();
    let b = workspace
        .path()
        .join("src/nested/b.rs")
        .display()
        .to_string();
    assert_eq!(glob.content(), format!("{a}\n{b}"));

    let files = execute(
        &mut tools,
        "Grep",
        json!({"pattern": "needle", "path": "src", "type": "rust", "-i": true}),
    );
    assert!(!files.is_error(), "{}", files.content());
    assert_eq!(files.content(), format!("{a}\n{b}"));

    let content = execute(
        &mut tools,
        "Grep",
        json!({"pattern": "needle", "path": "src/nested/b.rs", "output_mode": "content", "-i": true, "context": 1}),
    );
    assert!(content.content().contains(&format!("{b}-1-before")));
    assert!(content.content().contains(&format!("{b}:2:NEEDLE")));
    assert!(content.content().contains(&format!("{b}-3-after")));

    let invalid = execute(&mut tools, "Grep", json!({"pattern": "[", "path": "src"}));
    assert_eq!(invalid.error_code(), Some(ToolErrorCode::InvalidRegex));
}

#[test]
fn bash_reports_output_and_nonzero_status_and_invalidates_read_stamps() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("state.txt"), "before\n").unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();
    assert!(!execute(&mut tools, "Read", json!({"file_path": "state.txt"})).is_error());

    let bash = execute(
        &mut tools,
        "Bash",
        json!({
            "command": "pwd; printf 'stdout-line\\n'; printf 'stderr-line\\n' >&2; printf 'after\\n' > state.txt; exit 7",
            "timeout": 5_000,
            "description": "exercise shell result"
        }),
    );
    assert!(!bash.is_error(), "{}", bash.content());
    assert!(
        bash.content()
            .contains(&workspace.path().display().to_string())
    );
    assert!(bash.content().contains("stdout-line"));
    assert!(bash.content().contains("[stderr]\nstderr-line"));
    assert!(bash.content().contains("[exit 7;"));

    let edit = execute(
        &mut tools,
        "Edit",
        json!({"file_path": "state.txt", "old_string": "after", "new_string": "edited"}),
    );
    assert_eq!(edit.error_code(), Some(ToolErrorCode::MustReadBeforeEdit));
}

#[test]
fn bash_timeout_is_bounded_and_recoverable() {
    let workspace = TempDir::new().unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();
    let started = Instant::now();

    let timeout = execute(
        &mut tools,
        "Bash",
        json!({"command": "sleep 5", "timeout": 50}),
    );

    assert_eq!(timeout.error_code(), Some(ToolErrorCode::Timeout));
    assert!(timeout.content().contains("timed out"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn malformed_and_unknown_calls_return_errors_instead_of_panicking() {
    let workspace = TempDir::new().unwrap();
    let mut tools = FilesystemCodingTools::new(workspace.path()).unwrap();

    let malformed = claude::read().decode_call(&ToolCall::new("bad", "Read", "{not json}"));
    assert!(malformed.is_err());
    let unknown = execute(&mut tools, "Unknown", json!({"summary": "done"}));
    assert_eq!(unknown.error_code(), Some(ToolErrorCode::UnknownTool));
}
