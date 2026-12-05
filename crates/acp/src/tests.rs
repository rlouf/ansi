//! Unit tests for ACP v1 JSON-RPC framing, prompt extraction, and event translation.

use serde_json::json;

use ansi_interpreter::{
    ActionSummary, CommandOutcome, CommandResult, InterpreterEvent, RecordedOutput, TurnInspection,
    TurnOutcome,
};

use super::protocol::{
    ACP_PROTOCOL_VERSION, ERR_INVALID_REQUEST, ERR_PARSE, InitializeParams, TurnTranslator,
    error_response, extract_prompt_text, initialize_result, ok_response, parse_message,
    session_update,
};

#[test]
fn parse_message_handles_requests_notifications_and_errors() {
    let request = parse_message(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
        .expect("valid request");
    assert_eq!(request.id, Some(json!(1)));
    assert_eq!(request.method, "initialize");

    let notification =
        parse_message(r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s1"}}"#)
            .expect("valid notification");
    assert_eq!(notification.id, None);
    assert_eq!(notification.method, "session/cancel");

    let (_, code, _) = parse_message("{not json").unwrap_err();
    assert_eq!(code, ERR_PARSE);

    let (_, code, _) =
        parse_message(r#"{"jsonrpc":"1.0","id":2,"method":"initialize"}"#).unwrap_err();
    assert_eq!(code, ERR_INVALID_REQUEST);

    let (_, code, _) =
        parse_message(r#"{"jsonrpc":"2.0","id":null,"method":"initialize"}"#).unwrap_err();
    assert_eq!(code, ERR_INVALID_REQUEST);
}

#[test]
fn initialize_negotiates_v1_and_declares_capabilities() {
    let numeric = initialize_result(&InitializeParams {
        protocol_version: Some(json!(1)),
    })
    .expect("v1 integer");
    assert_eq!(numeric["protocolVersion"], ACP_PROTOCOL_VERSION);
    assert_eq!(numeric["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        numeric["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    assert!(numeric["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
    assert_eq!(numeric["agentInfo"]["name"], "ansi");

    let string_v1 = initialize_result(&InitializeParams {
        protocol_version: Some(json!("1")),
    })
    .expect("v1 string");
    assert_eq!(string_v1["protocolVersion"], ACP_PROTOCOL_VERSION);

    let unsupported = initialize_result(&InitializeParams {
        protocol_version: Some(json!(99)),
    })
    .unwrap_err();
    assert!(unsupported.contains("unsupported ACP protocolVersion"));
}

#[test]
fn extract_prompt_text_combines_text_embedded_context_and_links() {
    let text = extract_prompt_text(&[
        json!({"type": "text", "text": "Review this file."}),
        json!({
            "type": "resource",
            "resource": {
                "uri": "file:///workspace/src/lib.rs",
                "text": "pub fn ok() -> bool { true }"
            }
        }),
        json!({
            "type": "resource_link",
            "uri": "file:///workspace/README.md",
            "name": "README"
        }),
    ])
    .expect("combined prompt");

    assert!(text.contains("Review this file."));
    assert!(text.contains("[Context: file:///workspace/src/lib.rs]"));
    assert!(text.contains("pub fn ok() -> bool { true }"));
    assert!(text.contains("[Reference: README (file:///workspace/README.md)]"));

    assert!(extract_prompt_text(&[]).is_err());
    assert!(extract_prompt_text(&[json!({"type": "image", "data": "abc"})]).is_err());
}

#[test]
fn translator_streams_thoughts_deduplicates_text_and_tracks_tool_calls() {
    let mut translator = TurnTranslator::default();

    let thought = translator.translate(&InterpreterEvent::ReasoningDelta("checking tests".into()));
    assert_eq!(thought.len(), 1);
    assert_eq!(thought[0]["sessionUpdate"], "agent_thought_chunk");
    assert_eq!(thought[0]["content"]["text"], "checking tests");

    let delta = translator.translate(&InterpreterEvent::AssistantDelta("Let me run ".into()));
    assert_eq!(delta[0]["sessionUpdate"], "agent_message_chunk");
    assert_eq!(delta[0]["content"]["text"], "Let me run ");

    // Already streamed via deltas -> AssistantText must not duplicate.
    assert!(
        translator
            .translate(&InterpreterEvent::AssistantText("Let me run ".into()))
            .is_empty()
    );

    // Tool call resets streamed flag and emits tool_call.
    let started = translator.translate(&InterpreterEvent::ShellCommand("cargo test".into()));
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["sessionUpdate"], "tool_call");
    assert_eq!(started[0]["kind"], "execute");
    assert_eq!(started[0]["status"], "in_progress");
    assert_eq!(started[0]["rawInput"]["command"], "cargo test");
    let call_id = started[0]["toolCallId"].as_str().unwrap().to_owned();

    let finished = translator.translate(&InterpreterEvent::CommandResult(CommandResult {
        outcome: CommandOutcome::Succeeded,
        exit_code: Some(0),
        duration_millis: 42,
        captured_lines: 1,
        capture_truncated: false,
        excerpt: vec!["ok".into()],
    }));
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0]["sessionUpdate"], "tool_call_update");
    assert_eq!(finished[0]["toolCallId"], call_id);
    assert_eq!(finished[0]["status"], "completed");
    assert_eq!(finished[0]["rawOutput"]["exitCode"], 0);

    // Final non-streamed text after tool call IS emitted.
    let final_msg = translator.translate(&InterpreterEvent::AssistantText("All green.".into()));
    assert_eq!(final_msg.len(), 1);
    assert_eq!(final_msg[0]["sessionUpdate"], "agent_message_chunk");
    assert_eq!(final_msg[0]["content"]["text"], "All green.");

    translator.translate(&InterpreterEvent::TurnFinished {
        turn: 1,
        outcome: TurnOutcome::Succeeded,
        steps: 2,
        elapsed_millis: 100,
    });
    assert_eq!(translator.stop_reason().unwrap(), "end_turn");
}

#[test]
fn translator_maps_cancellation_budget_and_failures() {
    let mut cancelled = TurnTranslator::default();
    cancelled.translate(&InterpreterEvent::TurnFinished {
        turn: 1,
        outcome: TurnOutcome::Cancelled,
        steps: 0,
        elapsed_millis: 5,
    });
    assert_eq!(cancelled.stop_reason().unwrap(), "cancelled");

    let mut budgeted = TurnTranslator::default();
    budgeted.translate(&InterpreterEvent::Error(
        ansi_frontend::projection::MODEL_CALL_LIMIT.into(),
    ));
    budgeted.translate(&InterpreterEvent::TurnFinished {
        turn: 1,
        outcome: TurnOutcome::Failed,
        steps: 3,
        elapsed_millis: 10,
    });
    assert_eq!(budgeted.stop_reason().unwrap(), "max_turn_requests");

    let mut failed = TurnTranslator::default();
    failed.translate(&InterpreterEvent::ActionStarted(ActionSummary::Read {
        path: "Cargo.toml".into(),
    }));
    let err_updates = failed.translate(&InterpreterEvent::Error("permission denied".into()));
    assert_eq!(err_updates.len(), 1);
    assert_eq!(err_updates[0]["sessionUpdate"], "tool_call_update");
    assert_eq!(err_updates[0]["status"], "failed");
    failed.translate(&InterpreterEvent::TurnFinished {
        turn: 1,
        outcome: TurnOutcome::Failed,
        steps: 1,
        elapsed_millis: 10,
    });
    assert_eq!(failed.stop_reason().unwrap_err(), "permission denied");
}

#[test]
fn replay_turn_emits_user_tool_and_assistant_updates() {
    let mut translator = TurnTranslator::default();
    let inspection = TurnInspection {
        turn: 1,
        input: "Check status".into(),
        output: vec![
            RecordedOutput::ShellCommand("git status".into()),
            RecordedOutput::CommandResult(CommandResult {
                outcome: CommandOutcome::Succeeded,
                exit_code: Some(0),
                duration_millis: 12,
                captured_lines: 1,
                capture_truncated: false,
                excerpt: vec!["clean".into()],
            }),
            RecordedOutput::AssistantText("Working tree is clean.".into()),
        ],
    };
    let updates = translator.replay_turn(&inspection);
    assert_eq!(updates.len(), 4);
    assert_eq!(updates[0]["sessionUpdate"], "user_message_chunk");
    assert_eq!(updates[0]["content"]["text"], "Check status");
    assert_eq!(updates[1]["sessionUpdate"], "tool_call");
    assert_eq!(updates[2]["sessionUpdate"], "tool_call_update");
    assert_eq!(updates[3]["sessionUpdate"], "agent_message_chunk");
    assert_eq!(updates[3]["content"]["text"], "Working tree is clean.");

    let wrapped = session_update("sess-1", updates[0].clone());
    assert_eq!(wrapped["method"], "session/update");
    assert_eq!(wrapped["params"]["sessionId"], "sess-1");
    assert_eq!(ok_response(json!(7), json!({}))["id"], 7);
    assert_eq!(
        error_response(Some(json!(7)), -32601, "nope")["error"]["code"],
        -32601
    );
}
