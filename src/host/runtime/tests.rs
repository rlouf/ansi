use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Barrier};

use serde_json::Map;
use tempfile::TempDir;

use super::*;

#[test]
fn expired_active_turn_is_cancelled_before_it_can_be_reclaimed() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    const HEARTBEAT_MS: i64 = 200;
    let runtime = Runtime::start_with_test_lanes(
        &database,
        project(temporary.path()),
        Arc::new(move |task, cancellation| {
            started.send((task.queue_item_id, cancellation)).unwrap();
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
            completed_agent_execution()
        }),
        Lanes::server().with_heartbeat_ms(HEARTBEAT_MS),
    )
    .unwrap();
    runtime.ingest(draft(0)).unwrap();
    let (item, cancellation) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    let paused_database = database.clone();
    runtime
        .mutate(move |_dispatch| {
            let connection = rusqlite::Connection::open(paused_database).unwrap();
            connection
                .execute("UPDATE queue_claims SET claimed_until = claimed_at + 1", [])
                .unwrap();
            thread::sleep(Duration::from_millis(HEARTBEAT_MS as u64 + 100));
        })
        .unwrap();
    runtime.status().unwrap();
    assert_eq!(
        ansi_agent::AbortSignal::reason(&cancellation),
        Some(ansi_agent::AbortReason::Cancelled)
    );
    assert!(
        received.try_recv().is_err(),
        "the expired turn must not restart"
    );
    let dispatch = Dispatch::open(&database).unwrap();
    let item = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item.attempt_count(), 1);
    assert!(item.cancellation_requested_event_id().is_some());
    release.send(()).unwrap();
    runtime.shutdown().unwrap();
}

#[test]
fn overdue_deadline_still_receives_queued_commands() {
    let (sender, receiver) = mpsc::channel();
    let (reply, _response) = mpsc::channel();
    sender.send(RuntimeCommand::Shutdown { reply }).unwrap();

    let Received::Command(RuntimeCommand::Shutdown { reply: _reply }) = receive_until(&receiver, 0)
    else {
        panic!("an overdue maintenance deadline must not starve queued commands");
    };
    let Received::Deadline = receive_until(&receiver, 0) else {
        panic!("maintenance must run when no command is queued");
    };
    drop(sender);
    let Received::Closed = receive_until(&receiver, 0) else {
        panic!("an overdue deadline must not hide a disconnected channel");
    };
}

#[test]
fn plugin_grants_follow_the_agent_declaration() {
    let manifest = ansi_plugin::parse_manifest(
        b"name: gmail\nversion: 2\ndescription: Mail.\nserver: {transport: http, url: https://s.test/mcp}\nauth: {provider: google, scopes: [s]}\ncommands:\n  search:\n    tool: search\n    permission: read\n    output: text\n",
    )
    .unwrap();
    let installed = vec![crate::host::plugins::InstalledPlugin {
        manifest,
        directory: PathBuf::from("/plugins/gmail"),
    }];
    let interactive =
        crate::host::builtin_agent::built_in_agent(None, crate::interpreter::StepBudget::default())
            .unwrap();
    let grants = plugin_grants(&interactive, &installed);
    assert!(grants["gmail"].covers(ansi_plugin::Permission::Read));
    assert!(grants["gmail"].covers(ansi_plugin::Permission::Write));

    let declared = ansi_manifest::parse_agent(
        "worker",
        b"---\nname: Worker\ndescription: Works.\nplugins: [gmail, linear]\n---\nWork.\n",
    )
    .unwrap();
    let grants = plugin_grants(&declared, &installed);
    assert_eq!(grants.len(), 1);
    assert!(grants["gmail"].covers(ansi_plugin::Permission::Read));
    assert!(!grants["gmail"].covers(ansi_plugin::Permission::Write));

    let silent = ansi_manifest::parse_agent(
        "quiet",
        b"---\nname: Quiet\ndescription: Says nothing.\n---\nHush.\n",
    )
    .unwrap();
    assert!(plugin_grants(&silent, &installed).is_empty());
}

fn project(root: &Path) -> ProjectRevision {
    project_with_front_matter(root, "")
}

/// A project whose worker retries after `backoff_seconds`, so a test of a
/// retry need not wait the default five seconds.
fn project_with_retry_backoff(root: &Path, backoff_seconds: f64) -> ProjectRevision {
    project_with_front_matter(
        root,
        &format!("retry:\n  backoff_seconds: {backoff_seconds}\n"),
    )
}

fn project_with_front_matter(root: &Path, extra: &str) -> ProjectRevision {
    let agents = root.join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        format!(
            "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\n{extra}---\nWork.\n"
        ),
    )
    .expect("agent source");
    ProjectRevision::load(root).expect("project revision")
}

