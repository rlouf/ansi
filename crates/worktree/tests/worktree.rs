//! Integration tests for `ansi-worktree`: isolated preparation, write-scope
//! validation, commit/branch/keep-worktree landing, conflict preservation, and
//! post-merge crash recovery.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use ansi_worktree::{
    ApplyConflictPolicy, ChildWorkspace, IsolatedWorktree, LandingOutcome, LandingPolicy,
    PreparedDelivery, StageLandingOutcome, StageLandingPolicy, StagedWorkspace, WorktreeErrorKind,
    WriteScope, recover_landing,
};
use tempfile::tempdir;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@localhost")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@localhost")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn init_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(repo.join("docs")).unwrap();
    fs::create_dir_all(repo.join("src")).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    fs::write(repo.join("docs/index.md"), "# Index\nline 1\n").unwrap();
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "--quiet", "-m", "initial"]);
    repo
}

#[test]
fn clean_commit_landing_enforces_scope_squashes_and_cleans_up() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());
    let wt_dir = dir.path().join("wt-1");
    let wt = IsolatedWorktree::prepare(&repo, "main", &wt_dir, "ansi/run-1").unwrap();

    // Even if the agent commits intermediate work inside its worktree AND
    // leaves an untracked file, prepare_delivery squashes everything cleanly.
    fs::write(wt.directory.join("docs/index.md"), "# Index\nupdated\n").unwrap();
    git(&wt.directory, &["add", "docs/index.md"]);
    git(&wt.directory, &["commit", "--quiet", "-m", "wip"]);
    fs::write(wt.directory.join("docs/new.md"), "# New\n").unwrap();

    let scope = WriteScope::paths(["docs/*.md"]).unwrap();
    let prepared = wt
        .prepare_delivery(&scope, "docs-updater: refresh docs", Some("delivery-1"))
        .unwrap();
    let PreparedDelivery::Ready { files, .. } = &prepared else {
        panic!("expected Ready delivery");
    };
    assert_eq!(
        files,
        &vec!["docs/index.md".to_owned(), "docs/new.md".to_owned()]
    );

    let outcome = wt
        .land(
            &prepared,
            &LandingPolicy::Commit {
                target_branch: "main".to_owned(),
                commit_message: None,
                push: false,
            },
        )
        .unwrap();
    let LandingOutcome::Committed {
        landed_commit_hash,
        target_branch,
        files,
        ..
    } = outcome
    else {
        panic!("expected Committed outcome");
    };
    assert_eq!(target_branch, "main");
    assert_eq!(files, vec!["docs/index.md", "docs/new.md"]);
    assert!(!wt_dir.exists(), "worktree should be cleaned up on success");
    assert_eq!(git(&repo, &["rev-parse", "main"]), landed_commit_hash);
    assert_eq!(
        fs::read_to_string(repo.join("docs/new.md")).unwrap(),
        "# New\n"
    );
    // Only one commit added on top of initial commit.
    assert_eq!(git(&repo, &["rev-list", "--count", "main"]), "2");
}

#[test]
fn out_of_scope_writes_are_rejected_without_mutating_main() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());
    let head_before = git(&repo, &["rev-parse", "main"]);
    let wt_dir = dir.path().join("wt-2");
    let wt = IsolatedWorktree::prepare(&repo, "main", &wt_dir, "ansi/run-2").unwrap();

    fs::write(wt.directory.join("docs/index.md"), "# Updated\n").unwrap();
    fs::write(
        wt.directory.join("src/lib.rs"),
        "pub fn answer() -> u32 { 0 }\n",
    )
    .unwrap();

    let scope = WriteScope::paths(["docs/**/*.md"]).unwrap();
    let error = wt
        .prepare_delivery(&scope, "should fail", Some("delivery-2"))
        .unwrap_err();
    assert_eq!(
        error.kind(),
        &WorktreeErrorKind::OutOfScope {
            paths: vec!["src/lib.rs".to_owned()]
        }
    );
    assert_eq!(git(&repo, &["rev-parse", "main"]), head_before);

    // Read-only scope rejects even docs edits.
    let ro_error = wt
        .prepare_delivery(&WriteScope::read_only(), "ro", None)
        .unwrap_err();
    assert_eq!(
        ro_error.kind(),
        &WorktreeErrorKind::OutOfScope {
            paths: vec!["docs/index.md".to_owned(), "src/lib.rs".to_owned()]
        }
    );
}

