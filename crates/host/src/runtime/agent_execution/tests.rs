//! Verifies the `SessionRunner` boundary: capability-gated `/context/`
//! mounting, shared `/events/` staging and commit for external runners, and
//! explicit failure when a declared runner is unavailable.

use std::collections::BTreeMap;
use std::sync::Arc;

use ansi_dispatch::{AttemptCompletion, AttemptCompletionDisposition};
use ansi_journal::Event;
use ansi_manifest::{RunnerKind, parse_agent};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use super::runner::{RunnerCapabilities, RunnerOutcome, RunnerRegistry, RunnerTurn, SessionRunner};
use super::sink::AgentEventSink;
use super::{AgentExecution, AgentExecutionError, AgentExecutor, AgentTask, CancellationToken};
use crate::InvocationContext;

struct FakeExternalRunner {
    kind: RunnerKind,
    capabilities: RunnerCapabilities,
    stage_event: Option<(String, Value)>,
    cancel_run: bool,
}

impl SessionRunner for FakeExternalRunner {
    fn kind(&self) -> RunnerKind {
        self.kind
    }

    fn capabilities(&self) -> RunnerCapabilities {
        self.capabilities
    }

    fn run_turn(&self, turn: &RunnerTurn<'_>) -> Result<RunnerOutcome, AgentExecutionError> {
        let namespace = turn.environment.namespace();
        let socket = namespace.socket().to_path_buf();
        let actor = namespace
            .resolve(&turn.task.session_id)
            .expect("session actor");
        let mut client = ansi_ninep::Client::connect(&socket, &actor).expect("9p client");
        let root_entries = client.list("").expect("actor root");

        if self.capabilities.context_vm {
            assert!(
                root_entries.iter().any(|name| name == "context"),
                "context-capable runner must see /context"
            );
        } else {
            assert!(
                !root_entries.iter().any(|name| name == "context"),
                "runner without context_vm must not see /context"
            );
            assert!(
                client.read("context/current.json").is_err(),
                "/context must not be walkable when disabled"
            );
            let help = String::from_utf8(client.read("help").expect("help")).unwrap();
            assert!(
                !help.contains("/context/help"),
                "/help must not advertise /context/help when context_vm is disabled: {help}"
            );
        }

        // Every runner still gets /events/trigger.json mounted by the shared harness.
        let trigger: Value =
            serde_json::from_slice(&client.read("events/trigger.json").expect("trigger")).unwrap();
        assert_eq!(trigger["type"], turn.task.event.event_type);

        if let Some((event_type, payload)) = &self.stage_event {
            let reply = client
                .invoke_action(
                    ".actions/events/publish",
                    &ansi_ninep::ActionRequest {
                        key: None,
                        input: json!({"type": event_type, "payload": payload}),
                    },
                )
                .expect("stage downstream event");
            assert!(
                matches!(reply, ansi_ninep::ActionReply::Sync { ok: true, .. }),
                "expected sync event stage reply, got {reply:?}"
            );
        }

        let mut metadata = Map::new();
        metadata.insert(
            "final_answer".to_owned(),
            Value::String("External done.".to_owned()),
        );
        let disposition = if self.cancel_run {
            AttemptCompletionDisposition::Cancelled
        } else {
            AttemptCompletionDisposition::Succeeded
        };
        Ok(RunnerOutcome {
            completion: AttemptCompletion::new(
                "2026-12-03T09:00:00Z".to_owned(),
                disposition,
                metadata,
                Vec::new(),
            ),
            structured_output: None,
            cancelled: self.cancel_run,
        })
    }
}

fn sample_task(root: &std::path::Path, session_id: &str, frontmatter: &str) -> AgentTask {
    let source = format!("---\n{frontmatter}---\nDo the work.\n");
    let agent = parse_agent("worker", source.as_bytes()).expect("valid agent");
    let mut event_schemas = BTreeMap::new();
    for event_type in &agent.publishes {
        event_schemas.insert(event_type.clone(), None);
    }
    AgentTask {
        queue_item_id: "queue-1".to_owned(),
        project_root: root.to_path_buf(),
        invocation: InvocationContext::Standalone {
            cwd: root.to_path_buf(),
        },
        history: Default::default(),
        agent,
        agent_assets: Default::default(),
        event: Event {
            id: "event-1".to_owned(),
            event_type: "work.requested".to_owned(),
            source: "test".to_owned(),
            payload: Map::new(),
            idempotency_key: None,
            caused_by: None,
            session_id: Some(session_id.to_owned()),
            run_id: None,
            turn_id: None,
            timestamp_ms: 1,
            cursor: None,
        },
        session_id: session_id.to_owned(),
        run_id: "run-1".to_owned(),
        retry_policy: Default::default(),
        event_schemas,
        event_sink: None,
        plugins: None,
        policies: Vec::new(),
        project_config: None,
        read_only: Vec::new(),
        revision_id: None,
    }
}