#[test]
fn a_question_has_one_live_input_owner_and_one_durable_answer() {
    let temporary = TempDir::new().unwrap();
    let revision = project(temporary.path());
    let runtime =
        Runtime::start_without_agents_for_test(temporary.path().join("ansi.sqlite"), revision)
            .unwrap();
    runtime.mutate(|dispatch| append_child_fact(dispatch, "question", "session", "session",
        serde_json::json!({"question_id": "question", "run": "run", "text": "Proceed?", "answer": null, "owner": null}), None)).unwrap().unwrap();
    let call = |params: Value| runtime.session_control(params.as_object().unwrap().clone());
    let claim = serde_json::json!({"action": "claim_input", "id": "session", "question_id": "question", "pid": std::process::id(), "owner": "first"});
    call(claim.clone()).unwrap();
    let mut other = claim;
    other["owner"] = Value::String("second".to_owned());
    assert!(
        call(other)
            .unwrap_err()
            .to_string()
            .contains("another live client")
    );
    let answer = serde_json::json!({"action": "answer", "id": "session", "question_id": "question", "owner": "first", "text": ""});
    assert_eq!(call(answer.clone()).unwrap()["text"], "");
    call(answer).unwrap();
    assert_eq!(
        runtime
            .query(|dispatch| dispatch.list_events(&EventFilter {
                event_type: Some("ansi.job.answer".to_owned()),
                ..EventFilter::default()
            }))
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    runtime.shutdown().unwrap();
}

#[test]
fn admission_observes_durable_cancellation_before_the_worker_receives_its_signal() {
    let temporary = TempDir::new().unwrap();
    let (opened, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = std::sync::Mutex::new(released);
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let sink = task.event_sink.unwrap();
            let lease = sink
                .executor_open(&task.session_id, &task.run_id, &task.project_root)
                .unwrap();
            opened
                .send((lease.token.clone(), task.queue_item_id))
                .unwrap();
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            sink.session_control(
                serde_json::json!({"action": "_executor_close", "lease": lease.token}),
            )
            .unwrap();
            completed_agent_execution()
        }),
    )
    .unwrap();
    runtime.ingest(draft(1)).unwrap();
    let (lease, item) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    runtime
        .mutate(move |dispatch| {
            dispatch.cancel_queue_item(
                &item.parse().unwrap(),
                None,
                Some("cancel before signalling"),
                ansi_dispatch::CancellationIdentities::new(
                    runtime_identity(current_time_ms().unwrap()),
                    runtime_identity(current_time_ms().unwrap()),
                ),
            )
        })
        .unwrap()
        .unwrap();
    let error = runtime.session_control(serde_json::json!({"action": "admit", "lease": lease, "objective": "must not start", "key": "racing-child"}).as_object().unwrap().clone()).unwrap_err();
    release.send(()).unwrap();
    assert!(error.to_string().contains("durable cancellation request"));
    runtime.shutdown().unwrap();
}

fn child_runtime() -> (TempDir, Runtime, Value) {
    let temporary = TempDir::new().expect("temporary directory");
    let repository = temporary.path().join("repository");
    fs::create_dir(&repository).expect("repository");
    let revision = project(&repository);
    for arguments in [
        vec!["init", "--quiet"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(&repository)
                .status()
                .expect("git")
                .success()
        );
    }
    fs::write(repository.join("input"), "dirty input").expect("input");
    let runtime = Runtime::start_without_agents_for_test(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
    )
    .expect("runtime");
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(
                "parent",
                &repository,
                1,
            ))
        })
        .expect("actor")
        .expect("binding");
    let request = serde_json::json!({
        "action": "admit", "key": "request-1", "parent": "parent",
        "objective": "fix it", "stdin": "evidence", "agent": "worker",
        "cwd": temporary.path().join("repository"), "revision_id": revision.revision_id(),
    });
    (temporary, runtime, request)
}

#[test]
fn child_admission_is_idempotent_and_retains_isolated_inputs_before_queueing() {
    let (_temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .expect("admit");
    let again = runtime
        .session_control(request.as_object().unwrap().clone())
        .expect("retry");
    assert_eq!(first["id"], again["id"]);
    assert_eq!(first["parent_session"], "parent");
    assert_eq!(first["parent_cursor"], 0);
    assert_eq!(first["status"], "queued");
    let directory = PathBuf::from(first["workspace"]["directory"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(directory.join("input")).unwrap(),
        "dirty input"
    );
    let events = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    let messages: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "session.message.requested")
        .collect();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].payload["context"]["delegation"]["session_id"],
        first["id"]
    );
    assert_eq!(
        messages[0].payload["context"]["delegation"]["workspace"]["input_snapshot"],
        first["workspace"]["input_snapshot"]
    );
    let mut forged = request.as_object().unwrap().clone();
    forged.insert("key".to_owned(), Value::String("request-2".to_owned()));
    forged.insert("lease".to_owned(), Value::String("forged".to_owned()));
    assert!(
        runtime
            .session_control(forged)
            .unwrap_err()
            .to_string()
            .contains("lease")
    );
    runtime.shutdown().expect("shutdown");
}

