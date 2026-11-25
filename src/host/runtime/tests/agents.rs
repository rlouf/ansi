//! What an agent run is given: the plugins its agent may use, the tools
//! its model sees, and a shell that never falls back to the host.

use super::*;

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
        context_state: ansi_agent::ContextState::default(),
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
        workspace_config: crate::host::project_config::WorkspaceConfig::default(),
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
        environment: crate::host::environment::Environment::for_test(
            &temporary.path().join("ansi.sqlite"),
        ),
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
        context_state: ansi_agent::ContextState::default(),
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
        workspace_config: crate::host::project_config::WorkspaceConfig::default(),
        event_sink: None,
        plugins: None,
    };
    let execution = AgentExecutor {
        _terminal: None,
        database: temporary.path().join("ansi.sqlite"),
        environment: crate::host::environment::Environment::for_test(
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
