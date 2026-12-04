//! Exercises `/context/{status,pins,compact,restore,pin,unpin}` directly via
//! `ansi_ninep::invoke::run_invoke` against a live 9P-served `ContextView`.

use ansi_agent::{AgentInvocation, PromptEnvironment, PromptTransform};
use ansi_ninep::Client;
use ansi_ninep::action::cli::exit_code;
use ansi_ninep::invoke::{InvokeTransport, run_invoke};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::services::namespace::Namespace;

#[test]
fn context_executable_commands_and_views_work_end_to_end() {
    let temp = TempDir::new().unwrap();
    let namespace = Namespace::shared(&temp.path().join("ansi.sqlite")).unwrap();
    let session = "context-commands-session";
    let binding = namespace.binding(session).unwrap();
    let socket = namespace.server.socket().to_path_buf();
    let timeline: Vec<Map<String, Value>> = vec![
        serde_json::from_value(json!({
            "id": "e1",
            "type": "user_message",
            "content": "Initial question",
        }))
        .unwrap(),
        serde_json::from_value(json!({
            "id": "e2",
            "type": "model",
            "content": "",
            "tool_calls": [{
                "id": "call-shell-1",
                "type": "function",
                "function": {"name": "bash", "arguments": "{\"command\":\"uname -a\"}"},
            }],
        }))
        .unwrap(),
        serde_json::from_value(json!({
            "id": "e3",
            "type": "tool_result",
            "tool_call_id": "call-shell-1",
            "name": "bash",
            "status": "completed",
            "result": {"ok": true, "content": [{"type": "text", "text": "Linux ansi-vm"}]},
        }))
        .unwrap(),
    ];
    let invocation = AgentInvocation {
        objective: "Run context tool checks".to_owned(),
        timeline: timeline.clone(),
        system_prompt: Some("You are a concise assistant.".to_owned()),
        allowed_capabilities: vec!["ansi.bash".parse().unwrap()],
        runtime_controls: ansi_agent::RuntimeControls::Disabled,
        model_name: Some("test-model".to_owned()),
        model_api: Some("chat-completions".to_owned()),
        session_id: Some(session.to_owned()),
        run_id: Some("run-sh".to_owned()),
        turn_id: Some("turn-sh".to_owned()),
        environment: PromptEnvironment {
            working_directory: "/workspace".to_owned(),
            calendar_date: "2026-11-25".to_owned(),
        },
        prompt_transform: PromptTransform::None,
        ..AgentInvocation::default()
    };
    let input = ansi_agent::PromptInput {
        objective: invocation.objective.clone(),
        timeline,
        system: invocation.system_prompt.clone(),
        context: "Reference note".to_owned(),
        ..ansi_agent::PromptInput::default()
    };
    let prompt = ansi_agent::build_prompt(&input, &invocation.environment).unwrap();
    namespace
        .publish_context(session, &prompt, &invocation)
        .unwrap();

    let mut client = Client::connect(&socket, &binding).unwrap();

    // Read-only TSV views replace `context status` and `context pins`.
    let status_out = String::from_utf8(client.read("context/status").unwrap()).unwrap();
    assert!(status_out.contains("prompt: "), "{status_out}");
    assert!(status_out.contains("OBJECT_ID"), "{status_out}");
    let pins_out = String::from_utf8(client.read("context/pins").unwrap()).unwrap();
    assert!(pins_out.contains("harness"), "{pins_out}");

    // Executable stubs live directly under /context/.
    for name in ["compact", "restore", "pin", "unpin"] {
        let mode = client.mode(&format!("context/{name}")).unwrap();
        assert_eq!(mode & 0o777, 0o555, "context/{name} must be executable");
    }

    let current: Value =
        serde_json::from_slice(&client.read("context/current.json").unwrap()).unwrap();
    let pins: Value = serde_json::from_slice(&client.read("context/pins.json").unwrap()).unwrap();
    let harness_id = pins["pins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["created_by"] == "harness")
        .unwrap()["component_object_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let hist_user_id = current["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "user_message" && c["data"]["objective"].is_null())
        .unwrap()["object_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let asst_id = current["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "assistant_message" && !c["message"]["tool_calls"].is_null())
        .unwrap()["object_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tool_id = current["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "tool_result")
        .unwrap()["object_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let transport = InvokeTransport::NinepSocket {
        socket,
        actor: binding,
    };
    let invoke = |args: &[&str], stdin_bytes: &[u8]| -> (u8, String, String) {
        let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut stdin = stdin_bytes;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let code = run_invoke(&transport, &argv, &mut stdin, &mut stdout, &mut stderr);
        (
            code,
            String::from_utf8(stdout).unwrap(),
            String::from_utf8(stderr).unwrap(),
        )
    };

    // --help renders /context/compact usage cleanly.
    let (code, out, err) = invoke(&["/context/compact", "--help"], b"");
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    assert!(out.contains("Usage: /context/compact"), "{out}");

    // Usage / schema validation errors exit 2.
    let (code, _, _) = invoke(&["/context/compact"], b"");
    assert_eq!(code, exit_code::USAGE);
    let (code, _, _) = invoke(&["/context/restore"], b"");
    assert_eq!(code, exit_code::USAGE);

    // Refusals (harness-pinned compact / unpin) exit 3 with clear diagnostics.
    let (code, _, err) = invoke(
        &[
            "/context/compact",
            "--components",
            &harness_id,
            "--summary",
            "nope",
        ],
        b"",
    );
    assert_eq!(code, exit_code::REFUSED);
    assert!(err.to_lowercase().contains("harness-pinned"), "{err}");

    let (code, _, err) = invoke(&["/context/unpin", "--object-id", &harness_id], b"");
    assert_eq!(code, exit_code::REFUSED);
    assert!(err.to_lowercase().contains("harness-pinned"), "{err}");

    // Pin and unpin an agent-chosen component.
    let (code, out, err) = invoke(
        &[
            "/context/pin",
            "--object-id",
            &hist_user_id,
            "--reason",
            "Keep initial request",
        ],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    let pin_reply: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(pin_reply["ok"], true);
    assert_eq!(pin_reply["op"], "pin");
    assert_eq!(pin_reply["object_id"], hist_user_id);

    let pins_after = String::from_utf8(client.read("context/pins").unwrap()).unwrap();
    assert!(pins_after.contains(&hist_user_id), "{pins_after}");

    // Agent-pinned component cannot be compacted until unpinned.
    let (code, _, err) = invoke(
        &[
            "/context/compact",
            "--components",
            &hist_user_id,
            "--summary",
            "blocked",
        ],
        b"",
    );
    assert_eq!(code, exit_code::REFUSED);
    assert!(err.to_lowercase().contains("pinned"), "{err}");

    let (code, out, err) = invoke(&["/context/unpin", "--object-id", &hist_user_id], b"");
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    let unpin_reply: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(unpin_reply["ok"], true);

    // Compact an inline tool exchange, page in elided bytes, then compact via --ansi-input -.
    let (code, out, err) = invoke(
        &[
            "/context/compact",
            "--components",
            &asst_id,
            "--components",
            &tool_id,
            "--summary",
            "Ran diagnostic command.",
        ],
        b"",
    );
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    let compact_reply: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(compact_reply["ok"], true);
    let sum_id = compact_reply["object_id"].as_str().unwrap().to_owned();

    let paged_tool: Value =
        serde_json::from_slice(&client.read(&format!("context/objects/{tool_id}")).unwrap())
            .unwrap();
    assert_eq!(paged_tool["kind"], "tool_result");
    let paged_sum: Value =
        serde_json::from_slice(&client.read(&format!("context/objects/{sum_id}")).unwrap())
            .unwrap();
    assert_eq!(paged_sum["kind"], "compacted_context");

    let stdin_payload = json!({
        "components": [hist_user_id],
        "summary": "Summary read from stdin"
    })
    .to_string();
    let (code, out, err) = invoke(
        &["/context/compact", "--ansi-input", "-"],
        stdin_payload.as_bytes(),
    );
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    let stdin_sum_id = serde_json::from_str::<Value>(&out).unwrap()["object_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Restore both compactions.
    let (code, out, err) = invoke(&["/context/restore", "--object-id", &stdin_sum_id], b"");
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], true);

    let (code, out, err) = invoke(&["/context/restore", "--object-id", &sum_id], b"");
    assert_eq!(code, exit_code::SUCCESS, "{err}");
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], true);
}
