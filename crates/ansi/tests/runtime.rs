#[test]
fn runtime_rejects_unknown_operations() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ansi-runtime"))
        .arg("unknown")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid runtime operation"));
}
