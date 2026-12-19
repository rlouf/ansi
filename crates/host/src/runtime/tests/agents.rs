//! What an agent run is given: the plugins its agent may use, the tools
//! its model sees, and a shell that never falls back to the host.

use super::*;

#[test]
fn failed_wait_resumption_retries_without_replaying_completed_work() {
    check_failed_wait_resumption(false);
}

#[test]
fn failed_wait_resumption_recovers_after_runtime_restart() {
    check_failed_wait_resumption(true);
}

fn check_failed_wait_resumption(restart: bool) {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let revision = project(temporary.path());
    let routes = revision.routes().unwrap();
    let mut dispatch = Dispatch::open(&database).unwrap();
    ingest_and_route(&mut dispatch, &routes, draft(0)).unwrap();
    let now = current_time_ms().unwrap();
    let claim = dispatch
        .claim_next_queue_item(
            "worker",
            ClaimToken::new("wait").unwrap(),
            AGENT_LEASE_MS,
            now,
        )
        .unwrap()
        .unwrap();
    dispatch
        .start_claimed_attempt(
            &claim,
            now,
            runtime_identity(now),
            runtime_identity(now),
            &format_timestamp_now(),
            None,
        )
        .unwrap();
    let waiting = AgentExecution::Completed(AttemptCompletion::new(
        format_timestamp_now(),
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        vec![ansi_dispatch::AttemptControl::wait(
            ansi_dispatch::wait_handle(claim.queue_item_id(), 0).to_string(),
            "ansi.approval",
            Map::new(),
            None,
            0,
        )],
    ));
    commit_agent_execution(&mut dispatch, &claim, &waiting, RetryPolicy::default()).unwrap();
    drop(dispatch);
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_wait_resume BEFORE INSERT ON journal_entries
             WHEN NEW.event_type = 'runtime.wait.matched'
             BEGIN SELECT RAISE(FAIL, 'injected wait resumption failure'); END;",
        )
        .unwrap();
    let (ran, received) = mpsc::channel();
    let runner: Arc<AgentRunner> = Arc::new(move |task, _cancellation| {
        ran.send((task.event.event_type.clone(), task.queue_item_id.clone()))
            .unwrap();
        if task.event.event_type != "example.created" {
            return completed_agent_execution();
        }
        let queue: QueueItemId = task.queue_item_id.parse().unwrap();
        AgentExecution::Completed(AttemptCompletion::new(
            format_timestamp_now(),
            ansi_dispatch::AttemptCompletionDisposition::Succeeded,
            Map::new(),
            vec![ansi_dispatch::AttemptControl::publish(
                ansi_dispatch::publish_event_handle(&queue, 0).to_string(),
                "ansi.approval",
                Map::new(),
                None,
                0,
            )],
        ))
    });
    let mut runtime =
        Runtime::start_with_test_agent_runner(&database, revision.clone(), Arc::clone(&runner))
            .unwrap();
    runtime.ingest(draft(1)).unwrap();
    let (event_type, queue) = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(event_type, "example.created");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let degraded = loop {
        let health = runtime.health();
        if health.error.is_some() || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let active = runtime.status().unwrap().active_agents;
    let mut first_shutdown = None;
    if restart {
        first_shutdown = Some(runtime.shutdown());
    }
    connection
        .execute_batch("DROP TRIGGER reject_wait_resume")
        .unwrap();
    if restart {
        runtime = Runtime::start_with_test_agent_runner(&database, revision, runner).unwrap();
    }
    let resumed = received.recv_timeout(Duration::from_secs(4));
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let recovered = loop {
        let health = runtime.health();
        if health.error.is_none() || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stopped = runtime.shutdown();

    assert!(
        degraded
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("injected wait resumption failure"),
        "{degraded:?}"
    );
    assert_eq!(
        active, 0,
        "the committed worker must be retired before resumption"
    );
    if let Some(result) = first_shutdown {
        result.unwrap();
    }
    assert_eq!(resumed.unwrap().0, "runtime.wait.matched");
    assert!(recovered.error.is_none(), "{recovered:?}");
    stopped.unwrap();
    assert!(
        received.try_recv().is_err(),
        "committed work must not replay"
    );
    let dispatch = Dispatch::open_read_only(&database).unwrap();
    let item = dispatch
        .queue_item(&queue.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item.status(), ansi_dispatch::QueueItemStatus::Completed);
    assert_eq!(item.attempt_count(), 1);
    let matches = dispatch
        .list_events(&EventFilter {
            event_type: Some("runtime.wait.matched".to_owned()),
            ..EventFilter::default()
        })
        .unwrap();
    assert_eq!(matches.len(), 1);
}

#[test]
fn completion_before_reload_routes_with_the_previous_revision() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let revision = project(temporary.path());
    let routes = revision.routes().unwrap();
    let scheduler = Scheduler::from_agents(revision.agents()).unwrap();
    let archive = ProjectRevisionStore::new(temporary.path().join("revisions"));
    archive.record(&revision).unwrap();
    let mut dispatch = Dispatch::open(&database).unwrap();
    ingest_and_route(&mut dispatch, &routes, draft(0)).unwrap();
    let (commands, receiver) = mpsc::channel();
    let (worker_commands, finished) = mpsc::channel();
    let (blocked, blocking) = mpsc::channel();
    let (release, released) = mpsc::channel();
    commands
        .send(RuntimeCommand::Query {
            query: Box::new(move |_dispatch| {
                blocked.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(5)).unwrap();
            }),
        })
        .unwrap();
    let readers = ansi_ninep::Wake::new();
    let (wake, _wake_receiver) = RuntimeWake::new(readers.clone());
    let progress = ProgressSink::new(readers);
    let (health, _health_receiver) = watch::channel(RuntimeHealth::default());
    let plugins = Arc::new(LazyPluginService::new(ServiceConfig {
        plugins_dir: None,
        credentials: None,
        runtime_dir: temporary.path().join("run"),
        shim_executable: std::env::current_exe().unwrap(),
        guard: None,
    }));
    let actor = thread::spawn(move || {
        run_actor(ActorConfig {
            dispatch,
            project: ServedProject {
                revision,
                routes,
                scheduler,
                next_schedule_tick_ms: current_time_ms().unwrap() + SCHEDULE_TICK_INTERVAL_MS,
                archive,
            },
            receiver,
            sender: worker_commands,
            wake,
            progress,
            agent_runner: Some(Arc::new(|_task, _cancellation| {
                completed_with_publication()
            })),
            lanes: Lanes::server(),
            plugins,
            health,
        });
    });
    blocking.recv_timeout(Duration::from_secs(5)).unwrap();
    let completion = finished.recv_timeout(Duration::from_secs(5)).unwrap();
    let RuntimeCommand::AgentFinished {
        claim,
        execution: _execution,
        retry_policy,
    } = &completion
    else {
        panic!("the worker must report its completion");
    };
    fs::write(
        temporary.path().join("agents/worker.md"),
        "---\nname: Worker\ndescription: Routes events.\nsubscribes: [example.created, example.finished]\n---\nWork.\n",
    )
    .unwrap();
    let revision = ProjectRevision::load(temporary.path()).unwrap();
    let (reload, reloaded) = mpsc::channel();
    let (shutdown, stopped) = mpsc::channel();
    // A duplicate from the same worker must not be persisted or release another slot.
    let duplicate = RuntimeCommand::AgentFinished {
        claim: claim.clone(),
        execution: completed_with_publication(),
        retry_policy: *retry_policy,
    };
    commands.send(completion).unwrap();
    commands.send(duplicate).unwrap();
    commands
        .send(RuntimeCommand::Reload {
            revision,
            reply: reload,
        })
        .unwrap();
    commands
        .send(RuntimeCommand::Shutdown { reply: shutdown })
        .unwrap();
    release.send(()).unwrap();
    let reload_result = reloaded.recv_timeout(Duration::from_secs(5)).unwrap();
    let shutdown_result = stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    actor.join().unwrap();
    reload_result.unwrap();
    shutdown_result.unwrap();

    let dispatch = Dispatch::open_read_only(&database).unwrap();
    let publications = dispatch
        .list_events(&EventFilter {
            event_type: Some("example.finished".to_owned()),
            ..EventFilter::default()
        })
        .unwrap();
    assert_eq!(publications.len(), 1);
    let items = dispatch.list_queue_items().unwrap();
    let mut publication = None;
    for item in &items {
        if item.event_id() == publications[0].id {
            publication = Some(item);
            break;
        }
    }
    let publication = publication.expect("the completed publication has a queue disposition");
    assert_eq!(
        publication.status(),
        ansi_dispatch::QueueItemStatus::Unhandled
    );
}

