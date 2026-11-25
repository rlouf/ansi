//! Tests for staged workspace isolation, `writes:` scope enforcement, atomic
//! `/events/` staging vs drop-on-conflict, startup delivery crash recovery, and
//! delegated child guardrails.

use std::process::Command;

use ansi_dispatch::{
    DeliveryPrepared, DeliveryStatus, QueueItemId, QueueItemStatus, RunId, SessionId,
};
use ansi_worktree::{StageLandingPolicy, StagedWorkspace, WriteScope};
use serde_json::json;

use super::*;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@localhost")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@localhost")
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

fn init_git_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "initial"]);
}

#[test]
fn staged_workspace_applies_in_scope_edits_and_preserves_out_of_scope_conflicts() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir_all(workspace.join("docs")).unwrap();
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::write(workspace.join("docs/guide.md"), "v1\n").unwrap();
    fs::write(workspace.join("src/secret.rs"), "const X: i32 = 1;\n").unwrap();
    fs::create_dir_all(workspace.join("agents")).unwrap();
    fs::write(
        workspace.join("agents/docs.md"),
        "---\naccepts: docs.sync\npublishes: docs.updated\nwrites: docs/*.md\nlanding: apply\n---\nSync docs.\n",
    )
    .unwrap();
    let revision = ProjectRevision::load(&workspace).unwrap();
    let database = temporary.path().join("ansi.sqlite");

    // 1. Happy path: edit in-scope file inside stage and stage /events/publish.
    let runner_db = database.clone();
    let runner_workspace = workspace.clone();
    let agent_runner: Arc<AgentRunner> = Arc::new(move |task, _cancel| {
        let prepared = prepare_stage(&task, &runner_workspace)
            .expect("prepare stage")
            .expect("writes agent prepares stage");
        let env = crate::host::environment::Environment::for_test(&runner_db);
        let qi = task.queue_item_id.parse::<QueueItemId>().unwrap();
        env.begin_events(
            &task.session_id,
            crate::host::services::events::EventRunConfig {
                queue_item_id: qi,
                agent_slug: task.agent.slug.clone(),
                session_id: task.session_id.clone(),
                trigger: task.event.clone(),
                publishable: task.event_schemas.clone(),
                allow_publish: true,
            },
        )
        .unwrap();
        let socket = crate::host::environment::namespace_socket(&runner_db).unwrap();
        let actor =
            crate::host::environment::namespace_actor(&runner_db, &task.session_id).unwrap();
        let mut client = ansi_ninep::Client::attach(&socket, "").unwrap();
        client
            .call(
                &format!("{actor}/events/publish"),
                b"{\"type\":\"docs.updated\",\"payload\":{\"file\":\"docs/guide.md\"}}\n",
            )
            .unwrap();

        let mode = task
            .event
            .payload
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("ok");
        if mode == "ok" {
            fs::write(prepared.stage.path().join("docs/guide.md"), "v2\n").unwrap();
        } else {
            fs::write(
                prepared.stage.path().join("src/secret.rs"),
                "const X: i32 = 999;\n",
            )
            .unwrap();
        }

        match land_stage(prepared, &task) {
            Ok(delivery_meta) => {
                let controls = env.take_staged_events(&task.session_id).unwrap();
                AgentExecution::Completed(AttemptCompletion::new(
                    "2026-11-25T09:00:00Z",
                    ansi_dispatch::AttemptCompletionDisposition::Succeeded,
                    delivery_meta,
                    controls,
                ))
            }
            Err(error) => {
                env.clear_events(&task.session_id).unwrap();
                AgentExecution::Failed(error)
            }
        }
    });

    let runtime = Runtime::start_with_test_agent_runner(&database, revision, agent_runner).unwrap();
    let wake = runtime.subscribe();

    // Trigger happy path.
    runtime
        .ingest(DraftEvent {
            event_type: "docs.sync".to_owned(),
            source: "test".to_owned(),
            payload: json!({"mode": "ok"}).as_object().unwrap().clone(),
            idempotency_key: Some("sync-ok".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        })
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (deliveries, items) = runtime
            .query(|dispatch| {
                (
                    dispatch.list_deliveries().unwrap(),
                    dispatch.list_queue_items().unwrap(),
                )
            })
            .unwrap();
        if deliveries
            .iter()
            .any(|d| d.status() == DeliveryStatus::Merged)
            && items
                .iter()
                .any(|item| item.status() == QueueItemStatus::Completed)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "merged delivery timed out"
        );
        let _ = wake.has_changed();
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(workspace.join("docs/guide.md")).unwrap(),
        "v2\n"
    );
    let published = runtime
        .query(|dispatch| {
            dispatch
                .list_events(&EventFilter {
                    event_type: Some("docs.updated".to_owned()),
                    ..EventFilter::default()
                })
                .unwrap()
        })
        .unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].payload["file"], "docs/guide.md");

    // Trigger out-of-scope violation.
    runtime
        .ingest(DraftEvent {
            event_type: "docs.sync".to_owned(),
            source: "test".to_owned(),
            payload: json!({"mode": "violation"}).as_object().unwrap().clone(),
            idempotency_key: Some("sync-violation".to_owned()),
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
        })
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let conflicted = runtime
            .query(|dispatch| {
                dispatch
                    .list_deliveries_by_status(DeliveryStatus::Conflicted)
                    .unwrap()
            })
            .unwrap();
        let items = runtime
            .query(|dispatch| dispatch.list_queue_items().unwrap())
            .unwrap();
        if !conflicted.is_empty()
            && items
                .iter()
                .any(|item| item.status() == QueueItemStatus::DeadLettered)
        {
            assert_eq!(conflicted[0].conflict_paths(), &["src/secret.rs"]);
            assert!(
                Path::new(conflicted[0].stage_path()).exists(),
                "conflicted stage must be preserved on disk"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "conflicted delivery timed out"
        );
        thread::sleep(Duration::from_millis(20));
    }

    // Live workspace remained untouched and NO second docs.updated event was committed.
    assert_eq!(
        fs::read_to_string(workspace.join("src/secret.rs")).unwrap(),
        "const X: i32 = 1;\n"
    );
    let published_after = runtime
        .query(|dispatch| {
            dispatch
                .list_events(&EventFilter {
                    event_type: Some("docs.updated".to_owned()),
                    ..EventFilter::default()
                })
                .unwrap()
        })
        .unwrap();
    assert_eq!(published_after.len(), 1);
}

