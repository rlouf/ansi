//! Unit tests for headless Claude Code and Codex stream parsing, command
//! construction, proxy environment wiring, and external session resumption.

use std::collections::BTreeMap;
use std::path::Path;

use ansi_dispatch::Dispatch;
use ansi_journal::Event;
use ansi_manifest::parse_agent;
use serde_json::{Map, Value};
use tempfile::TempDir;

use super::*;
use crate::InvocationContext;

fn sample_task(root: &Path, frontmatter: &str, message: &str) -> AgentTask {
    let source = format!("---\n{frontmatter}---\nFollow workspace rules.\n");
    let agent = parse_agent("coder", source.as_bytes()).expect("valid agent");
    let mut payload = Map::new();
    payload.insert("message".to_owned(), Value::String(message.to_owned()));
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
            event_type: ansi_dispatch::event_types::SESSION_MESSAGE_REQUESTED.to_owned(),
            source: "human".to_owned(),
            payload,
            idempotency_key: None,
            caused_by: None,
            session_id: Some("session-1".to_owned()),
            run_id: None,
            turn_id: Some("turn-1".to_owned()),
            timestamp_ms: 1,
            cursor: None,
        },
        session_id: "session-1".to_owned(),
        run_id: "run-1".to_owned(),
        retry_policy: Default::default(),
        event_schemas: BTreeMap::new(),
        event_sink: None,
        plugins: None,
        project_config: None,
        read_only: Vec::new(),
        revision_id: None,
    }
}

#[test]
fn parses_claude_stream_json_into_session_tools_and_final_answer() {
    let stream = concat!(
        r#"{"type":"system","subtype":"init","session_id":"claude-sess-42"}"#,
        "\n",
        r#"{"type":"assistant","session_id":"claude-sess-42","message":{"content":[{"type":"thinking","thinking":"checking repo"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls /tools"}}]}}"#,
        "\n",
        r#"{"type":"user","session_id":"claude-sess-42","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"help\nlinear\n","is_error":false}]}}"#,
        "\n",
        r#"{"type":"assistant","session_id":"claude-sess-42","message":{"content":[{"type":"text","text":"All set."}]}}"#,
        "\n",
        r#"{"type":"result","subtype":"success","session_id":"claude-sess-42","is_error":false,"result":"All set.","usage":{"input_tokens":120,"output_tokens":15}}"#,
        "\n"
    );

    let parsed = parse_claude_stream(stream);
    assert_eq!(
        parsed.external_session_id.as_deref(),
        Some("claude-sess-42")
    );
    assert_eq!(parsed.final_answer, "All set.");
    assert!(parsed.error.is_none());
    assert_eq!(parsed.usage.as_ref().unwrap()["input_tokens"], 120);

    assert_eq!(parsed.steps.len(), 4);
    assert_eq!(
        parsed.steps[0],
        ProjectedStep::ReasoningDelta("checking repo".to_owned())
    );
    match &parsed.steps[1] {
        ProjectedStep::ToolStarted {
            name,
            capability_id,
            input,
        } => {
            assert_eq!(name, "Bash");
            assert_eq!(
                capability_id.as_ref().map(|c| c.as_str()),
                Some("ansi.bash")
            );
            assert_eq!(input["command"], "ls /tools");
        }
        other => panic!("expected ToolStarted, got {other:?}"),
    }
    match &parsed.steps[2] {
        ProjectedStep::ToolFinished {
            name,
            capability_id,
            ok,
            result,
        } => {
            assert_eq!(name, "Bash");
            assert_eq!(
                capability_id.as_ref().map(|c| c.as_str()),
                Some("ansi.bash")
            );
            assert!(*ok);
            assert_eq!(result["metadata"]["command"], "ls /tools");
            assert_eq!(result["content"][0]["text"], "help\nlinear\n");
        }
        other => panic!("expected ToolFinished, got {other:?}"),
    }
    assert_eq!(
        parsed.steps[3],
        ProjectedStep::TextDelta("All set.".to_owned())
    );
}

