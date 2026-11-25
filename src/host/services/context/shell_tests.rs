//! Exercises the VM `context` shell helper script (`crates/shell/src/context.sh`)
//! via `tests/context_interface.sh` against a live 9P-served `ContextView`.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::thread;

use ansi_agent::{AgentInvocation, PromptEnvironment, PromptTransform};
use ansi_ninep::Client;
use serde_json::{Map, Value, json};
use tempfile::TempDir;

use crate::host::services::namespace::Namespace;

#[test]
fn context_shell_helper_interface_passes_against_live_context_view() {
    let temp = TempDir::new().unwrap();
    let bin_dir = temp.path().join("bin");
    let ctx_dir = temp.path().join("context");
    let objects_dir = ctx_dir.join("objects");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&objects_dir).unwrap();

    let helper_path = bin_dir.join("context");
    std::fs::write(
        &helper_path,
        include_str!("../../../../crates/shell/src/context.sh"),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&helper_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&helper_path, perms).unwrap();

    let namespace = Namespace::shared(&temp.path().join("ansi.sqlite")).unwrap();
    let session = "shell-helper-session";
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
        objective: "Run helper interface checks".to_owned(),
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

    let mut initial_client = Client::connect(&socket, &binding).unwrap();
    std::fs::write(
        ctx_dir.join("current.json"),
        initial_client.read("context/current.json").unwrap(),
    )
    .unwrap();
    std::fs::write(
        ctx_dir.join("pins.json"),
        initial_client.read("context/pins.json").unwrap(),
    )
    .unwrap();
    let current: Value =
        serde_json::from_slice(&std::fs::read(ctx_dir.join("current.json")).unwrap()).unwrap();
    for comp in current["components"].as_array().unwrap() {
        if let Some(id) = comp["object_id"].as_str()
            && let Ok(bytes) = initial_client.read(&format!("context/objects/{id}"))
        {
            std::fs::write(objects_dir.join(id), bytes).unwrap();
        }
    }

    let pty = nix::pty::openpty(None, None).unwrap();
    let mut termios = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
    nix::sys::termios::cfmakeraw(&mut termios);
    nix::sys::termios::tcsetattr(&pty.slave, nix::sys::termios::SetArg::TCSANOW, &termios).unwrap();
    let slave_path = nix::unistd::ttyname(&pty.slave).unwrap();
    std::os::unix::fs::symlink(&slave_path, ctx_dir.join("ctl")).unwrap();

    let mut master_write = std::fs::File::from(pty.master);
    let master_read = master_write.try_clone().unwrap();
    let ctx_dir_bg = ctx_dir.clone();
    let objects_dir_bg = objects_dir.clone();

    let bridge = thread::spawn(move || {
        let mut client = Client::connect(&socket, &binding).unwrap();
        let mut reader = BufReader::new(master_read);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let reply = match client.call("context/ctl", line.as_bytes()) {
                Ok(bytes) => {
                    std::fs::write(
                        ctx_dir_bg.join("current.json"),
                        client.read("context/current.json").unwrap(),
                    )
                    .unwrap();
                    std::fs::write(
                        ctx_dir_bg.join("pins.json"),
                        client.read("context/pins.json").unwrap(),
                    )
                    .unwrap();
                    if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes)
                        && let Some(id) = parsed["object_id"].as_str()
                        && let Ok(obj) = client.read(&format!("context/objects/{id}"))
                    {
                        std::fs::write(objects_dir_bg.join(id), obj).unwrap();
                    }
                    bytes
                }
                Err(error) => super::super::super::documents::line(&json!({
                    "ok": false,
                    "error": error.to_string(),
                })),
            };
            if master_write.write_all(&reply).is_err() || master_write.flush().is_err() {
                break;
            }
            line.clear();
        }
    });

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned())
    );
    let output = Command::new("bash")
        .arg("-c")
        .arg(include_str!("../../../../tests/context_interface.sh"))
        .env("PATH", path_env)
        .env("ANSI_CONTEXT_DIR", &ctx_dir)
        .output()
        .unwrap();

    drop(pty.slave);
    let _joined = bridge.join();

    assert!(
        output.status.success(),
        "context_interface.sh failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