#[test]
fn startup_recovers_prepared_deliveries_from_git_trailer_or_aborts_abandoned() {
    let temporary = TempDir::new().unwrap();
    let repo = temporary.path().join("repo");
    fs::create_dir_all(repo.join("agents")).unwrap();
    fs::write(repo.join("note.md"), "base\n").unwrap();
    fs::write(
        repo.join("agents/worker.md"),
        "---\naccepts: doc.edit\nwrites: '*.md'\nlanding: commit\n---\nEdit.\n",
    )
    .unwrap();
    init_git_repo(&repo);
    let revision = ProjectRevision::load(&repo).unwrap();
    let database = temporary.path().join("ansi.sqlite");

    // Prepare delivery #1 whose Git commit ALREADY landed before crash.
    let stage1 = StagedWorkspace::begin(&repo, Vec::new()).unwrap();
    let stage1_id = stage1.id().to_owned();
    let stage1_path = stage1.path();
    fs::write(stage1.path().join("note.md"), "landed before crash\n").unwrap();
    let landed = stage1
        .land(
            &WriteScope::paths(["*.md"]).unwrap(),
            &StageLandingPolicy::GitCommit {
                target_branch: "main".to_owned(),
                commit_message: "landed before crash".to_owned(),
                delivery_id: Some("del_crash_landed".to_owned()),
                push: false,
            },
        )
        .unwrap();
    let expected_sha = match landed {
        ansi_worktree::StageLandingOutcome::Git {
            git:
                ansi_worktree::LandingOutcome::Committed {
                    landed_commit_hash, ..
                },
            ..
        } => landed_commit_hash,
        other => panic!("unexpected landing outcome: {other:?}"),
    };

    // Prepare delivery #2 whose process crashed before landing.
    let stage2 = StagedWorkspace::begin(&repo, Vec::new()).unwrap();
    let stage2_id = stage2.id().to_owned();
    let stage2_path = stage2.path();
    assert!(stage2_path.exists());

    let mut dispatch = Dispatch::open(&database).unwrap();
    dispatch
        .record_delivery_prepared(
            runtime_identity(100),
            &DeliveryPrepared {
                delivery_id: "del_crash_landed".to_owned(),
                queue_item_id: "qi_1_worker".parse::<QueueItemId>().unwrap(),
                event_id: "evt_1".to_owned(),
                target_agent: "worker".to_owned(),
                session_id: Some("s_1".parse::<SessionId>().unwrap()),
                run_id: Some("r_1".parse::<RunId>().unwrap()),
                stage_id: stage1_id,
                stage_path: stage1_path.display().to_string(),
                base_path: repo.display().to_string(),
                landing_policy: "commit".to_owned(),
                branch: Some("main".to_owned()),
            },
        )
        .unwrap();
    dispatch
        .record_delivery_prepared(
            runtime_identity(200),
            &DeliveryPrepared {
                delivery_id: "del_crash_abandoned".to_owned(),
                queue_item_id: "qi_2_worker".parse::<QueueItemId>().unwrap(),
                event_id: "evt_2".to_owned(),
                target_agent: "worker".to_owned(),
                session_id: Some("s_2".parse::<SessionId>().unwrap()),
                run_id: Some("r_2".parse::<RunId>().unwrap()),
                stage_id: stage2_id,
                stage_path: stage2_path.display().to_string(),
                base_path: repo.display().to_string(),
                landing_policy: "apply".to_owned(),
                branch: None,
            },
        )
        .unwrap();
    drop(dispatch);

    // Starting the runtime reconciles both prepared deliveries on startup.
    let runtime = Runtime::start_without_agents_for_test(&database, revision).unwrap();
    let d1 = runtime
        .query(|d| d.delivery("del_crash_landed").unwrap().unwrap())
        .unwrap();
    assert_eq!(d1.status(), DeliveryStatus::Merged);
    assert_eq!(d1.commit_sha(), Some(expected_sha.as_str()));

    let d2 = runtime
        .query(|d| d.delivery("del_crash_abandoned").unwrap().unwrap())
        .unwrap();
    assert_eq!(d2.status(), DeliveryStatus::Aborted);
    assert!(!stage2_path.exists(), "abandoned stage must be cleaned up");
}