#[test]
fn merge_conflict_aborts_cleanly_on_main_and_preserves_worktree() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());
    let wt_dir = dir.path().join("wt-conflict");
    let wt = IsolatedWorktree::prepare(&repo, "main", &wt_dir, "ansi/conflict-run").unwrap();

    // Advance main with a conflicting edit to the same line.
    fs::write(repo.join("docs/index.md"), "# Index\nmain change\n").unwrap();
    git(&repo, &["add", "docs/index.md"]);
    git(&repo, &["commit", "--quiet", "-m", "main edit"]);
    let main_head = git(&repo, &["rev-parse", "main"]);

    // Agent makes a conflicting edit in its isolated worktree.
    fs::write(
        wt.directory.join("docs/index.md"),
        "# Index\nagent change\n",
    )
    .unwrap();
    let scope = WriteScope::paths(["docs/*.md"]).unwrap();
    let prepared = wt
        .prepare_delivery(&scope, "agent edit", Some("delivery-conflict"))
        .unwrap();

    let error = wt
        .land(
            &prepared,
            &LandingPolicy::Commit {
                target_branch: "main".to_owned(),
                commit_message: None,
                push: false,
            },
        )
        .unwrap_err();
    assert_eq!(
        error.kind(),
        &WorktreeErrorKind::Conflict {
            branch: "ansi/conflict-run".to_owned(),
            worktree: wt.directory.clone(),
        }
    );
    // Main is untouched and has no lingering CHERRY_PICK_HEAD.
    assert_eq!(git(&repo, &["rev-parse", "main"]), main_head);
    assert!(!repo.join(".git/CHERRY_PICK_HEAD").exists());
    // Worktree and branch are preserved for human inspection / `ansi attach`.
    assert!(wt.directory.exists());
    assert!(!git(&repo, &["rev-parse", "--verify", "ansi/conflict-run"]).is_empty());
}

#[test]
fn crash_recovery_detects_cherry_picked_commit_after_main_moved() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());
    let wt_dir = dir.path().join("wt-recover");
    let wt = IsolatedWorktree::prepare(&repo, "main", &wt_dir, "ansi/recover-run").unwrap();

    // Advance main with a non-conflicting commit so cherry-pick produces a NEW SHA.
    fs::write(repo.join("src/lib.rs"), "pub fn answer() -> u32 { 43 }\n").unwrap();
    git(&repo, &["add", "src/lib.rs"]);
    git(
        &repo,
        &["commit", "--quiet", "-m", "non-conflicting main edit"],
    );

    fs::write(wt.directory.join("docs/extra.md"), "# Extra\n").unwrap();
    let scope = WriteScope::paths(["docs/*.md"]).unwrap();
    let prepared = wt
        .prepare_delivery(&scope, "add extra doc", Some("delivery-recover-42"))
        .unwrap();
    let PreparedDelivery::Ready {
        base_commit_hash,
        commit_hash,
        delivery_id,
        ..
    } = &prepared
    else {
        panic!("expected Ready");
    };

    // Before landing, recovery reports None.
    assert_eq!(
        recover_landing(
            &repo,
            "main",
            base_commit_hash,
            commit_hash,
            delivery_id.as_deref(),
        )
        .unwrap(),
        None
    );

    let outcome = wt
        .land(
            &prepared,
            &LandingPolicy::Commit {
                target_branch: "main".to_owned(),
                commit_message: None,
                push: false,
            },
        )
        .unwrap();
    let LandingOutcome::Committed {
        source_commit_hash,
        landed_commit_hash,
        ..
    } = outcome
    else {
        panic!("expected Committed");
    };
    assert_ne!(source_commit_hash, landed_commit_hash);

    // After landing (simulating crash before SQLite write), recovery finds the landed SHA.
    assert_eq!(
        recover_landing(
            &repo,
            "main",
            base_commit_hash,
            commit_hash,
            delivery_id.as_deref(),
        )
        .unwrap(),
        Some(landed_commit_hash)
    );
}