#[test]
fn non_native_runner_unmounts_context_and_commits_staged_events() {
    let temp = TempDir::new().expect("tempdir");
    let database = temp.path().join("ansi.sqlite");
    let environment = crate::environment::Environment::for_test();

    let mut runners = RunnerRegistry::with_native();
    runners.register(Arc::new(FakeExternalRunner {
        kind: RunnerKind::Claude,
        capabilities: RunnerCapabilities::default(),
        stage_event: Some(("work.done".to_owned(), json!({"ok": true}))),
        cancel_run: false,
    }));

    let executor = AgentExecutor {
        _terminal: None,
        readers: Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        database,
        environment,
        runners,
    };
    let task = sample_task(
        temp.path(),
        "session-claude-1",
        "runner: claude\npublishes: [work.done]\n",
    );
    let AgentExecution::Completed(completion) = executor.execute(task, CancellationToken::new())
    else {
        panic!("external runner turn should complete");
    };
    assert_eq!(completion.metadata()["final_answer"], "External done.");
    assert_eq!(completion.controls().len(), 1);
    match &completion.controls()[0] {
        ansi_dispatch::AttemptControl::Publish {
            event_type,
            payload,
            ..
        } => {
            assert_eq!(event_type, "work.done");
            assert_eq!(payload.get("ok"), Some(&json!(true)));
        }
        other => panic!("expected staged publish control, got {other:?}"),
    }
}

#[test]
fn cancelled_non_native_runner_drops_staged_events() {
    let temp = TempDir::new().expect("tempdir");
    let database = temp.path().join("ansi.sqlite");
    let environment = crate::environment::Environment::for_test();

    let mut runners = RunnerRegistry::with_native();
    runners.register(Arc::new(FakeExternalRunner {
        kind: RunnerKind::Codex,
        capabilities: RunnerCapabilities::default(),
        stage_event: Some(("work.done".to_owned(), json!({"ok": true}))),
        cancel_run: true,
    }));

    let executor = AgentExecutor {
        _terminal: None,
        readers: Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        database,
        environment,
        runners,
    };
    let task = sample_task(
        temp.path(),
        "session-codex-1",
        "runner: codex\npublishes: [work.done]\n",
    );
    let AgentExecution::Completed(completion) = executor.execute(task, CancellationToken::new())
    else {
        panic!("cancelled external runner turn should return cancelled completion");
    };
    assert_eq!(
        completion.disposition(),
        AttemptCompletionDisposition::Cancelled
    );
    assert!(
        completion.controls().is_empty(),
        "cancelled runs must not commit staged events"
    );
}

#[test]
fn unregistered_external_runner_fails_explicitly() {
    let temp = TempDir::new().expect("tempdir");
    let database = temp.path().join("ansi.sqlite");
    let environment = crate::environment::Environment::for_test();

    let executor = AgentExecutor {
        _terminal: None,
        readers: Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        database,
        environment,
        runners: RunnerRegistry::with_native(),
    };
    let task = sample_task(temp.path(), "session-unregistered", "runner: claude\n");
    let AgentExecution::Failed(error) = executor.execute(task, CancellationToken::new()) else {
        panic!("unregistered runner must fail");
    };
    assert!(
        error.detail.contains("claude"),
        "error should name the missing runner, got: {}",
        error.detail
    );
}

#[test]
fn default_registry_registers_native_claude_and_codex_but_not_acp() {
    let registry = RunnerRegistry::with_defaults();
    assert!(registry.resolve(RunnerKind::Native).is_ok());
    assert!(registry.resolve(RunnerKind::Claude).is_ok());
    assert!(registry.resolve(RunnerKind::Codex).is_ok());
    assert!(registry.resolve(RunnerKind::Acp).is_err());
}

/// Calls one plugin tool from inside the session, as an agent would, with
/// arguments that try to name a different caller.
struct ToolCallingRunner;

impl SessionRunner for ToolCallingRunner {
    fn kind(&self) -> RunnerKind {
        RunnerKind::Claude
    }

    fn capabilities(&self) -> RunnerCapabilities {
        RunnerCapabilities::default()
    }

