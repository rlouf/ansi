use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ansi::capability::CancellationToken;
use ansi::semantic::action::{
    Action, Bash, Edit, Glob, Read, Replacement, Search, SearchOutput, Write, WriteTarget,
};
use ansi::semantic::knowledge::KnowledgeState;
use ansi::semantic::observation::{CommandTermination, Observation, RejectionReason};
use ansi::semantic::refs::{FileRef, Revision, WorkspacePath};
use ansi::surface::builtin::{
    CLAUDE_TOOL_NAMES, PI_TOOL_NAMES, claude_definitions, pi_definitions,
};
use ansi::surface::presentation::ToolPresentation;
use ansi::surface::profile::{claude, pi};
use ansi::world::filesystem::{FilesystemWorld, WorldLimits};
use ansi::world::{WorkspaceRefresh, World};
use tempfile::TempDir;

fn observe(world: &mut FilesystemWorld, knowledge: &mut KnowledgeState) {
    knowledge.apply(&Observation::WorkspaceObserved(world.observe().unwrap()));
}

fn observed_paths(world: &mut FilesystemWorld) -> BTreeSet<PathBuf> {
    let workspace = world.observe().unwrap();
    let mut paths = BTreeSet::new();
    for file in workspace.files {
        paths.insert(file.path);
    }
    paths
}

fn file(knowledge: &KnowledgeState, path: &str) -> FileRef {
    knowledge
        .files()
        .values()
        .find(|known| known.is_present() && known.path() == Path::new(path))
        .unwrap()
        .reference()
}

fn execute(
    world: &mut FilesystemWorld,
    knowledge: &mut KnowledgeState,
    action: Action,
) -> Observation {
    let execution = world.execute(action, &CancellationToken::new()).unwrap();
    knowledge.apply(&execution.primary);
    if let WorkspaceRefresh::Observed(workspace) = execution.refresh {
        knowledge.apply(&Observation::WorkspaceObserved(workspace));
    }
    execution.primary
}

fn read(world: &mut FilesystemWorld, knowledge: &mut KnowledgeState, path: &str) -> FileRef {
    let file = file(knowledge, path);
    let observation = execute(
        world,
        knowledge,
        Action::Read(Read {
            file,
            offset: None,
            limit: None,
        }),
    );
    assert!(matches!(observation, Observation::FileRead(_)));
    file
}

fn revision(knowledge: &KnowledgeState, file: FileRef) -> Revision {
    knowledge.current_revision(file).unwrap().clone()
}

fn rejection(observation: Observation) -> RejectionReason {
    let Observation::ActionRejected(rejected) = observation else {
        panic!("expected action rejection, got {observation:?}")
    };
    rejected.reason
}

#[cfg(unix)]
#[test]
fn semantic_write_uses_default_file_creation_permissions() {
    let workspace = TempDir::new().unwrap();
    let control = workspace.path().join("control.txt");
    fs::File::create(&control).unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let written = execute(
        &mut world,
        &mut knowledge,
        Action::Write(Write {
            target: WriteTarget::Create {
                path: WorkspacePath::new("created.txt").unwrap(),
            },
            content: "created\n".into(),
        }),
    );

    let Observation::FileWritten(_written) = written else {
        panic!("expected file-written observation, got {written:?}")
    };
    let control_mode = fs::metadata(control).unwrap().permissions().mode() & 0o777;
    let created_mode = fs::metadata(workspace.path().join("created.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(created_mode, control_mode);
}

#[cfg(unix)]
#[test]
fn semantic_edit_and_overwrite_preserve_existing_permissions() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("script.sh");
    fs::write(&path, "echo before\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let script = read(&mut world, &mut knowledge, "script.sh");
    let script_revision = revision(&knowledge, script);

    let edited = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: script,
            base_revision: script_revision,
            replacements: vec![Replacement {
                search: "before".into(),
                replacement: "after".into(),
            }],
            replace_all: false,
        }),
    );

    let Observation::EditApplied(_edit) = edited else {
        panic!("expected edit-applied observation, got {edited:?}")
    };
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );

    let script_revision = revision(&knowledge, script);
    let overwritten = execute(
        &mut world,
        &mut knowledge,
        Action::Write(Write {
            target: WriteTarget::Overwrite {
                file: script,
                base_revision: script_revision,
            },
            content: "echo overwritten\n".into(),
        }),
    );

    let Observation::FileWritten(_written) = overwritten else {
        panic!("expected file-written observation, got {overwritten:?}")
    };
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn workspace_observation_honors_root_ignore_files() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(workspace.path().join(".ignore"), "*.bak\n").unwrap();
    fs::write(workspace.path().join("ignored.tmp"), "ignored\n").unwrap();
    fs::write(workspace.path().join("ignored.bak"), "ignored\n").unwrap();
    fs::write(workspace.path().join("visible.txt"), "visible\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();

    let paths = observed_paths(&mut world);

    assert!(paths.contains(Path::new("visible.txt")));
    assert!(!paths.contains(Path::new("ignored.tmp")));
    assert!(!paths.contains(Path::new("ignored.bak")));
}