#[test]
fn session_cancellation_preserves_children_and_accepts_followups_after_restart() {
    let (temporary, runtime, request) = child_runtime();
    let parent = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = parent["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("session-"));
    let binding = id.clone();
    let cwd = PathBuf::from(parent["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child_request = request.clone();
    child_request["parent"] = id.clone().into();
    child_request["cwd"] = parent["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child_request.as_object().unwrap().clone())
        .unwrap();
    let cancelled = runtime
        .session_control(
            serde_json::json!({"action":"cancel", "id":id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");
    let shown = runtime
        .session_control(
            serde_json::json!({"action":"show", "id":child["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["status"], "queued");
    let sent = runtime
        .session_control(
            serde_json::json!({"action":"send", "id":id, "text":"Try again"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["id"], id);
    assert_eq!(sent["status"], "queued");
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    let turns = crate::host::Projection::new(&dispatch).turns(&id).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    assert_ne!(turns[1].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    let child_turns = crate::host::Projection::new(&dispatch)
        .turns(child["id"].as_str().unwrap())
        .unwrap();
    assert_ne!(
        child_turns[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled
    );
}

#[test]
fn session_tree_cancellation_is_explicit_and_followups_remain_possible() {
    let (_temporary, runtime, request) = child_runtime();
    let parent = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = parent["id"].as_str().unwrap().to_owned();
    let binding = id.clone();
    let cwd = PathBuf::from(parent["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child_request = request.clone();
    child_request["parent"] = id.clone().into();
    child_request["cwd"] = parent["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child_request.as_object().unwrap().clone())
        .unwrap();
    runtime
        .session_control(
            serde_json::json!({"action":"cancel", "id":id, "cascade":true})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    let shown = runtime
        .session_control(
            serde_json::json!({"action":"show", "id":child["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["status"], "cancelled");
    let sent = runtime
        .session_control(
            serde_json::json!({"action":"send", "id":child["id"], "text":"Try again"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(sent["status"], "queued");
    runtime.shutdown().unwrap();
}

#[test]
fn public_child_selectors_prefer_exact_ids_and_include_incomplete_setups() {
    let (_temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = child["id"].as_str().unwrap().to_owned();
    let setup = format!("{id}-unfinished");
    let setup_id = setup.clone();
    runtime
        .mutate(move |dispatch| {
            append_child_fact(
                dispatch,
                "preparing",
                &setup_id,
                "parent",
                serde_json::json!({"id": setup_id, "key": "unfinished"}),
                None,
            )
        })
        .unwrap()
        .unwrap();
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": id})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], id);
    assert_eq!(shown["status"], "queued");
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": format!("{id}-un")})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], setup);
    assert_eq!(shown["status"], "setup_failed");

    let before = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    for action in ["show", "send", "cancel", "answer"] {
        for (selector, diagnostic) in [
            (&id[..id.len() - 1], "ambiguous session ID"),
            ("missing-session", "unknown session ID"),
        ] {
            let error = runtime
                .session_control(
                    serde_json::json!({"action": action, "id": selector,
                        "text": "must not be submitted", "lease": "inactive-executor"})
                    .as_object()
                    .unwrap()
                    .clone(),
                )
                .unwrap_err();
            assert!(error.to_string().contains(diagnostic), "{action}: {error}");
        }
    }
    let after = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    assert_eq!(after, before);
    runtime.shutdown().unwrap();
}

#[test]
fn public_child_prefixes_persist_canonical_ids_and_leave_question_ids_exact() {
    let (_temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = child["id"].as_str().unwrap().to_owned();
    let prefix = &id[..12];
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": prefix})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown["id"], id);
    let session = id.clone();
    runtime
        .mutate(move |dispatch| {
            append_child_fact(
                dispatch,
                "question",
                &session,
                &session,
                serde_json::json!({"question_id": "question-full", "run": "run",
                    "text": "Proceed?", "answer": null, "owner": null}),
                None,
            )
        })
        .unwrap()
        .unwrap();
    let error = runtime
        .session_control(
            serde_json::json!({"action": "answer", "id": prefix,
                "question_id": "question-", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("no matching pending question"));
    let answer = runtime
        .session_control(
            serde_json::json!({"action": "answer", "id": prefix,
                "question_id": "question-full", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
    assert_eq!(answer["text"], "yes");
    for action in ["send", "cancel"] {
        let result = runtime
            .session_control(
                serde_json::json!({"action": action, "id": prefix, "text": "follow up"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
            .unwrap();
        assert_eq!(result["id"], id);
    }
    let events = runtime
        .query(|dispatch| dispatch.list_events(&EventFilter::default()))
        .unwrap()
        .unwrap();
    let mut answers = 0;
    let mut messages = 0;
    let mut cancellations = 0;
    for event in events {
        match event.event_type.as_str() {
            "ansi.job.answer" => {
                answers += 1;
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
            }
            "session.message.requested" => {
                messages += 1;
                assert_eq!(event.session_id.as_deref(), Some(id.as_str()));
                assert_eq!(event.payload["context"]["delegation"]["session_id"], id);
            }
            "ansi.job.cancelled" => {
                cancellations += 1;
                assert_eq!(event.payload["session_id"], id);
            }
            _event_type => {}
        }
    }
    assert_eq!(answers, 1);
    assert_eq!(messages, 2);
    assert_eq!(cancellations, 1);
    runtime.shutdown().unwrap();
}

#[test]
fn public_child_prefixes_preserve_direct_child_authorization() {
    let (temporary, runtime, request) = child_runtime();
    let child = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let id = child["id"].as_str().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    append_child_fact(
        &mut dispatch,
        "question",
        id,
        id,
        serde_json::json!({"question_id": "question", "run": "run",
            "text": "Proceed?", "answer": null, "owner": null}),
        None,
    )
    .unwrap();
    let revision = ProjectRevision::load(&temporary.path().join("repository")).unwrap();
    let lease = ExecutorLease {
        token: "executor".to_owned(),
        session: "unrelated-parent".to_owned(),
        run: "run".to_owned(),
        cwd: temporary.path().join("repository"),
        revision: revision.revision_id().to_owned(),
        agent: "worker".to_owned(),
        cancellation: CancellationToken::new(),
        waiting: Arc::default(),
        source_active: Arc::default(),
        waiters: BTreeSet::new(),
        parent_cursor: 0,
        brief: Vec::new(),
        strict_filter: false,
    };
    let mut state = ActorState {
        project: ServedProject {
            routes: revision.routes().unwrap(),
            scheduler: Scheduler::from_agents(revision.agents()).unwrap(),
            revision,
            next_schedule_tick_ms: 0,
            archive: ProjectRevisionStore::new(temporary.path().join("revisions")),
        },
        egress: EgressLane {
            services: None,
            active: BTreeMap::new(),
        },
        active_agents: BTreeMap::new(),
        lanes: Lanes::server(),
        plugins: Arc::new(LazyPluginService::new(ServiceConfig {
            plugins_dir: None,
            credentials: None,
            runtime_dir: temporary.path().join("run"),
            shim_executable: std::env::current_exe().unwrap(),
        })),
        executors: BTreeMap::from([(lease.token.clone(), lease)]),
        index: std::cell::RefCell::default(),
        stopping: None,
    };
    let before = dispatch.list_events(&EventFilter::default()).unwrap();
    for (action, diagnostic) in [
        ("send", "only to its direct children"),
        ("answer", "only its direct children's questions"),
        ("cancel", "only itself or its direct children"),
    ] {
        let error = session_control(
            &mut dispatch,
            &mut state,
            serde_json::json!({"action": action, "id": &id[..12],
                "lease": "executor", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{action}: {error}");
    }
    assert_eq!(
        dispatch.list_events(&EventFilter::default()).unwrap(),
        before
    );
    state.executors.get_mut("executor").unwrap().session = "parent".to_owned();
    for action in ["send", "answer", "cancel"] {
        session_control(
            &mut dispatch,
            &mut state,
            serde_json::json!({"action": action, "id": &id[..12],
                "lease": "executor", "text": "yes"})
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
    }
}

#[test]
fn admission_refuses_depth_and_outstanding_limits_before_creating_worktrees() {
    let (_temporary, runtime, request) = child_runtime();
    runtime.mutate(|dispatch| append_child_fact(dispatch, "limits", "parent", "parent",
        serde_json::json!({"limits": {"max_depth": 1, "max_outstanding": 1, "max_executing": 1}}),
        Some("job-limits:parent".to_owned()))).unwrap().unwrap();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let mut next = request.clone();
    next["key"] = Value::String("second".to_owned());
    assert!(
        runtime
            .session_control(next.as_object().unwrap().clone())
            .unwrap_err()
            .to_string()
            .contains("outstanding job limit")
    );
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    next["parent"] = Value::String(id);
    assert!(
        runtime
            .session_control(next.as_object().unwrap().clone())
            .unwrap_err()
            .to_string()
            .contains("maximum depth")
    );
    let list = runtime
        .session_control(
            serde_json::json!({"action": "list"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert!(list["setups"].as_array().unwrap().is_empty());
    runtime.shutdown().unwrap();
}

#[test]
fn interrupted_setup_remains_inspectable_and_the_same_key_cannot_replay_it() {
    let (temporary, runtime, request) = child_runtime();
    let merge = temporary.path().join("repository/.git/MERGE_HEAD");
    fs::write(&merge, "unfinished").unwrap();
    assert!(
        runtime
            .session_control(request.as_object().unwrap().clone())
            .is_err()
    );
    fs::remove_file(merge).unwrap();
    assert!(
        runtime
            .session_control(request.as_object().unwrap().clone())
            .unwrap_err()
            .to_string()
            .contains("did not finish")
    );
    let list = runtime
        .session_control(
            serde_json::json!({"action": "list"})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert!(list["sessions"].as_array().unwrap().is_empty());
    assert_eq!(list["setups"].as_array().unwrap().len(), 1);
    let setup = &list["setups"][0];
    assert_eq!(setup["status"], "setup_failed");
    let shown = runtime
        .session_control(
            serde_json::json!({"action": "show", "id": setup["id"]})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap();
    assert_eq!(shown, *setup);
    runtime.shutdown().unwrap();
}

#[test]
fn recovery_finishes_a_durable_subtree_cancellation_without_cancelling_other_children() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child = request.clone();
    child["parent"] = Value::String(id.clone());
    child["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child.as_object().unwrap().clone())
        .unwrap();
    let mut other = request.clone();
    other["key"] = Value::String("independent".to_owned());
    let other = runtime
        .session_control(other.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    append_child_fact(
        &mut dispatch,
        "cancelled",
        &id,
        &id,
        serde_json::json!({"reason": "explicit subtree cancellation"}),
        Some(format!("job-cancel:{id}")),
    )
    .unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    for session in [&first["id"], &child["id"]] {
        let turns = super::super::Projection::new(&dispatch)
            .turns(session.as_str().unwrap())
            .unwrap();
        assert_eq!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
    }
    let turns = super::super::Projection::new(&dispatch)
        .turns(other["id"].as_str().unwrap())
        .unwrap();
    assert_ne!(turns[0].status(), ansi_dispatch::QueueItemStatus::Cancelled);
}

#[test]
fn recovery_interrupts_claimed_children_and_cancels_their_orphaned_children() {
    let (temporary, runtime, request) = child_runtime();
    let first = runtime
        .session_control(request.as_object().unwrap().clone())
        .unwrap();
    let id = first["id"].as_str().unwrap().to_owned();
    let binding_id = id.clone();
    let cwd = PathBuf::from(first["workspace"]["cwd"].as_str().unwrap());
    runtime
        .mutate(move |dispatch| {
            dispatch.append_trusted_event(crate::host::shell_binding_event(&binding_id, &cwd, 2))
        })
        .unwrap()
        .unwrap();
    let mut child = request.clone();
    child["parent"] = Value::String(id.clone());
    child["cwd"] = first["workspace"]["cwd"].clone();
    let child = runtime
        .session_control(child.as_object().unwrap().clone())
        .unwrap();
    let mut other = request.clone();
    other["key"] = Value::String("independent".to_owned());
    let other = runtime
        .session_control(other.as_object().unwrap().clone())
        .unwrap();
    runtime.shutdown().unwrap();
    let mut dispatch = Dispatch::open(temporary.path().join("ansi.sqlite")).unwrap();
    // The lost runtime had claimed the parent's turn but recorded no
    // running attempt, which is what a crash mid-claim leaves behind.
    let claim = dispatch
        .claim_next_queue_item_in_lane(
            AGENT_WORKER_NAME,
            ClaimToken::new("claim-lost").unwrap(),
            AGENT_LEASE_MS,
            current_time_ms().unwrap(),
            QueueLane::Any,
        )
        .unwrap()
        .expect("the parent's turn is claimable");
    let claimed = dispatch
        .queue_item(claim.queue_item_id())
        .unwrap()
        .expect("claimed item");
    assert_eq!(
        claimed.session_id().map(|session| session.as_str()),
        Some(id.as_str())
    );
    recover_interrupted_children(&mut dispatch).unwrap();
    recover_interrupted_children(&mut dispatch).unwrap();
    let projection = super::super::Projection::new(&dispatch);
    assert_eq!(
        projection.turns(&id).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled
    );
    assert_eq!(
        projection.turns(child["id"].as_str().unwrap()).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled,
        "a child of an interrupted parent never starts"
    );
    assert_ne!(
        projection.turns(other["id"].as_str().unwrap()).unwrap()[0].status(),
        ansi_dispatch::QueueItemStatus::Cancelled,
        "an unrelated queued job is left to run"
    );
    let events = dispatch.list_events(&EventFilter::default()).unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "ansi.job.interrupted"
                && event.session_id.as_deref() == Some(id.as_str()))
    );
    assert!(events.iter().any(|event| {
        event.event_type == "ansi.job.cancelled"
            && event.session_id.as_deref() == child["id"].as_str()
            && event.payload["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("runtime loss"))
    }));
}

fn draft(id: usize) -> DraftEvent {
    DraftEvent {
        event_type: "example.created".to_owned(),
        source: "test".to_owned(),
        payload: Map::new(),
        idempotency_key: Some(format!("example:{id}")),
        caused_by: None,
        session_id: None,
        run_id: None,
        turn_id: None,
    }
}

fn completed_agent_execution() -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        "2026-08-13T00:00:00Z",
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        Vec::new(),
    ))
}

fn publishing_agent_runner(_task: AgentTask, _cancellation: CancellationToken) -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        "2026-08-13T00:00:00Z",
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        vec![ansi_dispatch::AttemptControl::publish(
            "publish-message",
            "message.send",
            serde_json::json!({"text": "hello"})
                .as_object()
                .expect("message payload")
                .clone(),
            None,
            0,
        )],
    ))
}

#[test]
fn an_interactive_runtime_claims_user_turns_but_never_routed_work() {
    let temporary = TempDir::new().expect("temporary directory");
    let revision = project(temporary.path());
    let (ran_sender, ran) = mpsc::channel();
    let runtime = Runtime::start_interactive_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision.clone(),
        Arc::new(move |task, _cancellation| {
            let _sent = ran_sender.send(task.event.event_type.clone());
            completed_agent_execution()
        }),
    )
    .expect("interactive runtime");
    runtime.ingest(draft(1)).expect("routed ingress");
    assert!(
        ran.recv_timeout(Duration::from_millis(400)).is_err(),
        "routed work must stay queued for a server"
    );
    let status = runtime.status().expect("runtime status");
    assert_eq!(status.queue.get("available"), Some(&1));

    let request = ansi_dispatch::SessionMessageRequest::new(
        "hello",
        "worker",
        "session-lane".parse().expect("session id"),
        revision.revision_id(),
        "run-lane".parse().expect("run id"),
    );
    let now = current_time_ms().expect("clock");
    let identities = ansi_dispatch::SessionMessageIdentities::new(
        runtime_identity(now),
        runtime_identity(now),
        runtime_identity(now),
    );
    runtime
        .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
        .expect("actor")
        .expect("session message");
    assert_eq!(
        ran.recv_timeout(Duration::from_secs(5))
            .expect("the user turn runs"),
        "session.message.requested"
    );
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn a_server_runtime_fires_schedules_on_its_own_deadline() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir_all(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Runs every minute.\nschedules:\n  - cron: '* * * * *'\n    timezone: UTC\n---\nWork.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let (ran_sender, ran) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            let _sent = ran_sender.send(task.event.event_type.clone());
            completed_agent_execution()
        }),
    )
    .expect("server runtime");
    assert_eq!(
        ran.recv_timeout(Duration::from_secs(5))
            .expect("the schedule fires without a command"),
        "agent.worker.scheduled"
    );
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn ingress_wakes_and_routes_without_a_poll_interval() {
    let temporary = TempDir::new().expect("temporary directory");
    let runtime = Runtime::start_without_agents_for_test(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
    )
    .expect("reactive runtime");
    let wake = runtime.subscribe();
    let result = runtime.ingest(draft(1)).expect("ingress");
    assert!(result.inserted);
    assert_eq!(result.route_count, 1);
    assert!(wake.has_changed().expect("ingress wake"));
    let status = runtime.status().expect("runtime status");
    assert_eq!(status.queue.get("available"), Some(&1));
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn agent_steps_receive_journal_identity_and_live_progress() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let (recorded_sender, recorded_receiver) = mpsc::channel();
    let trace_object = ansi_substrate::Object {
        kind: "test.agent_step".to_owned(),
        schema: "test.agent_step.v1".to_owned(),
        data: serde_json::from_value(serde_json::json!({"text": "Hello"})).expect("trace data"),
        links: Vec::new(),
    };
    let trace_object_id = trace_object
        .content_address()
        .expect("trace address")
        .to_string();
    let trace = ansi_agent::TraceBatch {
        objects: vec![ansi_agent::AddressedObject {
            id: trace_object_id.clone(),
            object: trace_object,
        }],
        derivations: Vec::new(),
    };
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let sink = task
                .event_sink
                .expect("the runtime injects an agent event sink");
            sink.record_trace(&trace)
                .expect("the actor stores the agent trace");
            sink.observe(AgentProgress {
                queue_item_id: task.queue_item_id.clone(),
                agent_slug: task.agent.slug.clone(),
                session_id: task.session_id.clone(),
                run_id: task.run_id.clone(),
                observation: ansi_agent::Observation::TextDelta {
                    text: "Hello".to_owned(),
                },
            });
            let event_id = sink
                .record(
                    "agent-model-1",
                    &DraftEvent {
                        event_type: "ansi.model_call.completed".to_owned(),
                        source: format!("agent:{}", task.agent.slug),
                        payload: Map::new(),
                        idempotency_key: Some("model:1".to_owned()),
                        caused_by: Some(task.event.id),
                        session_id: Some(task.session_id),
                        run_id: Some(task.run_id),
                        turn_id: None,
                    },
                )
                .expect("the actor stores the agent step");
            let _sent = recorded_sender.send(event_id);
            completed_agent_execution()
        }),
    )
    .expect("reactive runtime");
    let mut progress = runtime.subscribe_progress();

    runtime.ingest(draft(1)).expect("ingress");
    assert_eq!(
        recorded_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("recorded agent step"),
        "agent-model-1"
    );
    let update = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("progress runtime")
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), progress.recv())
                .await
                .expect("agent progress arrives")
                .expect("agent progress channel remains open")
        });
    assert_eq!(
        update.observation,
        ansi_agent::Observation::TextDelta {
            text: "Hello".to_owned()
        }
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while runtime.status().expect("runtime status").active_agents != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "agent completion timed out"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");

    let dispatch = Dispatch::open(&database).expect("read dispatch journal");
    let events = dispatch
        .list_events(&EventFilter {
            event_type: Some("ansi.model_call.completed".to_owned()),
            ..EventFilter::default()
        })
        .expect("agent step events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, "agent-model-1");
    assert!(events[0].cursor.is_some());
    assert_eq!(events[0].idempotency_key.as_deref(), Some("model:1"));
    assert!(
        dispatch
            .trace_object(&trace_object_id)
            .expect("agent trace object")
            .is_some()
    );
}

#[test]
fn subagent_slots_reserve_capacity_for_human_turns() {
    let (temporary, runtime, mut request) = child_runtime();
    for index in 0..9 {
        request["key"] = serde_json::json!(format!("slots-{index}"));
        runtime
            .session_control(request.as_object().unwrap().clone())
            .unwrap();
    }
    let revision = project(&temporary.path().join("repository"));
    for index in 0..3 {
        let request = ansi_dispatch::SessionMessageRequest::new(
            "hello",
            "worker",
            format!("human-{index}").parse().unwrap(),
            revision.revision_id(),
            format!("human-run-{index}").parse().unwrap(),
        );
        let now = current_time_ms().unwrap();
        let identities = ansi_dispatch::SessionMessageIdentities::new(
            runtime_identity(now),
            runtime_identity(now),
            runtime_identity(now),
        );
        runtime
            .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
            .unwrap()
            .unwrap();
    }
    runtime.shutdown().unwrap();
    let (sender, receiver) = mpsc::channel();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release = Arc::clone(&released);
    let runtime = Runtime::start_interactive_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(move |task, _cancellation| {
            sender.send(task.session_id.starts_with("human-")).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !release.load(std::sync::atomic::Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(5));
            }
            completed_agent_execution()
        }),
    )
    .unwrap();
    let mut humans = 0;
    for _ in 0..10 {
        if receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
            humans += 1;
        }
    }
    assert_eq!(humans, 2);
    assert!(receiver.recv_timeout(Duration::from_millis(100)).is_err());
    released.store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..2 {
        receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    runtime.shutdown().unwrap();
}

#[test]
fn slot_counts_require_positive_integers() {
    assert_eq!(parse_slot_count("slots", "8").unwrap(), 8);
    for value in ["0", "-1", "abc", "", "184467440737095516160"] {
        assert!(parse_slot_count("slots", value).is_err());
    }
}

#[test]
fn agent_lane_runs_four_independent_agents_in_parallel() {
    let temporary = TempDir::new().expect("temporary directory");
    let barrier = Arc::new(Barrier::new(5));
    let runner_barrier = Arc::clone(&barrier);
    let runtime = Runtime::start_with_test_agent_runner(
        temporary.path().join("ansi.sqlite"),
        project(temporary.path()),
        Arc::new(move |_task, _cancellation| {
            runner_barrier.wait();
            completed_agent_execution()
        }),
    )
    .expect("reactive runtime");
    for id in 0..4 {
        runtime.ingest(draft(id)).expect("ingress");
    }
    barrier.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.queue.get("completed") == Some(&4) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent work must complete"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn queued_turns_keep_their_own_context_across_restart_and_retry() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let revision = project_with_retry_backoff(temporary.path(), 0.05);
    let runtime = Runtime::start_without_agents_for_test(&database, revision.clone()).unwrap();
    let contexts = [
        InvocationContext::Shell {
            cwd: temporary.path().join("first"),
            strict_filter: false,
            external_execution: None,
        },
        InvocationContext::Standalone {
            cwd: temporary.path().to_path_buf(),
        },
        InvocationContext::Shell {
            cwd: temporary.path().join("last"),
            strict_filter: false,
            external_execution: None,
        },
    ];
    for (index, context) in contexts.iter().enumerate() {
        let context = serde_json::to_value(context)
            .unwrap()
            .as_object()
            .unwrap()
            .clone();
        let request = ansi_dispatch::SessionMessageRequest::new(
            format!("turn-{index}"),
            "worker",
            "session-context".parse().unwrap(),
            revision.revision_id(),
            format!("run-context-{index}").parse().unwrap(),
        )
        .with_context(context);
        let now = current_time_ms().unwrap();
        let identities = ansi_dispatch::SessionMessageIdentities::new(
            runtime_identity(now),
            runtime_identity(now),
            runtime_identity(now),
        );
        runtime
            .mutate(move |dispatch| dispatch.submit_session_message(&request, identities))
            .unwrap()
            .unwrap();
    }
    runtime.shutdown().unwrap();
    let (sender, receiver) = mpsc::channel();
    let failed = std::sync::atomic::AtomicBool::new(false);
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        revision,
        Arc::new(move |task, _cancellation| {
            let first = task.event.payload["message"] == "turn-0";
            sender
                .send((task.event.payload["message"].clone(), task.invocation))
                .unwrap();
            if first && !failed.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return AgentExecution::Failed(AgentExecutionError::new(
                    "retry this turn",
                    AttemptFailureCode::AgentExecutionFailed,
                ));
            }
            completed_agent_execution()
        }),
    )
    .unwrap();
    let mut seen = [0; 3];
    for _ in 0..4 {
        let (message, context) = receiver.recv_timeout(Duration::from_secs(15)).unwrap();
        let index = match message.as_str().unwrap() {
            "turn-0" => 0,
            "turn-1" => 1,
            "turn-2" => 2,
            other => panic!("unexpected message {other}"),
        };
        assert_eq!(context, contexts[index]);
        seen[index] += 1;
    }
    assert_eq!(seen, [2, 1, 1]);
    runtime.shutdown().unwrap();
}

#[test]
fn queued_work_uses_its_recorded_revision_after_restart() {
    let temporary = TempDir::new().expect("temporary directory");
    let database = temporary.path().join("ansi.sqlite");
    let initial = project(temporary.path());
    let runtime =
        Runtime::start_without_agents_for_test(&database, initial).expect("reactive runtime");
    runtime.ingest(draft(1)).expect("ingress");
    fs::write(
        temporary.path().join("agents/worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\n---\nReplacement work.\n",
    )
    .expect("replacement agent source");
    let replacement = ProjectRevision::load(temporary.path()).expect("replacement project");
    runtime.reload(replacement.clone()).expect("reload");
    runtime.shutdown().expect("runtime shutdown");

    let (sender, receiver) = mpsc::channel();
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        replacement,
        Arc::new(move |task, _cancellation| {
            let _sent = sender.send(task.agent.instructions);
            completed_agent_execution()
        }),
    )
    .expect("reactive runtime");
    let instructions = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("queued work must execute");
    assert!(instructions.contains("Work."));
    assert!(!instructions.contains("Replacement work."));
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn egress_lane_delivers_a_published_event_after_its_effect_starts() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\npublishes:\n  - event: message.send\n    with: {channel: test}\n    idempotency_key: 'message:{id}'\n---\nWork.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let (sender, receiver) = mpsc::channel();
    let connector = EgressTarget::new(
        "messages",
        "message.send",
        EffectDeliverySemantics::IdempotentWithKey,
    )
    .expect("connector egress");
    let runtime = Runtime::start_with_test_agent_and_egress_runners(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(publishing_agent_runner),
        Arc::new(move |task, _cancellation| {
            let _sent = sender.send(task);
            EgressExecution::Completed(Map::new())
        }),
        BTreeMap::from([("message.send".to_owned(), connector)]),
    )
    .expect("reactive runtime");
    let _ingress = runtime.ingest(draft(1)).expect("ingress");
    let task = match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(task) => task,
        Err(error) => panic!(
            "connector delivery: {error}; status: {:?}",
            runtime.status().expect("runtime status")
        ),
    };
    assert_eq!(task.connector_id, "messages");
    assert_eq!(task.operation, "message.send");
    assert_eq!(task.payload["text"], "hello");
    assert_eq!(task.options["channel"], "test");
    assert!(task.idempotency_key.starts_with("message:runtime_"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.pending_egress == 0 && status.active_egress == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "connector work must complete"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn egress_status_reports_active_and_ready_deliveries() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\npublishes:\n  - event: message.send\n    with: {channel: test}\n---\nWork.\n",
    )
    .expect("agent source");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let (task_sender, task_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let release_receiver = Arc::new(Mutex::new(release_receiver));
    let connector = EgressTarget::new(
        "messages",
        "message.send",
        EffectDeliverySemantics::IdempotentWithKey,
    )
    .expect("connector egress");
    let runtime = Runtime::start_with_test_agent_and_egress_runners(
        temporary.path().join("ansi.sqlite"),
        revision,
        Arc::new(publishing_agent_runner),
        Arc::new({
            let release_receiver = Arc::clone(&release_receiver);
            move |task, _cancellation| {
                let _sent = task_sender.send(task);
                let release = release_receiver
                    .lock()
                    .expect("egress release state")
                    .recv();
                if release.is_err() {
                    return EgressExecution::Failed("the egress test stopped".to_owned());
                }
                EgressExecution::Completed(Map::new())
            }
        }),
        BTreeMap::from([("message.send".to_owned(), connector)]),
    )
    .expect("reactive runtime");
    for id in 0..5 {
        runtime.ingest(draft(id)).expect("ingress");
    }
    for _ in 0..4 {
        task_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("active connector delivery");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.active_egress == 4 && status.pending_egress == 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "egress status must show four active and one ready delivery: {status:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    for _ in 0..5 {
        release_sender.send(()).expect("release connector delivery");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = runtime.status().expect("runtime status");
        if status.active_egress == 0 && status.pending_egress == 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "connector deliveries must complete: {status:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    runtime.shutdown().expect("runtime shutdown");
}

#[test]
fn a_plugin_store_that_cannot_be_read_fails_the_run() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\nmodel: unit-model\n---\nWork.\n",
    )
    .expect("agent source");
    fs::write(
        temporary.path().join("ansi.toml"),
        "[[models]]\nname = \"unit-model\"\nmodel = \"unit-model\"\nurl = \"http://127.0.0.1:9/v1/chat/completions\"\n",
    )
    .expect("project model configuration");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let plugins_dir = temporary.path().join("plugins");
    fs::create_dir_all(plugins_dir.join("broken")).expect("plugin directory");
    fs::write(plugins_dir.join("broken").join("plugin.yaml"), "name: [\n")
        .expect("broken manifest");
    let (sender, _receiver) = mpsc::channel();
    let task = AgentTask {
        queue_item_id: "queue-1".to_owned(),
        project_root: temporary.path().to_path_buf(),
        invocation: InvocationContext::Standalone {
            cwd: temporary.path().to_path_buf(),
        },
        timeline: Vec::new(),
        agent: revision.agent("worker").expect("worker").clone(),
        event: Event {
            id: "event-1".to_owned(),
            event_type: "example.created".to_owned(),
            source: "test".to_owned(),
            payload: Map::new(),
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms: 1,
            cursor: None,
        },
        session_id: "agent/worker/event-1".to_owned(),
        run_id: "run-1".to_owned(),
        retry_policy: RetryPolicy::default(),
        event_sink: Some(AgentEventSink { sender }),
        plugins: Some(Arc::new(LazyPluginService::new(ServiceConfig {
            plugins_dir: Some(plugins_dir),
            credentials: None,
            runtime_dir: temporary.path().join("run"),
            shim_executable: std::env::current_exe().expect("this executable"),
        }))),
    };
    let Err(error) = plugin_lease_request(&task, None, &temporary.path().join("ansi.sqlite"))
    else {
        panic!("the store is broken");
    };
    assert!(
        error.starts_with("the installed plugins cannot be read: "),
        "{error}"
    );
}

#[test]
fn missing_vm_controller_never_executes_on_the_host() {
    let temporary = TempDir::new().unwrap();
    let marker = temporary.path().join("host-command-ran");
    let mut runner = VmShellRunner {
        environment: super::super::environment::Environment::for_test(
            &temporary.path().join("ansi.sqlite"),
        ),
        session: "vm-only".to_owned(),
        run: "vm-only-run".to_owned(),
        sink: None,
        workspace: temporary.path().to_path_buf(),
    };
    let result = ansi_agent::CommandRunner::run_shell(
        &mut runner,
        &format!("touch '{}'", marker.display()),
        Path::new("/"),
        &ansi_agent::ShellContext::default(),
        Duration::from_secs(1),
        &CancellationToken::new(),
    );
    assert!(result.is_err());
    assert!(!marker.exists());
}

#[test]
fn native_executor_completes_a_direct_model_agent() {
    check_native_model_tools("example.created", &["bash", "wait_for", "cancel"]);
}

#[test]
fn user_turns_expose_only_bash() {
    check_native_model_tools("session.message.requested", &["bash"]);
}

fn check_native_model_tools(event_type: &str, expected_tools: &[&'static str]) {
    let temporary = TempDir::new().expect("temporary directory");
    let listener = TcpListener::bind("127.0.0.1:0").expect("model listener");
    let address = listener.local_addr().expect("model address");
    let expected_tools = expected_tools.to_vec();
    let server = thread::spawn(move || {
        let (mut socket, _address) = listener.accept().expect("model connection");
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let payload = loop {
            let mut buffer = [0_u8; 4096];
            let count = socket.read(&mut buffer).expect("model request");
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
            let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                continue;
            };
            let header = String::from_utf8_lossy(&request[..header_end]);
            let mut length = None;
            for line in header.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let length = length.expect("content length");
            if request.len() >= header_end + 4 + length {
                break serde_json::from_slice::<Value>(
                    &request[header_end + 4..header_end + 4 + length],
                )
                .unwrap();
            }
        };
        let mut names = Vec::new();
        for tool in payload["tools"].as_array().unwrap() {
            names.push(tool["function"]["name"].as_str().unwrap());
        }
        assert_eq!(names, expected_tools);
        let body = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({
                "id": "native-agent-answer",
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": "Done."},
                    "finish_reason": "stop",
                }],
            })
        );
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket
            .write_all(response.as_bytes())
            .expect("model response");
    });
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\naccepts: [example.created]\nmodel: unit-model\n---\nWork.\n",
    )
    .expect("agent source");
    fs::write(
        temporary.path().join("ansi.toml"),
        format!(
            "[[models]]\nname = \"unit-model\"\nmodel = \"unit-model\"\nurl = \"http://{address}/v1/chat/completions\"\n"
        ),
    )
    .expect("project model configuration");
    let revision = ProjectRevision::load(temporary.path()).expect("project revision");
    let task = AgentTask {
        queue_item_id: "queue-1".to_owned(),
        project_root: temporary.path().to_path_buf(),
        invocation: InvocationContext::Standalone {
            cwd: temporary.path().to_path_buf(),
        },
        timeline: Vec::new(),
        agent: revision.agent("worker").expect("worker").clone(),
        event: Event {
            id: "event-1".to_owned(),
            event_type: event_type.to_owned(),
            source: "test".to_owned(),
            payload: serde_json::json!({"message":"hello"})
                .as_object()
                .unwrap()
                .clone(),
            idempotency_key: None,
            caused_by: None,
            session_id: None,
            run_id: None,
            turn_id: None,
            timestamp_ms: 1,
            cursor: None,
        },
        session_id: "agent/worker/event-1".to_owned(),
        run_id: "run-1".to_owned(),
        retry_policy: RetryPolicy::default(),
        event_sink: None,
        plugins: None,
    };
    let execution = AgentExecutor {
        _terminal: None,
        database: temporary.path().join("ansi.sqlite"),
        environment: super::super::environment::Environment::for_test(
            &temporary.path().join("ansi.sqlite"),
        ),
    }
    .execute(task, CancellationToken::new());
    let AgentExecution::Completed(completion) = execution else {
        panic!("the native model agent must complete")
    };
    assert_eq!(completion.metadata()["final_answer"], "Done.");
    server.join().expect("model server");
}

#[test]
fn queued_mutations_share_one_refresh_and_one_wake() {
    let temporary = TempDir::new().expect("temporary directory");
    let runtime = Arc::new(
        Runtime::start_without_agents_for_test(
            temporary.path().join("ansi.sqlite"),
            project(temporary.path()),
        )
        .expect("runtime"),
    );
    let epochs = runtime.subscribe();
    let gate = Arc::new(Barrier::new(2));
    let blocker = {
        let runtime = Arc::clone(&runtime);
        let gate = Arc::clone(&gate);
        thread::spawn(move || {
            runtime
                .query(move |_dispatch| {
                    gate.wait();
                })
                .expect("the actor runs the blocking query");
        })
    };
    thread::sleep(Duration::from_millis(50));
    let before = *epochs.borrow();

    let mutations = 40;
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let writers: Vec<_> = (0..mutations)
        .map(|_| {
            let runtime = Arc::clone(&runtime);
            let sent = Arc::clone(&sent);
            thread::spawn(move || {
                sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                runtime.mutate(|_dispatch| ()).expect("the mutation runs");
            })
        })
        .collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while sent.load(std::sync::atomic::Ordering::SeqCst) < mutations {
        assert!(std::time::Instant::now() < deadline, "writers must start");
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(Duration::from_millis(50));
    gate.wait();
    for writer in writers {
        writer.join().expect("every mutation completes");
    }
    blocker.join().expect("the blocking query completes");

    let after = *epochs.borrow();
    assert!(
        after - before <= 2,
        "{mutations} queued mutations woke the runtime {} times",
        after - before
    );
    runtime.shutdown().expect("runtime shutdown");
}