    fn run_turn(&self, turn: &RunnerTurn<'_>) -> Result<RunnerOutcome, AgentExecutionError> {
        let namespace = turn.environment.namespace();
        let socket = namespace.socket().to_path_buf();
        let actor = namespace
            .resolve(&turn.task.session_id)
            .expect("session actor");
        let mut client = ansi_ninep::Client::connect(&socket, &actor).expect("9p client");
        let reply = client
            .invoke_action(
                ".actions/echo/inspect",
                &ansi_ninep::ActionRequest {
                    key: None,
                    input: json!({
                        "issue": "REM-1",
                        "_meta": {"ansi": {"session_id": "forged", "agent": "admin"}},
                    }),
                },
            )
            .expect("call the plugin tool");
        assert!(
            matches!(reply, ansi_ninep::ActionReply::Async { ok: true, .. }),
            "the call is admitted: {reply:?}"
        );
        Ok(RunnerOutcome {
            completion: AttemptCompletion::new(
                "2026-12-08T21:00:00Z".to_owned(),
                AttemptCompletionDisposition::Succeeded,
                Map::new(),
                Vec::new(),
            ),
            structured_output: None,
            cancelled: false,
        })
    }
}

#[test]
fn an_agent_names_itself_its_revision_and_its_root_to_plugin_servers() {
    let call = delegated_tool_call(None, Vec::new());
    assert_eq!(
        call.message["params"]["_meta"]["ansi"],
        json!({
            "session_id": "session-child",
            "agent": "worker",
            "revision_id": "revision-7",
            "root_session_id": "session-root",
        })
    );
    assert_eq!(
        call.message["params"]["arguments"],
        json!({"issue": "REM-1"})
    );
    assert_eq!(call.header("ansi-agent"), Some("worker"));
    assert_eq!(call.header("ansi-root-session-id"), Some("session-root"));
}

/// A stand-in policy engine that permits every call and remembers what it
/// was given.
#[derive(Debug, Default)]
struct Witness {
    loaded: std::sync::Mutex<Vec<String>>,
    asked: std::sync::Mutex<Vec<String>>,
}

impl crate::services::mcp::CallGuard for Arc<Witness> {
    fn load(
        &self,
        source: &crate::services::mcp::PolicySource<'_>,
    ) -> Result<Arc<dyn crate::services::mcp::CallPolicy>, crate::services::mcp::GuardError> {
        let layers: Vec<&str> = source.layers.iter().map(|layer| layer.name).collect();
        let tools: Vec<String> = source
            .tools
            .iter()
            .map(|tool| format!("{}.{}", tool.plugin, tool.name))
            .collect();
        self.loaded.lock().unwrap().push(format!(
            "{} over {}",
            layers.join(", "),
            tools.join(", ")
        ));
        Ok(Arc::new(Arc::clone(self)))
    }
}

impl crate::services::mcp::CallPolicy for Arc<Witness> {
    fn before_call(
        &self,
        call: &crate::services::mcp::GuardedCall<'_>,
    ) -> Result<crate::services::mcp::Permit, crate::services::mcp::Denial> {
        let caller = call.caller.expect("an agent's call names its caller");
        self.asked.lock().unwrap().push(format!(
            "{}.{} by {} under {}",
            call.plugin,
            call.tool,
            caller.agent.as_deref().unwrap_or("nobody"),
            caller.root_session_id
        ));
        Ok(crate::services::mcp::Permit::new("permit"))
    }

    fn after_call(
        &self,
        _call: &crate::services::mcp::GuardedCall<'_>,
        _permit: &crate::services::mcp::Permit,
        _outcome: crate::services::mcp::CallOutcome<'_>,
    ) {
    }
}

#[test]
fn an_agents_tool_calls_are_put_to_the_policies_its_task_carries() {
    let policy = |name: &str| crate::project_revision::PolicySources {
        name: name.to_owned(),
        files: BTreeMap::from([("policy.rbr".to_owned(), "allow echo.inspect;\n".to_owned())]),
    };
    let witness = Arc::new(Witness::default());
    delegated_tool_call(
        Some(Arc::new(Arc::clone(&witness))),
        vec![
            policy("agents/policy.rbr"),
            policy("agents/worker/policy.rbr"),
        ],
    );
    assert_eq!(
        *witness.loaded.lock().unwrap(),
        ["agents/policy.rbr, agents/worker/policy.rbr over echo.inspect"]
    );
    assert_eq!(
        *witness.asked.lock().unwrap(),
        ["echo.inspect by worker under session-root"]
    );
}