#[test]
fn workspace_observation_honors_nested_ignore_negations() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join(".gitignore"), "*.tmp\n").unwrap();
    fs::write(workspace.path().join(".ignore"), "*.bak\n").unwrap();
    fs::create_dir(workspace.path().join("nested")).unwrap();
    fs::write(workspace.path().join("nested/.gitignore"), "!keep.tmp\n").unwrap();
    fs::write(workspace.path().join("nested/.ignore"), "!keep.bak\n").unwrap();
    fs::write(workspace.path().join("nested/keep.tmp"), "kept\n").unwrap();
    fs::write(workspace.path().join("nested/drop.tmp"), "ignored\n").unwrap();
    fs::write(workspace.path().join("nested/keep.bak"), "kept\n").unwrap();
    fs::write(workspace.path().join("nested/drop.bak"), "ignored\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();

    let paths = observed_paths(&mut world);

    assert!(paths.contains(Path::new("nested/keep.tmp")));
    assert!(paths.contains(Path::new("nested/keep.bak")));
    assert!(!paths.contains(Path::new("nested/drop.tmp")));
    assert!(!paths.contains(Path::new("nested/drop.bak")));
}

#[test]
fn oversized_files_remain_glob_addressable_but_reject_content_actions() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("large.bin");
    let large = fs::File::create(&path).unwrap();
    large.set_len(17 * 1_024 * 1_024).unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let large = file(&knowledge, "large.bin");
    let large_revision = revision(&knowledge, large);

    let globbed = execute(
        &mut world,
        &mut knowledge,
        Action::Glob(Glob {
            pattern: "*.bin".into(),
            path: None,
        }),
    );
    let Observation::FilesFound(globbed) = globbed else {
        panic!("expected files-found observation, got {globbed:?}")
    };
    assert_eq!(globbed.files[0].file, large);

    let rejected_read = execute(
        &mut world,
        &mut knowledge,
        Action::Read(Read {
            file: large,
            offset: None,
            limit: None,
        }),
    );
    assert_eq!(rejection(rejected_read), RejectionReason::InputTooLarge);
    assert_eq!(knowledge.current_revision(large), Some(&large_revision));

    let rejected_edit = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: large,
            base_revision: large_revision,
            replacements: vec![Replacement {
                search: "before".into(),
                replacement: "after".into(),
            }],
            replace_all: false,
        }),
    );
    assert_eq!(rejection(rejected_edit), RejectionReason::InputTooLarge);
}

#[test]
fn rejection_messages_name_workspace_relative_paths() {
    let workspace = TempDir::new().unwrap();
    fs::create_dir(workspace.path().join("nested")).unwrap();
    let path = workspace.path().join("nested/large.bin");
    let large = fs::File::create(&path).unwrap();
    large.set_len(17 * 1_024 * 1_024).unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let large = file(&knowledge, "nested/large.bin");
    let root = workspace.path().canonicalize().unwrap();

    let rejected = execute(
        &mut world,
        &mut knowledge,
        Action::Read(Read {
            file: large,
            offset: None,
            limit: None,
        }),
    );
    let Observation::ActionRejected(rejected) = rejected else {
        panic!("expected a rejection, got {rejected:?}");
    };
    assert_eq!(rejected.reason, RejectionReason::InputTooLarge);
    assert!(
        rejected.message.starts_with("nested/large.bin "),
        "{}",
        rejected.message
    );
    assert!(
        !rejected.message.contains(root.to_str().unwrap()),
        "{}",
        rejected.message
    );

    fs::remove_file(&path).unwrap();
    let missing = execute(
        &mut world,
        &mut knowledge,
        Action::Read(Read {
            file: large,
            offset: None,
            limit: None,
        }),
    );
    let Observation::ActionRejected(missing) = missing else {
        panic!("expected a rejection, got {missing:?}");
    };
    assert_eq!(missing.reason, RejectionReason::NotFound);
    assert!(
        missing.message.starts_with("nested/large.bin: "),
        "{}",
        missing.message
    );
    assert!(
        !missing.message.contains(root.to_str().unwrap()),
        "{}",
        missing.message
    );
}