#[test]
fn branch_and_keep_worktree_policies_and_child_workspace_work() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());

    // Branch policy updates a named branch and removes the scratch worktree.
    let wt_branch_dir = dir.path().join("wt-branch");
    let wt_branch =
        IsolatedWorktree::prepare(&repo, "main", &wt_branch_dir, "ansi/scratch-branch").unwrap();
    fs::write(wt_branch.directory.join("docs/report.md"), "report\n").unwrap();
    let prepared = wt_branch
        .prepare_delivery(
            &WriteScope::paths(["docs/*.md"]).unwrap(),
            "publish report",
            Some("delivery-branch"),
        )
        .unwrap();
    let outcome = wt_branch
        .land(
            &prepared,
            &LandingPolicy::Branch {
                branch: "reports/weekly".to_owned(),
                commit_message: None,
                push: false,
            },
        )
        .unwrap();
    assert!(matches!(
        outcome,
        LandingOutcome::Branched {
            ref branch,
            pushed: false,
            ..
        } if branch == "reports/weekly"
    ));
    assert!(!wt_branch_dir.exists());
    assert!(!git(&repo, &["rev-parse", "--verify", "reports/weekly"]).is_empty());

    // KeepWorktree retains the worktree and branch for review.
    let wt_keep_dir = dir.path().join("wt-keep");
    let wt_keep = IsolatedWorktree::prepare(&repo, "main", &wt_keep_dir, "ansi/review-1").unwrap();
    fs::write(wt_keep.directory.join("docs/review.md"), "review\n").unwrap();
    let prepared_keep = wt_keep
        .prepare_delivery(&WriteScope::paths(["docs/*.md"]).unwrap(), "review", None)
        .unwrap();
    let keep_outcome = wt_keep
        .land(&prepared_keep, &LandingPolicy::KeepWorktree)
        .unwrap();
    assert!(matches!(keep_outcome, LandingOutcome::KeptWorktree { .. }));
    assert!(wt_keep_dir.exists());

    // ChildWorkspace snapshots dirty edits cleanly.
    fs::write(repo.join("docs/index.md"), "dirty parent edit\n").unwrap();
    let child_dir = dir.path().join("child-wt");
    let child = ChildWorkspace::snapshot(&repo.join("docs"), &child_dir, "ansi/child-1").unwrap();
    assert_eq!(
        fs::read_to_string(child.cwd.join("index.md")).unwrap(),
        "dirty parent edit\n"
    );
}

#[test]
fn non_checked_out_target_branch_lands_without_disturbing_head() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());
    git(&repo, &["checkout", "--quiet", "-b", "feature"]);
    fs::write(repo.join("src/lib.rs"), "uncommitted feature edit\n").unwrap();

    let wt_dir = dir.path().join("wt-other-branch");
    let wt = IsolatedWorktree::prepare(&repo, "main", &wt_dir, "ansi/bg-main").unwrap();
    fs::write(wt.directory.join("docs/bg.md"), "background doc\n").unwrap();
    let prepared = wt
        .prepare_delivery(
            &WriteScope::paths(["docs/*.md"]).unwrap(),
            "background update",
            Some("delivery-bg"),
        )
        .unwrap();
    let outcome = wt
        .land(
            &prepared,
            &LandingPolicy::Commit {
                target_branch: "main".to_owned(),
                commit_message: None,
                push: false,
            },
        )
        .unwrap();
    let LandingOutcome::Committed {
        landed_commit_hash, ..
    } = outcome
    else {
        panic!("expected Committed");
    };
    assert_eq!(git(&repo, &["rev-parse", "main"]), landed_commit_hash);
    assert_eq!(git(&repo, &["symbolic-ref", "--short", "HEAD"]), "feature");
    assert_eq!(
        fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
        "uncommitted feature edit\n"
    );
}