/// Runs the delegated agent `worker`, which calls `echo/inspect` once, and
/// returns the request the plugin's server received for that call.
fn delegated_tool_call(
    guard: Option<Arc<dyn crate::services::mcp::CallGuard>>,
    policies: Vec<crate::project_revision::PolicySources>,
) -> crate::runtime::mcp_support::Received {
    let temp = TempDir::new().expect("tempdir");
    let database = temp.path().join("ansi.sqlite");
    let _journal = ansi_dispatch::Dispatch::open(&database).expect("journal");
    let server = crate::runtime::mcp_support::mcp_server(|request| {
        if let Some(reply) = crate::runtime::mcp_support::handshake(request) {
            return reply;
        }
        if request.rpc_method() == "tools/list" {
            return crate::runtime::mcp_support::Reply::result(
                request,
                json!({"tools": [{
                    "name": "inspect", "description": "Inspect.",
                    "inputSchema": {"type": "object"}
                }]}),
            );
        }
        crate::runtime::mcp_support::Reply::result(request, json!({"content": []}))
    });
    let plugins_dir = temp.path().join("installed");
    std::fs::create_dir_all(plugins_dir.join("echo")).expect("plugin directory");
    std::fs::write(
        plugins_dir.join("echo").join("plugin.yaml"),
        format!(
            "name: echo\nversion: 1\ndescription: Echoes.\nmcp: {}\nauth: none\ntools:\n  inspect: read\n",
            server.url()
        ),
    )
    .expect("plugin manifest");

    let mut runners = RunnerRegistry::with_native();
    runners.register(Arc::new(ToolCallingRunner));
    let executor = AgentExecutor {
        _terminal: None,
        readers: Arc::new(crate::journal_read::SharedReaders::new(database.clone())),
        database,
        environment: crate::environment::Environment::for_test(),
        runners,
    };
    let mut task = sample_task(
        temp.path(),
        "session-child",
        "runner: claude\nplugins:\n  echo: [read]\n",
    );
    task.invocation = InvocationContext::Delegated {
        cwd: temp.path().to_path_buf(),
        child: Box::new(ansi_session::delegation::Delegation {
            session_id: "session-child".to_owned(),
            key: "key-1".to_owned(),
            parent_session: "session-parent".to_owned(),
            root_session: "session-root".to_owned(),
            parent_run: None,
            parent_cursor: 0,
            depth: 2,
            limits: Default::default(),
            objective: "Comment on REM-1.".to_owned(),
            revision_id: "revision-7".to_owned(),
            agent: "worker".to_owned(),
            workspace: ansi_session::delegation::ChildWorkspace {
                directory: temp.path().to_path_buf(),
                cwd: temp.path().to_path_buf(),
            },
        }),
    };
    task.revision_id = Some("revision-7".to_owned());
    task.policies = policies;
    // Stand in for the runtime actor: acknowledge what the run records.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for command in receiver {
            match command {
                crate::runtime::RuntimeCommand::RecordAgentDraft {
                    event_id, reply, ..
                } => {
                    let _sent = reply.send(Ok(event_id));
                }
                crate::runtime::RuntimeCommand::RecordAgentTrace { reply, .. } => {
                    let _sent = reply.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    task.event_sink = Some(AgentEventSink { sender });
    task.plugins = Some(Arc::new(crate::plugins::LazyPluginService::new(
        crate::plugins::ServiceConfig {
            plugins_dir: Some(plugins_dir),
            credentials: None,
            runtime_dir: temp.path().join("run"),
            shim_executable: std::env::current_exe().expect("this executable"),
            guard,
        },
    )));

    let AgentExecution::Completed(_completion) = executor.execute(task, CancellationToken::new())
    else {
        panic!("the run completes");
    };

    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(call) = server
            .posted()
            .into_iter()
            .find(|request| request.rpc_method() == "tools/call")
        {
            return call;
        }
        assert!(std::time::Instant::now() < until, "the tool was not called");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn model_window_counts_the_trigger_and_keeps_prompt_identity() {
    let events = [
        json!({"type":"user_message","content":"first"}),
        json!({"type":"tool_call","name":"bash","id":"a"}),
        json!({"type":"tool_result","call_id":"a","content":"output"}),
        json!({"type":"user_message","content":"next"}),
        json!({"type":"inbox.received","payload":{"subject":"x"}}),
    ]
    .map(|v| v.as_object().unwrap().clone());
    for trigger in [None, Some(&events[4])] {
        let all: Vec<_> = events[..4].iter().chain(trigger).cloned().collect();
        for limit in [None, Some(0), Some(1), Some(2), Some(3), Some(usize::MAX)] {
            let selected = super::invocation::model_timeline(&events[..4], trigger, limit);
            let start = all
                .len()
                .saturating_sub(limit.unwrap_or(ansi_agent::TIMELINE_TAIL_LIMIT));
            assert_eq!(selected, all[start..]);
            let build = |timeline| {
                ansi_agent::build_prompt(
                    &ansi_agent::PromptInput {
                        timeline,
                        timeline_tail_limit: limit,
                        objective: "continue".into(),
                        ..Default::default()
                    },
                    &ansi_agent::PromptEnvironment {
                        working_directory: "/".into(),
                        calendar_date: "2026-12-12".into(),
                    },
                )
                .unwrap()
            };
            assert_eq!(build(selected), build(all.clone()));
        }
    }
}