#[test]
fn builtins_emit_typed_observations_that_reduce_into_knowledge() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("input.txt"), "alpha\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let input = read(&mut world, &mut knowledge, "input.txt");
    let input_revision = revision(&knowledge, input);
    let edit = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: input,
            base_revision: input_revision,
            replacements: vec![Replacement {
                search: "alpha".into(),
                replacement: "beta".into(),
            }],
            replace_all: false,
        }),
    );
    assert!(matches!(edit, Observation::EditApplied(_)));

    let search = execute(
        &mut world,
        &mut knowledge,
        Action::Search(Search {
            pattern: "beta".into(),
            path: None,
            glob: None,
            output: SearchOutput::Content,
            before: 0,
            after: 0,
            case_insensitive: false,
            file_type: None,
            head_limit: None,
            offset: 0,
            multiline: false,
        }),
    );
    assert!(matches!(search, Observation::SearchCompleted(_)));

    let glob = execute(
        &mut world,
        &mut knowledge,
        Action::Glob(Glob {
            pattern: "*.txt".into(),
            path: None,
        }),
    );
    assert!(matches!(glob, Observation::FilesFound(_)));

    let write = execute(
        &mut world,
        &mut knowledge,
        Action::Write(Write {
            target: WriteTarget::Create {
                path: WorkspacePath::new("new.txt").unwrap(),
            },
            content: "new\n".into(),
        }),
    );
    assert!(matches!(write, Observation::FileWritten(_)));
    observe(&mut world, &mut knowledge);

    let command = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "printf shell > shell.txt".into(),
            timeout_millis: None,
        }),
    );
    assert!(matches!(command, Observation::CommandFinished(_)));
    observe(&mut world, &mut knowledge);

    let new_file = file(&knowledge, "new.txt");
    assert_eq!(
        knowledge.fresh_snapshot(new_file).unwrap().contents(),
        "new\n"
    );
    assert!(
        knowledge
            .files()
            .values()
            .any(|known| known.path() == Path::new("shell.txt"))
    );
}

#[test]
fn packaged_profile_surfaces_preserve_pi_and_claude_definitions() {
    let claude_definitions = claude_definitions();
    assert_eq!(
        claude_definitions
            .iter()
            .map(|definition| definition.name())
            .collect::<Vec<_>>(),
        CLAUDE_TOOL_NAMES
    );
    let pi_definitions = pi_definitions();
    assert_eq!(
        pi_definitions
            .iter()
            .map(|definition| definition.name())
            .collect::<Vec<_>>(),
        PI_TOOL_NAMES
    );
    assert!(pi::read().model_definition().is_some());
    assert!(claude::grep().model_definition().is_some());
    assert!(
        claude_definitions
            .iter()
            .all(|definition| definition.parameters()["additionalProperties"] == false)
    );
}

#[test]
fn ranged_read_unlocks_revision_bound_batch_edit_and_overwrite() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("notes.txt");
    fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let notes = file(&knowledge, "notes.txt");

    let mismatched = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: notes,
            base_revision: Revision::new("0".repeat(64)),
            replacements: vec![Replacement {
                search: "beta".into(),
                replacement: "BETA".into(),
            }],
            replace_all: false,
        }),
    );
    assert_eq!(rejection(mismatched), RejectionReason::StaleRevision);
    assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\nbeta\ngamma\n");

    let read = execute(
        &mut world,
        &mut knowledge,
        Action::Read(Read {
            file: notes,
            offset: Some(2),
            limit: Some(1),
        }),
    );
    assert!(matches!(read, Observation::FileRead(_)));
    let edit_revision = revision(&knowledge, notes);
    let edited = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: notes,
            base_revision: edit_revision,
            replacements: vec![
                Replacement {
                    search: "alpha".into(),
                    replacement: "ALPHA".into(),
                },
                Replacement {
                    search: "gamma".into(),
                    replacement: "GAMMA".into(),
                },
            ],
            replace_all: false,
        }),
    );
    assert!(matches!(edited, Observation::EditApplied(_)));
    let write_revision = revision(&knowledge, notes);
    let overwritten = execute(
        &mut world,
        &mut knowledge,
        Action::Write(Write {
            target: WriteTarget::Overwrite {
                file: notes,
                base_revision: write_revision,
            },
            content: "replacement\n".into(),
        }),
    );
    assert!(matches!(overwritten, Observation::FileWritten(_)));
    assert_eq!(fs::read_to_string(path).unwrap(), "replacement\n");
}