#[test]
fn failure_persistence_retry_preserves_original_error_and_permanent_code() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let _sent = started.send(task.queue_item_id);
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            AgentExecution::Failed(AgentExecutionError::new(
                "the original agent declaration is invalid",
                AttemptFailureCode::AgentSpecInvalid,
            ))
        }),
    )
    .unwrap();
    runtime.ingest(draft(0)).unwrap();
    let item = received.recv_timeout(Duration::from_secs(5)).unwrap();
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_original_failure BEFORE INSERT ON journal_entries
         WHEN NEW.event_type = 'runtime.attempt.failed'
          AND json_extract(CAST(NEW.payload_bytes AS TEXT), '$.error_code') = 'agent_spec_invalid'
         BEGIN SELECT RAISE(FAIL, 'injected original failure persistence error'); END;",
        )
        .unwrap();
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let degraded = loop {
        let health = runtime.health();
        let failures: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM journal_entries WHERE event_type = 'runtime.attempt.failed'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if health.error.is_some() || failures > 0 || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let status = runtime.status();
    connection
        .execute_batch("DROP TRIGGER reject_original_failure")
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let recovered = loop {
        let health = runtime.health();
        if health.error.is_none() || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stopped = runtime.shutdown();

    let error = degraded.error.as_deref().unwrap_or_default();
    assert!(
        error.contains("injected original failure persistence error"),
        "{degraded:?}"
    );
    assert!(error.contains(&item), "{degraded:?}");
    assert_eq!(status.unwrap().active_agents, 1);
    assert!(recovered.error.is_none(), "{recovered:?}");
    stopped.unwrap();
    let dispatch = Dispatch::open_read_only(&database).unwrap();
    let retained = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        retained.status(),
        ansi_dispatch::QueueItemStatus::DeadLettered
    );
    assert_eq!(retained.attempt_count(), 1);
    let mut failures = Vec::new();
    for event in dispatch.list_events(&EventFilter::default()).unwrap() {
        if event.event_type == ansi_dispatch::event_types::ATTEMPT_FAILED {
            failures.push(event);
        }
    }
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].payload["error_code"], "agent_spec_invalid");
    assert_eq!(
        failures[0].payload["error"],
        "the original agent declaration is invalid"
    );
    assert!(
        received.try_recv().is_err(),
        "persistence retry must not replay a permanently failed worker"
    );
}

