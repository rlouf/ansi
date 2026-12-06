use ansi_dispatch::Dispatch;
use ansi_dispatch::{RuntimeEventIdentity, SessionMessageIdentities, SessionMessageRequest};
use ansi_journal::DraftEvent;
use serde_json::json;

use super::*;
use ansi_interpreter::RecordedOutput;
use ansi_interpreter::{ActionSummary, CommandOutcome, InterpreterEvent};
use ansi_protocol::CapabilityId;

fn id(capability_id: &str) -> CapabilityId {
    capability_id.parse().unwrap()
}

#[test]
fn completed_answers_preserve_plain_json_and_empty_model_text() {
    for answer in ["exact answer\n", "{\"outcome\":\"failed\"}", ""] {
        let events = [terminal_event(
            "runtime.attempt.completed",
            json!({
                "result": {"stop_reason": "finished", "final_answer": answer}
            }),
        )];
        assert_eq!(completed_answer(&events), Ok(Some(answer)));
    }
}

#[test]
fn completed_answers_reject_unfinished_missing_and_oversized_output() {
    for result in [
        json!({"stop_reason": "max_model_calls", "final_answer": "partial"}),
        json!({"stop_reason": "tool_stop", "final_answer": "partial"}),
        json!({"final_answer": "partial"}),
        json!({"stop_reason": "finished"}),
        json!({"stop_reason": "finished", "final_answer": null}),
        json!({"stop_reason": "finished", "final_answer": "é".repeat(512 * 1024 + 1)}),
    ] {
        let events = [terminal_event(
            "runtime.attempt.completed",
            json!({"result": result}),
        )];
        assert!(completed_answer(&events).is_err());
    }
    assert_eq!(completed_answer(&[]), Ok(None));
}

#[test]
fn completed_answers_do_not_publish_failed_or_cancelled_run_output() {
    let completion = terminal_event(
        "runtime.attempt.completed",
        json!({
            "result": {"stop_reason": "finished", "final_answer": "candidate"}
        }),
    );
    for event_type in ["runtime.attempt.failed", "runtime.attempt.cancelled"] {
        let terminal = terminal_event(
            event_type,
            json!({
                "result": {"stop_reason": "finished", "final_answer": "must not escape"}
            }),
        );
        assert_eq!(completed_answer(&[completion.clone(), terminal]), Ok(None));
    }
}

#[test]
fn shell_replay_uses_committed_answers_while_repl_keeps_the_model_transcript() {
    let mut dispatch = Dispatch::open_in_memory().unwrap();
    let result = json!({
        "stop_reason": "finished", "final_answer": "artifact",
    });
    for (number, terminal_type) in [
        (1, "runtime.attempt.completed"),
        (2, "runtime.attempt.completed"),
        (3, "runtime.attempt.failed"),
        (4, "runtime.attempt.cancelled"),
        (5, "runtime.attempt.completed"),
    ] {
        let run = format!("run-{number}");
        let mut request = SessionMessageRequest::new(
            "review the changes",
            "interactive",
            "session-1".parse().unwrap(),
            "revision-1",
            run.parse().unwrap(),
        );
        if number != 1 {
            request = request.with_context(
                json!({
                    "mode": if number == 5 { "standalone" } else { "shell" },
                    "cwd": "/workspace",
                })
                .as_object()
                .unwrap()
                .clone(),
            );
        }
        let submitted = dispatch
            .submit_session_message(
                &request,
                SessionMessageIdentities::new(
                    RuntimeEventIdentity::new(format!("unused-{number}"), 1234).unwrap(),
                    RuntimeEventIdentity::new(format!("input-{number}"), 1234).unwrap(),
                    RuntimeEventIdentity::new(format!("available-{number}"), 1234).unwrap(),
                ),
            )
            .unwrap();
        let mut event = terminal_event(
            terminal_type,
            json!({
                "attempt_id": format!("attempt-{number}"),
                "queue_item_id": submitted.queue_item_id().as_str(),
                "event_id": submitted.event_id(),
                "result": result, "error": "provider disconnected",
            }),
        );
        event.id = format!("terminal-{number}");
        event.run_id = Some(run);
        let mut started = event.clone();
        started.id = format!("started-{number}");
        started.event_type = "runtime.attempt.started".to_owned();
        dispatch.append_trusted_event(started).unwrap();
        for (index, event_type, payload) in [
            (
                0,
                MODEL_CALL_EVENT,
                json!({"content": "Checking the workspace."}),
            ),
            (
                1,
                TOOL_STARTED_EVENT,
                json!({"name": "Bash", "capability_id": "ansi.bash", "input": {"command": "pwd"}}),
            ),
            (
                2,
                MODEL_CALL_EVENT,
                json!({"content": "uncommitted model text"}),
            ),
        ] {
            let mut output = event.clone();
            output.id = format!("output-{number}-{index}");
            output.event_type = event_type.to_owned();
            output.payload = payload.as_object().unwrap().clone();
            dispatch.append_trusted_event(output).unwrap();
        }
        dispatch.append_trusted_event(event.clone()).unwrap();
    }
    let replay = Projection::new(&dispatch)
        .turn_inspection("session-1", 2)
        .unwrap()
        .unwrap();
    assert_eq!(
        replay.output,
        [
            RecordedOutput::AssistantText("Checking the workspace.".to_owned()),
            RecordedOutput::ShellCommand("pwd".to_owned()),
            RecordedOutput::AssistantText("artifact".to_owned()),
        ]
    );
    for number in [1, 5] {
        let ordinary = Projection::new(&dispatch)
            .turn_inspection("session-1", number)
            .unwrap()
            .unwrap();
        assert!(ordinary.output.contains(&RecordedOutput::AssistantText(
            "uncommitted model text".to_owned()
        )));
    }
    assert!(
        Projection::new(&dispatch)
            .run_events("run-2")
            .unwrap()
            .iter()
            .any(|event| event.payload.get("content") == Some(&json!("uncommitted model text")))
    );
    for (number, diagnostic) in [
        (3, RecordedOutput::Error("provider disconnected".to_owned())),
        (
            4,
            RecordedOutput::Notice("The run was cancelled.".to_owned()),
        ),
    ] {
        let replay = Projection::new(&dispatch)
            .turn_inspection("session-1", number)
            .unwrap()
            .unwrap();
        assert!(replay.output.contains(&diagnostic));
        assert!(
            !replay
                .output
                .contains(&RecordedOutput::AssistantText("artifact".to_owned()))
        );
        assert!(!replay.output.contains(&RecordedOutput::AssistantText(
            "uncommitted model text".to_owned()
        )));
    }
}