#[test]
fn mutations_reject_ambiguous_targets_and_stale_revisions() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("values.txt");
    fs::write(&path, "same\nsame\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let values = read(&mut world, &mut knowledge, "values.txt");
    let base = revision(&knowledge, values);

    let ambiguous = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: values,
            base_revision: base.clone(),
            replacements: vec![Replacement {
                search: "same".into(),
                replacement: "other".into(),
            }],
            replace_all: false,
        }),
    );
    assert_eq!(rejection(ambiguous), RejectionReason::AmbiguousEditTarget);

    fs::write(&path, "external change\n").unwrap();
    let stale = execute(
        &mut world,
        &mut knowledge,
        Action::Write(Write {
            target: WriteTarget::Overwrite {
                file: values,
                base_revision: base,
            },
            content: "model change\n".into(),
        }),
    );
    assert_eq!(rejection(stale), RejectionReason::StaleRevision);
    assert_eq!(fs::read_to_string(path).unwrap(), "external change\n");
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
    let mut world = FilesystemWorld::new(&workspace, WorldLimits::default()).unwrap();
    assert!(world.observe().unwrap().files.is_empty());

    fs::rename(&workspace, container.path().join("moved")).unwrap();
    fs::create_dir(&workspace).unwrap();
    let error = world.observe().unwrap_err();
    assert!(error.to_string().contains("workspace root changed"));
}

#[test]
fn search_is_scoped_typed_and_bounded() {
    let workspace = TempDir::new().unwrap();
    fs::create_dir_all(workspace.path().join("src/nested")).unwrap();
    fs::write(workspace.path().join("src/a.rs"), "fn Alpha() {}\nneedle\n").unwrap();
    fs::write(
        workspace.path().join("src/nested/b.rs"),
        "before\nNEEDLE\nafter\n",
    )
    .unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let result = execute(
        &mut world,
        &mut knowledge,
        Action::Search(Search {
            pattern: "needle".into(),
            path: Some(WorkspacePath::new("src").unwrap()),
            glob: Some("**/*.rs".into()),
            output: SearchOutput::Content,
            before: 1,
            after: 1,
            case_insensitive: true,
            file_type: None,
            head_limit: Some(2),
            offset: 0,
            multiline: false,
        }),
    );
    let Observation::SearchCompleted(search) = result else {
        panic!("expected typed search result")
    };
    assert_eq!(search.output, SearchOutput::Content);
    assert_eq!(search.matches.len(), 2);
    assert!(search.truncated);
}

#[test]
fn search_rejects_zero_or_excessive_bounds() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("input.txt"), "needle\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let search = |world: &mut FilesystemWorld,
                  knowledge: &mut KnowledgeState,
                  head_limit: Option<usize>,
                  before: usize,
                  after: usize| {
        execute(
            world,
            knowledge,
            Action::Search(Search {
                pattern: "needle".to_owned(),
                path: None,
                glob: None,
                output: SearchOutput::Content,
                before,
                after,
                case_insensitive: false,
                file_type: None,
                head_limit,
                offset: 0,
                multiline: false,
            }),
        )
    };

    assert_eq!(
        rejection(search(&mut world, &mut knowledge, Some(0), 0, 0)),
        RejectionReason::InvalidArguments
    );
    assert_eq!(
        rejection(search(&mut world, &mut knowledge, Some(10_001), 0, 0)),
        RejectionReason::InvalidArguments
    );
    assert_eq!(
        rejection(search(&mut world, &mut knowledge, None, 101, 0)),
        RejectionReason::InvalidArguments
    );
    assert_eq!(
        rejection(search(&mut world, &mut knowledge, None, 100, 101)),
        RejectionReason::InvalidArguments
    );
}

#[test]
fn search_bounds_utf8_excerpts_and_the_complete_captured_result() {
    let workspace = TempDir::new().unwrap();
    let line = format!("needle{}\n", "é".repeat(20_000));
    fs::write(workspace.path().join("large.txt"), line.repeat(100)).unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let result = execute(
        &mut world,
        &mut knowledge,
        Action::Search(Search {
            pattern: "needle".to_owned(),
            path: None,
            glob: None,
            output: SearchOutput::Content,
            before: 0,
            after: 0,
            case_insensitive: false,
            file_type: None,
            head_limit: Some(10_000),
            offset: 0,
            multiline: false,
        }),
    );
    let Observation::SearchCompleted(search) = result else {
        panic!("expected search observation");
    };
    assert!(search.truncated);
    assert!(search.matches.len() < 100);
    assert!(
        search
            .matches
            .iter()
            .all(|matched| matched.excerpt.len() <= 20_000)
    );
    let mut encoded = Vec::new();
    ciborium::into_writer(&search, &mut encoded).unwrap();
    assert!(encoded.len() <= 1_048_576);
}