#[test]
fn delegated_children_never_prepare_a_landing_stage() {
    let temporary = TempDir::new().unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir_all(workspace.join("agents")).unwrap();
    fs::write(
        workspace.join("agents/writer.md"),
        "---\naccepts: doc.edit\nwrites: '*.md'\nlanding: commit\n---\nEdit.\n",
    )
    .unwrap();
    let revision = ProjectRevision::load(&workspace).unwrap();
    let child_ws = ansi_worktree::ChildWorkspace {
        repository: workspace.clone(),
        original_head: "0000000000000000000000000000000000000000".to_owned(),
        input_snapshot: "0000000000000000000000000000000000000000".to_owned(),
        branch: "ansi/child-1".to_owned(),
        directory: workspace.clone(),
        cwd: workspace.clone(),
    };
    let child = crate::host::runtime_services::Delegation {
        session_id: "child-1".to_owned(),
        key: "k1".to_owned(),
        parent_session: "parent-1".to_owned(),
        root_session: "parent-1".to_owned(),
        parent_run: None,
        parent_cursor: 1,
        depth: 1,
        limits: crate::host::runtime_services::TreeLimits::default(),
        objective: "subtask".to_owned(),
        revision_id: revision.revision_id().to_owned(),
        agent: "writer".to_owned(),
        workspace: child_ws,
        history_notice: None,
        strict_filter: false,
    };
    let task = AgentTask {
        queue_item_id: "qi_child_writer".to_owned(),
        project_root: workspace.clone(),
        invocation: InvocationContext::Delegated {
            cwd: workspace.clone(),
            child: Box::new(child),
        },
        timeline: Vec::new(),
        context_state: ansi_agent::ContextState::default(),
        agent: revision.agent("writer").unwrap().clone(),
        agent_assets: Default::default(),
        event: Event {
            id: "evt_child".to_owned(),
            event_type: "session.message.requested".to_owned(),
            source: "ansi".to_owned(),
            payload: Map::new(),
            idempotency_key: None,
            caused_by: None,
            session_id: Some("child-1".to_owned()),
            run_id: Some("run-child-1".to_owned()),
            turn_id: None,
            timestamp_ms: 1,
            cursor: None,
        },
        session_id: "child-1".to_owned(),
        run_id: "run-child-1".to_owned(),
        retry_policy: RetryPolicy::default(),
        event_schemas: BTreeMap::new(),
        workspace_config: crate::host::project_config::WorkspaceConfig::default(),
        event_sink: None,
        plugins: None,
    };

    assert!(prepare_stage(&task, &workspace).unwrap().is_none());
}