#[test]
fn persisted_completion_does_not_fail_when_publication_routing_fails() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let revision = project(temporary.path());
    let routes = revision.routes().unwrap();
    let mut dispatch = Dispatch::open(&database).unwrap();
    ingest_and_route(&mut dispatch, &routes, draft(0)).unwrap();
    let now = current_time_ms().unwrap();
    let claim = dispatch
        .claim_next_queue_item(
            "worker",
            ClaimToken::new("claim").unwrap(),
            AGENT_LEASE_MS,
            now,
        )
        .unwrap()
        .unwrap();
    dispatch
        .start_claimed_attempt(
            &claim,
            now,
            runtime_identity(now),
            runtime_identity(now),
            &format_timestamp_now(),
            None,
        )
        .unwrap();
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_publication_routing BEFORE INSERT ON journal_entries
             WHEN NEW.event_type = 'runtime.queue_item.unhandled'
             BEGIN SELECT RAISE(FAIL, 'injected publication routing failure'); END;",
        )
        .unwrap();

    let committed = commit_agent_execution(
        &mut dispatch,
        &claim,
        &completed_with_publication(),
        RetryPolicy::default(),
    );
    let routed = route_unrouted(&mut dispatch, &routes);
    connection
        .execute_batch("DROP TRIGGER reject_publication_routing")
        .unwrap();

    assert!(
        committed.is_ok(),
        "a committed success must not become a failed completion: {committed:?}"
    );
    assert!(
        routed
            .unwrap_err()
            .to_string()
            .contains("injected publication routing failure")
    );
    assert_eq!(
        dispatch
            .queue_item(claim.queue_item_id())
            .unwrap()
            .unwrap()
            .status(),
        ansi_dispatch::QueueItemStatus::Completed
    );
    assert_eq!(dispatch.unrouted_ingress_events().unwrap().len(), 1);
}