#[test]
fn discovery_observations_upsert_new_files_without_an_ambient_scan() {
    let workspace = TempDir::new().unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let workspace_revision = knowledge.workspace_revision().cloned();
    fs::write(workspace.path().join("discovered.rs"), "needle\nneedle\n").unwrap();

    let glob = execute(
        &mut world,
        &mut knowledge,
        Action::Glob(Glob {
            pattern: "*.rs".to_owned(),
            path: None,
        }),
    );
    let Observation::FilesFound(found) = glob else {
        panic!("expected glob observation");
    };
    assert_eq!(found.files.len(), 1);
    assert_eq!(found.files[0].path, Path::new("discovered.rs"));
    assert_eq!(knowledge.workspace_revision(), workspace_revision.as_ref());
    assert_eq!(file(&knowledge, "discovered.rs"), found.files[0].file);

    let search = execute(
        &mut world,
        &mut knowledge,
        Action::Search(Search {
            pattern: "needle".to_owned(),
            path: None,
            glob: None,
            output: SearchOutput::Content,
            before: 0,
            after: 0,
            case_insensitive: false,
            file_type: None,
            head_limit: None,
            offset: 0,
            multiline: false,
        }),
    );
    let Observation::SearchCompleted(search) = search else {
        panic!("expected search observation");
    };
    assert_eq!(search.matches.len(), 2);
    assert_eq!(search.files.len(), 1);
    assert_eq!(search.files[0].file, found.files[0].file);
    assert_eq!(knowledge.workspace_revision(), workspace_revision.as_ref());
}

#[test]
fn multiline_search_reports_matches_past_the_last_line_without_panicking() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("empty.py"), "").unwrap();
    fs::write(workspace.path().join("one.txt"), "alpha\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let search = |world: &mut FilesystemWorld, knowledge: &mut KnowledgeState, pattern: &str| {
        execute(
            world,
            knowledge,
            Action::Search(Search {
                pattern: pattern.into(),
                path: None,
                glob: None,
                output: SearchOutput::Content,
                before: 0,
                after: 0,
                case_insensitive: false,
                file_type: None,
                head_limit: None,
                offset: 0,
                multiline: true,
            }),
        )
    };

    let Observation::SearchCompleted(start) = search(&mut world, &mut knowledge, "^") else {
        panic!("expected a search observation");
    };
    assert_eq!(start.matches.len(), 1);
    assert_eq!(start.matches[0].excerpt, "alpha");

    let Observation::SearchCompleted(end) = search(&mut world, &mut knowledge, "$") else {
        panic!("expected a search observation");
    };
    assert_eq!(end.matches.len(), 1);
    assert_eq!(end.matches[0].line, Some(1));
    assert_eq!(end.matches[0].excerpt, "alpha");
}

#[cfg(unix)]
fn assert_process_gone(pid: i32) {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let probe = kill(Pid::from_raw(pid), None);
        if let Err(Errno::ESRCH) = probe {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "process {pid} still exists: {probe:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn recorded_pid(workspace: &Path) -> i32 {
    fs::read_to_string(workspace.join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn bash_stops_when_cancellation_is_requested() {
    let workspace = TempDir::new().unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let cancellation = CancellationToken::new();
    let trigger = cancellation.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        trigger.cancel();
    });

    let started = Instant::now();
    let execution = world
        .execute(
            Action::Bash(Bash {
                command: "sleep 30 & echo $! > pid; wait".into(),
                timeout_millis: Some(30_000),
            }),
            &cancellation,
        )
        .unwrap();
    canceller.join().unwrap();
    let observation = execution.primary;
    knowledge.apply(&observation);
    let WorkspaceRefresh::Observed(_observed) = execution.refresh else {
        panic!("cancelled spawned bash should refresh the workspace");
    };

    assert_eq!(rejection(observation), RejectionReason::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_process_gone(recorded_pid(workspace.path()));
}

#[cfg(unix)]
#[test]
fn bash_timeout_kills_the_whole_process_group() {
    let workspace = TempDir::new().unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let started = Instant::now();
    let result = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "sleep 30 & echo $! > pid; wait".into(),
            timeout_millis: Some(150),
        }),
    );

    let Observation::CommandFinished(command) = result else {
        panic!("expected timeout observation, got {result:?}");
    };
    assert_eq!(command.termination, CommandTermination::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_process_gone(recorded_pid(workspace.path()));
}