#[test]
fn staged_workspace_works_on_non_git_directories_with_three_way_merge_and_scope() {
    let dir = tempdir().unwrap();
    let notes = dir.path().join("vault");
    fs::create_dir_all(notes.join("docs")).unwrap();
    fs::write(
        notes.join("docs/plan.md"),
        "line 1\nline 2\nline 3\nline 4\nline 5\n",
    )
    .unwrap();
    fs::write(notes.join("secret.txt"), "do not touch\n").unwrap();

    // Two concurrent stages on a NON-git directory.
    let stage_a = StagedWorkspace::begin(&notes, vec![]).unwrap();
    let stage_b = StagedWorkspace::begin(&notes, vec![]).unwrap();

    // Stage A edits top of docs/plan.md and lands via Apply (ThreeWay).
    fs::write(
        stage_a.path().join("docs/plan.md"),
        "LINE 1 (A)\nline 2\nline 3\nline 4\nline 5\n",
    )
    .unwrap();
    let scope = WriteScope::paths(["docs/*.md"]).unwrap();
    let out_a = stage_a
        .land(
            &scope,
            &StageLandingPolicy::Apply {
                on_conflict: ApplyConflictPolicy::ThreeWay,
            },
        )
        .unwrap();
    assert!(matches!(out_a, StageLandingOutcome::Applied { .. }));

    // Stage B edits bottom of docs/plan.md AND tries to touch secret.txt -> scope rejects!
    fs::write(
        stage_b.path().join("docs/plan.md"),
        "line 1\nline 2\nline 3\nline 4\nLINE 5 (B)\n",
    )
    .unwrap();
    fs::write(stage_b.path().join("secret.txt"), "oops\n").unwrap();
    let err = stage_b.validate_scope(&scope).unwrap_err();
    assert_eq!(
        err.kind(),
        &WorktreeErrorKind::OutOfScope {
            paths: vec!["secret.txt".to_owned()]
        }
    );

    // Fix out-of-scope edit, then three-way merge lands cleanly over Stage A!
    fs::write(stage_b.path().join("secret.txt"), "do not touch\n").unwrap();
    let out_b = stage_b
        .land(
            &scope,
            &StageLandingPolicy::Apply {
                on_conflict: ApplyConflictPolicy::ThreeWay,
            },
        )
        .unwrap();
    let StageLandingOutcome::Applied { report, files, .. } = out_b else {
        panic!("expected Applied");
    };
    assert_eq!(report.merged, 1);
    assert_eq!(files, vec!["docs/plan.md"]);
    assert_eq!(
        fs::read_to_string(notes.join("docs/plan.md")).unwrap(),
        "LINE 1 (A)\nline 2\nline 3\nline 4\nLINE 5 (B)\n"
    );
}

#[test]
fn staged_workspace_supports_preview_staleness_and_git_commit_export() {
    let dir = tempdir().unwrap();
    let repo = init_repo(dir.path());
    let scope = WriteScope::paths(["docs/*.md"]).unwrap();

    // 1. merge_preview + commit_previewed refuses stale previews.
    let stage = StagedWorkspace::begin(&repo, vec![]).unwrap();
    fs::write(stage.path().join("docs/preview.md"), "verified\n").unwrap();
    let (_report, merged) = stage.merge_preview(ApplyConflictPolicy::ThreeWay).unwrap();
    assert_eq!(
        fs::read_to_string(merged.join("docs/preview.md")).unwrap(),
        "verified\n"
    );
    // Simulate another writer landing onto base -> preview becomes stale!
    fs::write(repo.join("docs/other.md"), "concurrent\n").unwrap();
    let stale_err = stage.commit_previewed().unwrap_err();
    assert_eq!(stale_err.kind(), &WorktreeErrorKind::Precondition);

    // 2. GitCommit exports a stagefs pack and lands a clean commit onto main.
    let git_stage = StagedWorkspace::begin(&repo, vec![]).unwrap();
    // Host `.git` is isolated (not copied into work/).
    assert!(!git_stage.path().join(".git").exists());
    fs::write(git_stage.path().join("docs/from-stage.md"), "via stagefs\n").unwrap();
    let outcome = git_stage
        .land(
            &scope,
            &StageLandingPolicy::GitCommit {
                target_branch: "main".to_owned(),
                commit_message: "land staged doc".to_owned(),
                delivery_id: Some("stage-deliv-1".to_owned()),
                push: false,
            },
        )
        .unwrap();
    let StageLandingOutcome::Git {
        git:
            LandingOutcome::Committed {
                base_commit_hash,
                source_commit_hash,
                landed_commit_hash,
                ..
            },
        ..
    } = outcome
    else {
        panic!("expected Git Committed outcome");
    };
    assert_eq!(git(&repo, &["rev-parse", "main"]), landed_commit_hash);
    assert_eq!(
        fs::read_to_string(repo.join("docs/from-stage.md")).unwrap(),
        "via stagefs\n"
    );
    assert_eq!(
        recover_landing(
            &repo,
            "main",
            &base_commit_hash,
            &source_commit_hash,
            Some("stage-deliv-1"),
        )
        .unwrap(),
        Some(landed_commit_hash)
    );
}