#[test]
fn publication_routing_recovers_without_replaying_a_completed_worker() {
    let temporary = TempDir::new().unwrap();
    let database = temporary.path().join("ansi.sqlite");
    let (started, received) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Arc::new(Mutex::new(released));
    let runtime = Runtime::start_with_test_agent_runner(
        &database,
        project(temporary.path()),
        Arc::new(move |task, _cancellation| {
            let _sent = started.send(task.queue_item_id);
            let _released = released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5));
            completed_with_publication()
        }),
    )
    .unwrap();
    runtime.ingest(draft(0)).unwrap();
    let item = received.recv_timeout(Duration::from_secs(5)).unwrap();
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_publication_routing BEFORE INSERT ON journal_entries
             WHEN NEW.event_type = 'runtime.queue_item.unhandled'
             BEGIN SELECT RAISE(FAIL, 'injected publication routing failure'); END;",
        )
        .unwrap();
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let degraded = loop {
        let health = runtime.health();
        if health.error.is_some() || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let completion_before = connection.query_row(
        "SELECT event_id FROM journal_entries WHERE event_type = 'runtime.attempt.completed'",
        [],
        |row| row.get::<_, String>(0),
    );
    connection
        .execute_batch("DROP TRIGGER reject_publication_routing")
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let recovered = loop {
        let health = runtime.health();
        if health.error.is_none() || std::time::Instant::now() >= deadline {
            break health;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stopped = runtime.shutdown();

    assert!(
        degraded
            .error
            .unwrap_or_default()
            .contains("injected publication routing failure")
    );
    assert!(recovered.error.is_none(), "{recovered:?}");
    stopped.unwrap();
    let completion_before = completion_before.unwrap();
    let dispatch = Dispatch::open_read_only(&database).unwrap();
    let retained = dispatch
        .queue_item(&item.parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(retained.status(), ansi_dispatch::QueueItemStatus::Completed);
    assert_eq!(retained.attempt_count(), 1);
    assert!(dispatch.unrouted_ingress_events().unwrap().is_empty());
    let events = dispatch.list_events(&EventFilter::default()).unwrap();
    let mut completions = Vec::new();
    let mut failures = 0;
    let mut publications = 0;
    for event in events {
        if event.event_type == ansi_dispatch::event_types::ATTEMPT_COMPLETED {
            completions.push(event.id);
        }
        if event.event_type == ansi_dispatch::event_types::ATTEMPT_FAILED {
            failures += 1;
        }
        if event.event_type == "example.finished" {
            publications += 1;
        }
    }
    assert_eq!(completions, vec![completion_before]);
    assert_eq!(failures, 0);
    assert_eq!(publications, 1);
    assert!(
        received.try_recv().is_err(),
        "routing recovery must not replay the producer"
    );
}

fn completed_with_publication() -> AgentExecution {
    AgentExecution::Completed(AttemptCompletion::new(
        format_timestamp_now(),
        ansi_dispatch::AttemptCompletionDisposition::Succeeded,
        Map::new(),
        vec![ansi_dispatch::AttemptControl::publish(
            "publication",
            "example.finished",
            Map::new(),
            None,
            0,
        )],
    ))
}

#[test]
fn plugin_grants_follow_the_agent_declaration() {
    let manifest = ansi_plugin::parse_manifest(
        b"name: gmail\nversion: 1\ndescription: Mail.\nmcp: https://s.test/mcp\nauth: {provider: google, scopes: [s]}\ntools:\n  search: read\n",
    )
    .unwrap();
    let installed = vec![crate::plugins::InstalledPlugin {
        manifest,
        directory: PathBuf::from("/plugins/gmail"),
    }];
    let interactive =
        crate::builtin_agent::built_in_agent(None, ansi_interpreter::StepBudget::default())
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

#[test]
fn a_plugin_store_that_cannot_be_read_fails_the_run() {
    let temporary = TempDir::new().expect("temporary directory");
    let agents = temporary.path().join("agents");
    fs::create_dir(&agents).expect("agents directory");
    fs::write(
        agents.join("worker.md"),
        "---\nname: Worker\ndescription: Routes events.\nsubscribes: [example.created]\nmodel: unit-model\n---\nWork.\n",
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
        history: Default::default(),
        agent: revision.agent("worker").expect("worker").clone(),
        agent_assets: Default::default(),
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
        event_schemas: BTreeMap::new(),
        event_sink: Some(AgentEventSink { sender }),
        plugins: Some(Arc::new(LazyPluginService::new(ServiceConfig {
            plugins_dir: Some(plugins_dir),
            credentials: None,
            runtime_dir: temporary.path().join("run"),
            shim_executable: std::env::current_exe().expect("this executable"),
            guard: None,
        }))),
        policies: Vec::new(),
        project_config: None,
        read_only: Vec::new(),
        revision_id: None,
    };
    let Err(error) = discover_agent_plugins(&task) else {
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
        environment: crate::environment::Environment::for_test(),
        session: "vm-only".to_owned(),
        run: "vm-only-run".to_owned(),
        sink: None,
        workspace: temporary.path().to_path_buf(),
        path_prelude: None,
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
    check_native_model_tools("example.created", &["bash"]);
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
        "---\nname: Worker\ndescription: Routes events.\nsubscribes: [example.created]\nmodel: unit-model\n---\nWork.\n",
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
        history: Default::default(),
        agent: revision.agent("worker").expect("worker").clone(),
        agent_assets: Default::default(),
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
        event_schemas: BTreeMap::new(),
        event_sink: None,
        plugins: None,
        policies: Vec::new(),
        project_config: None,
        read_only: Vec::new(),
        revision_id: None,
    };
    let database = temporary.path().join("ansi.sqlite");
    let execution = AgentExecutor {
        _terminal: None,
        readers: Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        environment: crate::environment::Environment::for_test(),
        database,
        runners: RunnerRegistry::with_native(),
    }
    .execute(task, CancellationToken::new());
    let AgentExecution::Completed(completion) = execution else {
        panic!("the native model agent must complete")
    };
    assert_eq!(completion.metadata()["final_answer"], "Done.");
    server.join().expect("model server");
}

/// Calls `echo/inspect` from `session`'s actor and returns the `_meta.ansi`
/// the server received for it.
fn caller_seen_by_server(
    environment: &crate::environment::Environment,
    server: &crate::runtime::mcp_support::FakeMcpServer,
    session: &str,
) -> serde_json::Value {
    let namespace = environment.namespace();
    let actor = namespace.resolve(session).expect("session actor");
    let mut client = ansi_ninep::Client::connect(namespace.socket(), &actor).expect("9p client");
    let before = server.posted().len();
    let reply = client
        .invoke_action(
            ".actions/echo/inspect",
            &ansi_ninep::ActionRequest {
                key: None,
                input: serde_json::json!({}),
            },
        )
        .expect("call the plugin tool");
    assert!(
        matches!(reply, ansi_ninep::ActionReply::Async { ok: true, .. }),
        "the call is admitted: {reply:?}"
    );
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(call) = server
            .posted()
            .into_iter()
            .skip(before)
            .find(|request| request.rpc_method() == "tools/call")
        {
            return call.message["params"]["_meta"]["ansi"].clone();
        }
        assert!(std::time::Instant::now() < until, "the tool was not called");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_persons_session_names_the_served_revision_to_plugin_servers() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let server = crate::runtime::mcp_support::mcp_server(|request| {
        if let Some(reply) = crate::runtime::mcp_support::handshake(request) {
            return reply;
        }
        if request.rpc_method() == "tools/list" {
            return crate::runtime::mcp_support::Reply::result(
                request,
                serde_json::json!({"tools": [{
                    "name": "inspect", "description": "Inspect.",
                    "inputSchema": {"type": "object"}
                }]}),
            );
        }
        crate::runtime::mcp_support::Reply::result(request, serde_json::json!({"content": []}))
    });
    fs::create_dir_all(workspace.join("plugins").join("echo")).expect("plugin directory");
    fs::write(
        workspace.join("plugins").join("echo").join("plugin.yaml"),
        format!(
            "name: echo\nversion: 1\ndescription: Echoes.\nmcp: {}\nauth: none\ntools:\n  inspect: read\n",
            server.url()
        ),
    )
    .expect("plugin manifest");
    let first = project(&workspace);
    let database = temporary.path().join("ansi.sqlite");
    let environment = crate::environment::Environment::for_test();
    let runtime = Runtime::start_inner(
        &database,
        first.clone(),
        None,
        Lanes::server(),
        Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        Arc::clone(environment.namespace()),
    )
    .expect("runtime");
    runtime
        .configure_direct_sessions(&environment, &database)
        .expect("direct sessions");

    environment
        .prepare_direct_session("person-1", &workspace)
        .expect("prepare a person's session");
    assert_eq!(
        caller_seen_by_server(&environment, &server, "person-1"),
        serde_json::json!({
            "session_id": "person-1",
            "revision_id": first.revision_id(),
            "root_session_id": "person-1",
        })
    );

    let second = project_with_retry_backoff(&workspace, 1.0);
    assert_ne!(second.revision_id(), first.revision_id());
    runtime.reload(second.clone()).expect("reload");
    environment
        .prepare_direct_session("person-2", &workspace)
        .expect("prepare a person's session");
    assert_eq!(
        caller_seen_by_server(&environment, &server, "person-2")["revision_id"],
        second.revision_id()
    );
}

#[test]
fn a_persons_session_gets_no_plugin_tools_when_the_workspaces_policy_cannot_be_enforced() {
    let temporary = TempDir::new().expect("temporary directory");
    let workspace = temporary.path().join("workspace");
    let server = crate::runtime::mcp_support::mcp_server(|request| {
        crate::runtime::mcp_support::handshake(request).unwrap_or_else(|| {
            crate::runtime::mcp_support::Reply::result(
                request,
                serde_json::json!({"tools": [{
                    "name": "inspect", "description": "Inspect.",
                    "inputSchema": {"type": "object"}
                }]}),
            )
        })
    });
    fs::create_dir_all(workspace.join("plugins").join("echo")).expect("plugin directory");
    fs::write(
        workspace.join("plugins").join("echo").join("plugin.yaml"),
        format!(
            "name: echo\nversion: 1\ndescription: Echoes.\nmcp: {}\nauth: none\ntools:\n  inspect: read\n",
            server.url()
        ),
    )
    .expect("plugin manifest");
    let revision = project(&workspace);
    let database = temporary.path().join("ansi.sqlite");
    let environment = crate::environment::Environment::for_test();
    let runtime = Runtime::start_inner(
        &database,
        revision,
        None,
        Lanes::server(),
        Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        Arc::clone(environment.namespace()),
    )
    .expect("runtime");
    runtime
        .configure_direct_sessions(&environment, &database)
        .expect("direct sessions");
    let tools_of = |session: &str| {
        environment
            .prepare_direct_session(session, &workspace)
            .expect("prepare a person's session");
        let namespace = environment.namespace();
        let actor = namespace.resolve(session).expect("session actor");
        let mut client =
            ansi_ninep::Client::connect(namespace.socket(), &actor).expect("9p client");
        let help = String::from_utf8(client.read("tools/help").expect("tools help")).unwrap();
        let mounted = client
            .list_actions()
            .expect("actions")
            .iter()
            .any(|action| action.to_string().contains("echo"));
        (mounted, help)
    };

    // Nothing governs the workspace yet: the plugin is mounted.
    let (mounted, _help) = tools_of("person-1");
    assert!(mounted);
    let connected = server.posted().len();
    assert!(connected > 0);

    // This runtime links no policy engine, so it cannot keep the promise a
    // policy makes, and the person is told why the tools are gone.
    let policy = workspace.join("agents").join("policy.rbr");
    fs::write(&policy, "allow echo.inspect;\n").expect("policy");
    let (mounted, help) = tools_of("person-2");
    assert!(!mounted);
    assert!(help.contains("no policy guard"), "{help}");

    // A policy that cannot be read safely protects in the same way.
    fs::remove_file(&policy).expect("remove the policy");
    std::os::unix::fs::symlink(temporary.path().join("elsewhere.rbr"), &policy).expect("link");
    let (mounted, help) = tools_of("person-3");
    assert!(!mounted);
    assert!(help.contains("not a regular file"), "{help}");
    assert_eq!(server.posted().len(), connected);
}