#[cfg(unix)]
#[test]
fn bash_cancellation_is_not_held_open_by_a_grandchild_holding_the_pipes() {
    let workspace = TempDir::new().unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let cancellation = CancellationToken::new();
    let trigger = cancellation.clone();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        trigger.cancel();
    });

    let started = Instant::now();
    let execution = world
        .execute(
            Action::Bash(Bash {
                command: "sleep 30 & echo hi; wait".into(),
                timeout_millis: Some(30_000),
            }),
            &cancellation,
        )
        .unwrap();
    canceller.join().unwrap();

    assert_eq!(rejection(execution.primary), RejectionReason::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn bash_does_not_revoke_revision_bound_edits() {
    let workspace = TempDir::new().unwrap();
    let path = workspace.path().join("notes.txt");
    fs::write(&path, "alpha\nbeta\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let notes = read(&mut world, &mut knowledge, "notes.txt");

    let command = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "true".into(),
            timeout_millis: Some(5_000),
        }),
    );
    assert!(matches!(command, Observation::CommandFinished(_)));
    observe(&mut world, &mut knowledge);
    let base = revision(&knowledge, notes);

    let edited = execute(
        &mut world,
        &mut knowledge,
        Action::Edit(Edit {
            file: notes,
            base_revision: base,
            replacements: vec![Replacement {
                search: "beta".into(),
                replacement: "BETA".into(),
            }],
            replace_all: false,
        }),
    );
    assert!(matches!(edited, Observation::EditApplied(_)), "{edited:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "alpha\nBETA\n");
}

#[test]
fn bash_returns_typed_nonzero_and_timeout_results_and_invalidates_reads() {
    let workspace = TempDir::new().unwrap();
    fs::write(workspace.path().join("state.txt"), "before\n").unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);
    let state = read(&mut world, &mut knowledge, "state.txt");
    let base = revision(&knowledge, state);

    let command = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "printf out; printf err >&2; printf after > state.txt; exit 7".into(),
            timeout_millis: Some(5_000),
        }),
    );
    let Observation::CommandFinished(command) = command else {
        panic!("expected command observation")
    };
    assert_eq!(command.termination, CommandTermination::Exited { code: 7 });
    assert_eq!(command.stdout, "out");
    assert_eq!(command.stderr, "err");

    let stale = execute(
        &mut world,
        &mut knowledge,
        Action::Write(Write {
            target: WriteTarget::Overwrite {
                file: state,
                base_revision: base,
            },
            content: "model".into(),
        }),
    );
    assert_eq!(rejection(stale), RejectionReason::StaleRevision);

    let started = Instant::now();
    let timeout = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "sleep 5".into(),
            timeout_millis: Some(50),
        }),
    );
    let Observation::CommandFinished(timeout) = timeout else {
        panic!("expected timeout observation")
    };
    assert_eq!(timeout.termination, CommandTermination::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[cfg(unix)]
#[test]
fn bash_closes_captured_pipes_after_a_fixed_post_exit_grace() {
    let workspace = TempDir::new().unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let started = Instant::now();
    let result = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "sleep 3 &".to_owned(),
            timeout_millis: Some(5_000),
        }),
    );

    let Observation::CommandFinished(command) = result else {
        panic!("expected command observation");
    };
    assert_eq!(command.termination, CommandTermination::Exited { code: 0 });
    assert!(
        command.duration_millis < 2_000,
        "{}",
        command.duration_millis
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[cfg(unix)]
#[test]
fn bash_reports_signal_termination() {
    let workspace = TempDir::new().unwrap();
    let mut world = FilesystemWorld::new(workspace.path(), WorldLimits::default()).unwrap();
    let mut knowledge = KnowledgeState::new();
    observe(&mut world, &mut knowledge);

    let result = execute(
        &mut world,
        &mut knowledge,
        Action::Bash(Bash {
            command: "kill -TERM $$".to_owned(),
            timeout_millis: Some(5_000),
        }),
    );

    let Observation::CommandFinished(command) = result else {
        panic!("expected command observation");
    };
    assert_eq!(
        command.termination,
        CommandTermination::Signaled { signal: Some(15) }
    );
}