fn terminal_event(event_type: &str, payload: Value) -> Event {
    let mut fields = json!({
        "attempt_id": "attempt-1", "queue_item_id": "queue-1",
        "event_id": "input-1", "target_agent": "interactive", "attempt_number": 1,
        "started_at": "2026-09-07T00:00:00Z",
    })
    .as_object()
    .unwrap()
    .clone();
    fields.extend(payload.as_object().unwrap().clone());
    Event::from_draft(
        "terminal-1",
        1234,
        DraftEvent {
            event_type: event_type.to_owned(),
            source: "test".to_owned(),
            payload: fields,
            idempotency_key: None,
            caused_by: None,
            session_id: Some("session-1".to_owned()),
            run_id: Some("run-1".to_owned()),
            turn_id: None,
        },
    )
}

#[test]
fn bash_results_become_command_results_and_edits_become_file_notices() {
    let bash = json!({
        "ok": false,
        "content": [{"type": "text", "text": "boom"}],
        "metadata": {"command": "false", "status": 1, "duration_ms": 3, "timed_out": false,
                     "stdout_truncated": false, "stderr_truncated": false},
    });
    let events = tool_finished(
        Some(&id("ansi.bash")),
        "exec_command",
        bash.as_object().unwrap(),
    );
    let [InterpreterEvent::CommandResult(result)] = events.as_slice() else {
        panic!("bash results must render as command results");
    };
    assert_eq!(result.exit_code, Some(1));

    let edit = json!({"ok": true, "metadata": {"path": "src/lib.rs"}});
    assert_eq!(
        tool_finished(
            Some(&id("ansi.patch")),
            "apply_patch",
            edit.as_object().unwrap()
        ),
        vec![InterpreterEvent::FileEdited(PathBuf::from("src/lib.rs"))]
    );
    let failed = json!({"ok": false, "error": {"code": "missing", "message": "no file"}});
    assert_eq!(
        tool_finished(Some(&id("ansi.read")), "read", failed.as_object().unwrap()),
        vec![InterpreterEvent::Error("read: no file".to_owned())]
    );
}

#[test]
fn a_call_that_resolved_to_no_capability_renders_under_the_name_the_model_used() {
    let input = json!({"command": "ls -la"}).as_object().cloned().unwrap();
    assert_eq!(
        tool_started(None, "bash", &input),
        InterpreterEvent::ActionStarted(ActionSummary::Capability {
            tool: "bash".to_owned()
        })
    );
    let result = json!({"ok": false, "error": {"code": "unknown", "message": "no such tool"}});
    assert_eq!(
        tool_finished(None, "bash", result.as_object().unwrap()),
        vec![InterpreterEvent::Error("bash: no such tool".to_owned())]
    );
}

#[test]
fn started_tools_render_as_shell_commands_or_actions() {
    let input = json!({"command": "ls -la"}).as_object().cloned().unwrap();
    assert_eq!(
        tool_started(Some(&id("ansi.bash")), "exec_command", &input),
        InterpreterEvent::ShellCommand("ls -la".to_owned())
    );
    let input = json!({"path": "README.md"}).as_object().cloned().unwrap();
    assert_eq!(
        tool_started(Some(&id("ansi.read")), "read", &input),
        InterpreterEvent::ActionStarted(ActionSummary::Read {
            path: "README.md".to_owned()
        })
    );
}

#[test]
fn bash_transport_errors_are_visible_and_finish_the_command() {
    let result = json!({"ok": false, "error": {"code": "bash-failed", "message": "workspace is already in use"}});
    let events = tool_finished(Some(&id("ansi.bash")), "bash", result.as_object().unwrap());
    let [
        InterpreterEvent::CommandResult(result),
        InterpreterEvent::Error(message),
    ] = events.as_slice()
    else {
        panic!("a shell transport error must finish the command and explain the failure");
    };
    assert_eq!(result.outcome, CommandOutcome::Failed);
    assert!(message.contains("workspace is already in use"));
}
