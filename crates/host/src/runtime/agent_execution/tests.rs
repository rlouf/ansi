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
        let socket =
            crate::environment::namespace_socket(&turn.task.project_root.join("ansi.sqlite"))
                .expect("namespace socket");
        let actor = crate::environment::namespace_actor(
            &turn.task.project_root.join("ansi.sqlite"),
            &turn.task.session_id,
        )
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
        timeline: Vec::new(),
        context_state: ansi_agent::ContextState::default(),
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
    }
}

#[test]
fn non_native_runner_unmounts_context_and_commits_staged_events() {
    let temp = TempDir::new().expect("tempdir");
    let database = temp.path().join("ansi.sqlite");
    let environment = crate::environment::Environment::for_test(&database);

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
    let environment = crate::environment::Environment::for_test(&database);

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
    let environment = crate::environment::Environment::for_test(&database);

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