#[test]
fn parses_codex_jsonl_stream_into_thread_tools_and_final_answer() {
    let stream = concat!(
        r#"{"type":"thread.started","thread_id":"thread_abc123"}"#,
        "\n",
        r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cat /skills/help","status":"in_progress"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cat /skills/help","aggregated_output":"No skills\n","exit_code":0,"status":"completed"}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_2","type":"file_change","changes":[{"path":"src/lib.rs","kind":"update"}]}}"#,
        "\n",
        r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"Updated src/lib.rs."}}"#,
        "\n",
        r#"{"type":"turn.completed","usage":{"input_tokens":200,"output_tokens":40}}"#,
        "\n"
    );

    let parsed = parse_codex_stream(stream);
    assert_eq!(parsed.external_session_id.as_deref(), Some("thread_abc123"));
    assert_eq!(parsed.final_answer, "Updated src/lib.rs.");
    assert!(parsed.error.is_none());
    assert_eq!(parsed.usage.as_ref().unwrap()["output_tokens"], 40);
    // command started + command finished + file_change started + file_change finished + text
    assert_eq!(parsed.steps.len(), 5);
}

#[test]
fn claude_and_codex_commands_include_proxy_wiring_and_resume_flags() {
    let temp = TempDir::new().expect("tempdir");

    let claude_task = sample_task(
        temp.path(),
        "runner: claude\nmodel: claude-sonnet-4-5\n",
        "Fix the bug",
    );
    let claude_turn1 = build_claude_command(
        &claude_task,
        Some("export PATH=\"/agent/bin:$PATH\"; "),
        None,
        "Fix the bug",
        "System note",
    );
    assert!(claude_turn1.contains("ANTHROPIC_BASE_URL=\"${ANSI_LLM_PROXY_URL}/anthropic\""));
    assert!(claude_turn1.contains("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1"));
    assert!(claude_turn1.contains("'--dangerously-skip-permissions'"));
    assert!(claude_turn1.contains("'--model' 'claude-sonnet-4-5'"));
    assert!(!claude_turn1.contains("'--resume'"));

    let claude_turn2 = build_claude_command(
        &claude_task,
        None,
        Some("claude-sess-42"),
        "Run tests",
        "System note",
    );
    assert!(claude_turn2.contains("'--resume' 'claude-sess-42'"));

    let codex_task = sample_task(temp.path(), "runner: codex\nmodel: o3\n", "Fix the bug");
    let codex_turn1 = build_codex_command(&codex_task, None, None, "Fix the bug", "System note");
    assert!(codex_turn1.contains("OPENAI_BASE_URL=\"${ANSI_LLM_PROXY_URL}/"));
    assert!(codex_turn1.contains("model_provider=\"ansi\""));
    assert!(codex_turn1.contains("supports_websockets=false"));
    assert!(codex_turn1.contains("'exec' '--json' '--dangerously-bypass-approvals-and-sandbox'"));
    assert!(codex_turn1.contains("'--model' 'o3'"));

    let codex_turn2 = build_codex_command(
        &codex_task,
        None,
        Some("thread_abc123"),
        "Run tests",
        "System note",
    );
    assert!(codex_turn2.contains("'exec' 'resume' 'thread_abc123' '--json'"));
}

#[test]
fn lookup_external_session_reads_most_recent_binding_for_runner() {
    let temp = TempDir::new().expect("tempdir");
    let database = temp.path().join("ansi.sqlite");
    let mut dispatch = Dispatch::open(&database).expect("open dispatch");
    for (id, runner, ext_id) in [
        ("ev-1", "claude", "claude-1"),
        ("ev-2", "codex", "thread-1"),
        ("ev-3", "claude", "claude-2"),
    ] {
        let mut payload = Map::new();
        payload.insert("runner".to_owned(), Value::String(runner.to_owned()));
        payload.insert(
            "external_session_id".to_owned(),
            Value::String(ext_id.to_owned()),
        );
        dispatch
            .append_trusted_event(Event {
                id: id.to_owned(),
                event_type: EXTERNAL_SESSION_BOUND.to_owned(),
                source: "agent:coder".to_owned(),
                payload,
                idempotency_key: None,
                caused_by: None,
                session_id: Some("session-1".to_owned()),
                run_id: Some("run-1".to_owned()),
                turn_id: None,
                timestamp_ms: 1,
                cursor: None,
            })
            .expect("append event");
    }
    drop(dispatch);

    let readers = crate::journal_read::SharedReaders::new(database);
    assert_eq!(
        lookup_external_session(&readers, "session-1", "claude").as_deref(),
        Some("claude-2")
    );
    assert_eq!(
        lookup_external_session(&readers, "session-1", "codex").as_deref(),
        Some("thread-1")
    );
    assert_eq!(
        lookup_external_session(&readers, "session-2", "claude"),
        None
    );
}
