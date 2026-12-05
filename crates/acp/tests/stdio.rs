//! Initialization needs no running host or session store.
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn standalone_initialization_uses_only_json_rpc_on_stdout() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ansi-acp"))
        .env("HOME", home.path())
        .env("ANSI_SHELL_CONTROLLER", "unused")
        .arg("--ephemeral")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let request = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}});
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["result"]["protocolVersion"], 1);
    assert!(!home.path().join(".ansi").exists());
}
