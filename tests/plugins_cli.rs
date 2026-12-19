//! End-to-end CLI tests for zero-YAML plugin onboarding and maintenance:
//! `ansi plugins add`, `list`, `show [--all|--refresh]`, `configure`, `doctor`,
//! and top-level `ansi doctor` plugin checks.

mod support;

use std::fs;
use std::io::Write as _;
use std::process::{Command, Output, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use serde_json::{Value, json};
use support::mcp::{FakeMcpServer, Received, Reply};
use tempfile::TempDir;

const STDIO_MCP_SCRIPT: &str = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        result = {
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {
                "name": "Local Calc",
                "version": "1.0.0",
                "title": "Local calculator tools over stdio."
            },
        }
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        result = {
            "tools": [
                {
                    "name": "list_formulas",
                    "description": "List available calculator formulas.",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": True},
                },
                {
                    "name": "save_formula",
                    "description": "Save a named formula.",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": False, "destructiveHint": False},
                },
                {
                    "name": "delete_formula",
                    "description": "Delete a saved formula permanently.",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": False, "destructiveHint": True},
                },
            ]
        }
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg_id, "result": result}) + "\n")
    sys.stdout.flush()
"#;

fn ansi_cmd(home: &TempDir, workspace: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ansi"));
    cmd.current_dir(workspace.path())
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", home.path().join(".local/state"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env(
            "ANSI_SHELL_CONTROLLER",
            env!("CARGO_BIN_EXE_ansi-test-shell-controller"),
        )
        .env_remove("ANSI_SESSION")
        .env_remove("ANSI_SESSION_STORE")
        .env_remove("CODEX_HOME")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::null());
    cmd
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn start_notes_mcp(drop_create_note: Arc<AtomicBool>) -> FakeMcpServer {
    FakeMcpServer::start(move |request: &Received| {
        if request.path != "/mcp" {
            return Reply::empty(404);
        }
        match request.method.as_str() {
            "GET" => Reply::empty(405),
            "DELETE" => Reply::empty(200),
            "POST" => match request.rpc_method() {
                "initialize" => Reply::result(
                    request,
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {
                            "name": "notes-mcp",
                            "version": "1.0",
                            "description": "Workspace notes server.\nExtra line ignored in tables."
                        },
                    }),
                ),
                "notifications/initialized" => Reply::accepted(),
                "tools/list" => {
                    let mut tools = vec![
                        json!({
                            "name": "list_notes",
                            "description": "List notes in the workspace.",
                            "inputSchema": {"type": "object"},
                            "annotations": {"readOnlyHint": true},
                        }),
                        json!({
                            "name": "share_note",
                            "description": "Share a note externally.",
                            "inputSchema": {"type": "object"},
                        }),
                        json!({
                            "name": "delete_note",
                            "description": "Permanently delete a note.",
                            "inputSchema": {"type": "object"},
                            "annotations": {"readOnlyHint": false, "destructiveHint": true},
                        }),
                    ];
                    if !drop_create_note.load(Ordering::Relaxed) {
                        tools.push(json!({
                            "name": "create_note",
                            "description": "Create a new note.",
                            "inputSchema": {"type": "object"},
                            "annotations": {"readOnlyHint": false, "destructiveHint": false},
                        }));
                    }
                    Reply::result(request, json!({"tools": tools}))
                }
                other => panic!("unexpected RPC method {other}"),
            },
            other => panic!("unexpected HTTP method {other}"),
        }
    })
}

#[test]
fn plugins_add_list_show_configure_and_doctor_work_end_to_end_without_editing_yaml() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let drop_create_note = Arc::new(AtomicBool::new(false));
    let server = start_notes_mcp(Arc::clone(&drop_create_note));

    // 1. Add unauthenticated HTTP MCP with inferred name & default read-only tool selection.
    let add = ansi_cmd(&home, &workspace)
        .args(["plugins", "add", &server.url(), "--yes"])
        .output()
        .unwrap();
    assert!(add.status.success(), "stderr: {}", stderr_of(&add));
    let add_out = stdout_of(&add);
    assert!(
        add_out.contains("Added notes-mcp (1 of 4 tools enabled)"),
        "{add_out}"
    );
    let manifest_path = home.path().join(".ansi/plugins/notes-mcp/plugin.yaml");
    assert!(manifest_path.is_file());
    let manifest_yaml = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest_yaml.contains("auth: none"), "{manifest_yaml}");
    assert!(
        manifest_yaml.contains("list_notes: read"),
        "{manifest_yaml}"
    );
    assert!(
        !manifest_yaml.contains("delete_note"),
        "read-only default must exclude destructive tools:\n{manifest_yaml}"
    );

    // Cache file lives under ~/.ansi/cache/plugins/, NOT inside ~/.ansi/plugins/notes-mcp/.
    assert!(
        home.path()
            .join(".ansi/cache/plugins/notes-mcp.json")
            .is_file()
    );
    assert!(
        !home
            .path()
            .join(".ansi/plugins/notes-mcp/notes-mcp.json")
            .exists()
    );

    // 2. `ansi plugins list` shows aligned columns + auth status + tool counts.
    let list = ansi_cmd(&home, &workspace)
        .args(["plugins", "list"])
        .output()
        .unwrap();
    assert!(list.status.success(), "{}", stderr_of(&list));
    let list_text = stdout_of(&list);
    assert!(
        list_text.contains("NAME") && list_text.contains("AUTH") && list_text.contains("TOOLS"),
        "{list_text}"
    );
    assert!(
        list_text.contains("notes-mcp") && list_text.contains("no auth"),
        "{list_text}"
    );

    let list_json: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(list_json[0]["name"], "notes-mcp");
    assert_eq!(list_json[0]["auth_status"], "no_auth");
    assert_eq!(list_json[0]["auth_ok"], true);
    assert_eq!(list_json[0]["tools_count"], 1);

    // 3. `ansi plugins show notes-mcp` prints TOOL, PERMISSION, and cached DESCRIPTION.
    let show = ansi_cmd(&home, &workspace)
        .args(["plugins", "show", "notes-mcp"])
        .output()
        .unwrap();
    assert!(show.status.success(), "{}", stderr_of(&show));
    let show_text = stdout_of(&show);
    assert!(
        show_text.contains("TOOL")
            && show_text.contains("PERMISSION")
            && show_text.contains("DESCRIPTION"),
        "{show_text}"
    );
    assert!(show_text.contains("list_notes"), "{show_text}");
    assert!(show_text.contains("read"), "{show_text}");
    assert!(
        show_text.contains("List notes in the workspace."),
        "{show_text}"
    );

    // 4. `ansi plugins show notes-mcp --all` also lists disabled remote tools with suggested permissions.
    let show_all = ansi_cmd(&home, &workspace)
        .args(["plugins", "show", "notes-mcp", "--all"])
        .output()
        .unwrap();
    assert!(show_all.status.success(), "{}", stderr_of(&show_all));
    let show_all_text = stdout_of(&show_all);
    assert!(
        show_all_text.contains("available (3 disabled"),
        "{show_all_text}"
    );
    assert!(
        show_all_text.contains("create_note") && show_all_text.contains("Create a new note."),
        "{show_all_text}"
    );
    assert!(
        show_all_text.contains("delete_note") && show_all_text.contains("destructive"),
        "{show_all_text}"
    );
    assert!(
        show_all_text.contains("share_note") && show_all_text.contains("sensitive"),
        "{show_all_text}"
    );

    // 5. `ansi plugins configure` updates tools & headers without touching YAML manually.
    let configure = ansi_cmd(&home, &workspace)
        .args([
            "plugins",
            "configure",
            "notes-mcp",
            "--allow",
            "create_note:write",
            "--allow",
            "delete_note",
            "--header",
            "X-Workspace=demo",
        ])
        .output()
        .unwrap();
    assert!(configure.status.success(), "{}", stderr_of(&configure));
    let show_json: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "show", "notes-mcp", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(show_json["headers"], json!(["x-workspace"]));
    let tool_entries = show_json["tools"].as_array().unwrap();
    assert_eq!(tool_entries.len(), 3);
    assert!(
        tool_entries
            .iter()
            .any(|t| t["tool"] == "delete_note" && t["permission"] == "destructive")
    );
    assert!(
        tool_entries
            .iter()
            .any(|t| t["tool"] == "create_note" && t["permission"] == "write")
    );

    // 6. `ansi plugins doctor --json` passes while all enabled tools exist on server.
    let doctor_ok = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor", "--json"])
        .output()
        .unwrap();
    assert!(doctor_ok.status.success(), "{}", stderr_of(&doctor_ok));
    let doctor_doc: Value = serde_json::from_str(&stdout_of(&doctor_ok)).unwrap();
    assert_eq!(doctor_doc["ok"], true);
    assert_eq!(doctor_doc["plugins"][0]["enabled_tools"], 3);
    assert_eq!(doctor_doc["plugins"][0]["remote_tools"], 4);
    assert!(doctor_doc["plugins"][0]["latency_ms"].is_number());

    // 7. Simulate remote tool removal -> `doctor` detects drift & suggests `--prune`.
    drop_create_note.store(true, Ordering::Relaxed);
    let doctor_drift = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor"])
        .output()
        .unwrap();
    assert!(!doctor_drift.status.success());
    let drift_text = stdout_of(&doctor_drift);
    assert!(drift_text.contains("create_note"), "{drift_text}");
    assert!(
        drift_text.contains("ansi plugins configure notes-mcp --prune"),
        "{drift_text}"
    );

    // `show --all` also flags the missing tool cleanly.
    let show_missing = ansi_cmd(&home, &workspace)
        .args(["plugins", "show", "notes-mcp", "--all"])
        .output()
        .unwrap();
    assert!(show_missing.status.success());
    assert!(
        stdout_of(&show_missing).contains("missing on server"),
        "{}",
        stdout_of(&show_missing)
    );

    // 8. `ansi plugins configure notes-mcp --prune` cleans up the stale tool and restores health.
    let prune = ansi_cmd(&home, &workspace)
        .args(["plugins", "configure", "notes-mcp", "--prune"])
        .output()
        .unwrap();
    assert!(prune.status.success(), "{}", stderr_of(&prune));
    assert!(
        stdout_of(&prune).contains("pruned stale tool(s): create_note"),
        "{}",
        stdout_of(&prune)
    );

    let doctor_recovered = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor"])
        .output()
        .unwrap();
    assert!(
        doctor_recovered.status.success(),
        "{}",
        stdout_of(&doctor_recovered)
    );
}

#[test]
fn plugins_add_handles_bearer_auto_detect_and_header_auth_without_storing_secrets_in_yaml() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();

    let bearer_server = FakeMcpServer::start(|request: &Received| {
        if request.path != "/mcp" {
            return Reply::empty(404);
        }
        if request.bearer() != Some("Bearer top-secret-token") {
            return Reply::empty(401);
        }
        match request.method.as_str() {
            "GET" => Reply::empty(405),
            "DELETE" => Reply::empty(200),
            "POST" => match request.rpc_method() {
                "initialize" => Reply::result(
                    request,
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "Bearer API", "version": "1"},
                    }),
                ),
                "notifications/initialized" => Reply::accepted(),
                "tools/list" => Reply::result(
                    request,
                    json!({"tools": [{
                        "name": "get_status",
                        "description": "Fetch service status.",
                        "inputSchema": {"type": "object"},
                        "annotations": {"readOnlyHint": true},
                    }]}),
                ),
                other => panic!("unexpected RPC {other}"),
            },
            other => panic!("unexpected method {other}"),
        }
    });

    // Pipe bearer token over --token-stdin; --auth defaults to auto and detects bearer.
    let mut child = ansi_cmd(&home, &workspace)
        .args([
            "plugins",
            "add",
            "secret-api",
            &bearer_server.url(),
            "--token-stdin",
            "--all",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"top-secret-token\n")
        .unwrap();
    let add = child.wait_with_output().unwrap();
    assert!(add.status.success(), "stderr: {}", stderr_of(&add));

    // Verify token is stored in credentials store and NEVER leaked into plugin.yaml.
    let yaml =
        fs::read_to_string(home.path().join(".ansi/plugins/secret-api/plugin.yaml")).unwrap();
    assert!(yaml.contains("auth: bearer"), "{yaml}");
    assert!(!yaml.contains("top-secret-token"), "{yaml}");

    let doctor = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor", "secret-api"])
        .output()
        .unwrap();
    assert!(doctor.status.success(), "{}", stdout_of(&doctor));

    // Header auth server requiring `X-Api-Key: Key k-123`.
    let header_server = FakeMcpServer::start(|request: &Received| {
        if request.path != "/mcp" {
            return Reply::empty(404);
        }
        if request.header("x-api-key") != Some("Key k-123") {
            return Reply::empty(401);
        }
        match request.method.as_str() {
            "GET" => Reply::empty(405),
            "DELETE" => Reply::empty(200),
            "POST" => match request.rpc_method() {
                "initialize" => Reply::result(
                    request,
                    json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "Keyed", "version": "1"},
                    }),
                ),
                "notifications/initialized" => Reply::accepted(),
                "tools/list" => Reply::result(
                    request,
                    json!({"tools": [{
                        "name": "ping",
                        "description": "Ping endpoint.",
                        "inputSchema": {"type": "object"},
                    }]}),
                ),
                other => panic!("unexpected RPC {other}"),
            },
            other => panic!("unexpected method {other}"),
        }
    });

    let add_hdr = ansi_cmd(&home, &workspace)
        .args([
            "plugins",
            "add",
            "keyed-api",
            &header_server.url(),
            "--auth",
            "header",
            "--auth-header",
            "X-Api-Key",
            "--auth-prefix",
            "Key ",
            "--token",
            "k-123",
            "--read-only",
        ])
        .output()
        .unwrap();
    assert!(add_hdr.status.success(), "stderr: {}", stderr_of(&add_hdr));
    let hdr_yaml =
        fs::read_to_string(home.path().join(".ansi/plugins/keyed-api/plugin.yaml")).unwrap();
    assert!(hdr_yaml.contains("kind: header"), "{hdr_yaml}");
    assert!(hdr_yaml.contains("header: x-api-key"), "{hdr_yaml}");
    assert!(!hdr_yaml.contains("k-123"), "{hdr_yaml}");

    let doctor_hdr = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor", "keyed-api"])
        .output()
        .unwrap();
    assert!(doctor_hdr.status.success(), "{}", stdout_of(&doctor_hdr));
}

#[test]
fn plugins_add_stdio_and_top_level_ansi_doctor_reports_plugin_readiness() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let database = home.path().join(".ansi/ansi.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();

    // Add a global stdio MCP server with `--read-write` (selects read + write, skips destructive).
    let add = ansi_cmd(&home, &workspace)
        .env("CALC_TAG", "v1")
        .args([
            "plugins",
            "add",
            "local-calc",
            "--env",
            "CALC_TAG",
            "--read-write",
            "--",
            "python3",
            "-u",
            "-c",
            STDIO_MCP_SCRIPT,
        ])
        .output()
        .unwrap();
    assert!(add.status.success(), "stderr: {}", stderr_of(&add));

    let show_json: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .env("CALC_TAG", "v1")
            .args(["plugins", "show", "local-calc", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    let tools = show_json["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2, "{tools:?}");
    assert!(
        tools
            .iter()
            .any(|t| t["tool"] == "list_formulas" && t["permission"] == "read")
    );
    assert!(
        tools
            .iter()
            .any(|t| t["tool"] == "save_formula" && t["permission"] == "write")
    );

    // Live doctor passes when CALC_TAG is set, fails with actionable hint when unset.
    let doc_ok = ansi_cmd(&home, &workspace)
        .env("CALC_TAG", "v1")
        .args(["plugins", "doctor", "local-calc"])
        .output()
        .unwrap();
    assert!(doc_ok.status.success(), "{}", stdout_of(&doc_ok));

    let doc_unset = ansi_cmd(&home, &workspace)
        .env_remove("CALC_TAG")
        .args(["plugins", "doctor", "local-calc"])
        .output()
        .unwrap();
    assert!(!doc_unset.status.success());
    let unset_out = stdout_of(&doc_unset);
    assert!(unset_out.contains("CALC_TAG"), "{unset_out}");
    assert!(unset_out.contains("export CALC_TAG="), "{unset_out}");

    // Top-level `ansi doctor --json` surfaces plugin readiness (`ok` when ready, `warn` when env unset).
    let top_ok = ansi_cmd(&home, &workspace)
        .env("CALC_TAG", "v1")
        .args([
            "--session-store",
            database.to_str().unwrap(),
            "doctor",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(top_ok.status.success(), "{}", stderr_of(&top_ok));
    let top_ok_json: Value = serde_json::from_str(&stdout_of(&top_ok)).unwrap();
    let plugins_check = top_ok_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "plugins")
        .expect("plugins check in ansi doctor");
    assert_eq!(plugins_check["status"], "ok", "{plugins_check}");

    let top_warn = ansi_cmd(&home, &workspace)
        .env_remove("CALC_TAG")
        .args([
            "--session-store",
            database.to_str().unwrap(),
            "doctor",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(top_warn.status.success(), "{}", stderr_of(&top_warn));
    let top_warn_json: Value = serde_json::from_str(&stdout_of(&top_warn)).unwrap();
    let plugins_warn = top_warn_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "plugins")
        .expect("plugins check in ansi doctor");
    assert_eq!(plugins_warn["status"], "warn", "{plugins_warn}");
    assert!(
        plugins_warn["detail"]
            .as_str()
            .unwrap()
            .contains("CALC_TAG"),
        "{plugins_warn}"
    );
}

#[test]
fn plugins_install_requires_a_local_path() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    for name in ["drive", "gmail", "granola", "linear"] {
        let install = ansi_cmd(&home, &workspace)
            .args(["plugins", "install", name, "--no-connect"])
            .output()
            .unwrap();
        assert!(!install.status.success(), "{name}");
        let err = stderr_of(&install);
        assert!(
            err.contains("expected a manifest file or a directory"),
            "{err}"
        );
    }
    let add = ansi_cmd(&home, &workspace)
        .args(["plugins", "add", "linear"])
        .output()
        .unwrap();
    assert!(!add.status.success());
    assert!(stderr_of(&add).contains("expected an HTTPS/loopback URL"));
}

#[test]
fn plugins_list_reports_oauth_states_and_untrusted_workspace_stdio_and_remove_clears_cache() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();

    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/linear/plugin.yaml"
    );
    let install = ansi_cmd(&home, &workspace)
        .args(["plugins", "install", source, "--no-connect"])
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", stderr_of(&install));

    // Seed a fake cache entry so we can confirm `plugins remove` cleans it up.
    let cache_file = home.path().join(".ansi/cache/plugins/linear.json");
    fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    fs::write(
        &cache_file,
        r#"{"tools":{"list_issues":{"description":"List issues."}}}"#,
    )
    .unwrap();

    // 1. Not connected.
    let list0: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(list0[0]["auth_status"], "not_connected");
    assert_eq!(list0[0]["auth_ok"], false);

    // 2. Single account with missing scope.
    let store = ansi::host::plugins::CredentialStore::new(home.path().join(".ansi/credentials"));
    let key = ansi::host::plugins::ProviderKey::of(
        ansi_plugin::OAuthProvider::Mcp,
        "https://issues.example.test/mcp",
    );
    let write_acct = |account: &str, scopes: &[&str]| {
        store
            .write(
                &key,
                &ansi::host::plugins::StoredCredential {
                    account: account.to_owned(),
                    provider: ansi_plugin::OAuthProvider::Mcp,
                    server: "https://issues.example.test/mcp".to_owned(),
                    registration: ansi::host::plugins::Registration {
                        client_id: "dyn".to_owned(),
                        client_secret: None,
                    },
                    credentials: json!({
                        "client_id": "dyn",
                        "granted_scopes": scopes,
                    }),
                },
            )
            .unwrap();
    };
    write_acct("alice@example.test", &["profile"]);
    let list_missing: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(list_missing[0]["auth_status"], "missing_scopes");
    assert_eq!(list_missing[0]["auth_ok"], false);

    // 3. Grant `read` -> connected.
    write_acct("alice@example.test", &["read"]);
    let list_conn: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(list_conn[0]["auth_status"], "connected");
    assert_eq!(list_conn[0]["auth_ok"], true);

    // 4. Second account without default -> ambiguous.
    write_acct("bob@example.test", &["read"]);
    let list_ambig: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(list_ambig[0]["auth_status"], "ambiguous");
    assert_eq!(list_ambig[0]["auth_ok"], false);

    // 5. Set default -> connected again.
    let set_def = ansi_cmd(&home, &workspace)
        .args(["plugins", "default", "linear", "bob@example.test"])
        .output()
        .unwrap();
    assert!(set_def.status.success(), "{}", stderr_of(&set_def));
    let list_def: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    assert_eq!(list_def[0]["auth_status"], "connected");
    assert_eq!(list_def[0]["auth_ok"], true);

    // 6. Workspace stdio plugin is flagged as untrusted until installed globally.
    let ws_stdio = workspace.path().join("plugins/repo-tool");
    fs::create_dir_all(&ws_stdio).unwrap();
    fs::write(
        ws_stdio.join("plugin.yaml"),
        "name: repo-tool\nversion: 1\ndescription: Repo stdio tool.\nmcp:\n  command: [\"echo\", \"hi\"]\ntools:\n  ping: read\n",
    )
    .unwrap();
    let doc_untrusted = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor", "repo-tool", "--json"])
        .output()
        .unwrap();
    assert!(!doc_untrusted.status.success());
    let doc_json: Value = serde_json::from_str(&stdout_of(&doc_untrusted)).unwrap();
    assert_eq!(doc_json["plugins"][0]["auth_status"], "stdio_untrusted");
    assert!(
        doc_json["plugins"][0]["fix"]
            .as_str()
            .unwrap()
            .contains("ansi plugins install"),
        "{doc_json}"
    );

    // 7. Removing `linear` removes its cached tool metadata file too.
    let rm = ansi_cmd(&home, &workspace)
        .args(["plugins", "remove", "linear"])
        .output()
        .unwrap();
    assert!(rm.status.success(), "{}", stderr_of(&rm));
    assert!(
        !cache_file.exists(),
        "remove should delete cached tool metadata"
    );
}

#[test]
fn plugins_list_doctor_and_remove_handle_invalid_manifests_inline() {
    let home = TempDir::new().unwrap();
    let workspace = TempDir::new().unwrap();
    let database = home.path().join(".ansi/ansi.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();

    // 1. Add one healthy plugin via `add`.
    let server = start_notes_mcp(Arc::new(AtomicBool::new(false)));
    let add = ansi_cmd(&home, &workspace)
        .args(["plugins", "add", &server.url(), "--yes"])
        .output()
        .unwrap();
    assert!(add.status.success(), "{}", stderr_of(&add));

    // 2. Plant an outdated `linear` manifest with removed `skill:` field
    //    and a broken custom plugin manifest.
    let stale_linear = home.path().join(".ansi/plugins/linear");
    let fix = format!(
        "fix {} or run: ansi plugins remove linear",
        stale_linear.join("plugin.yaml").display()
    );
    fs::create_dir_all(&stale_linear).unwrap();
    fs::write(
        stale_linear.join("plugin.yaml"),
        "name: linear\nversion: 1\ndescription: Old Linear.\nskill: SKILL.md\nmcp: https://issues.example.test/mcp\ntools:\n  list_issues: read\n",
    )
    .unwrap();
    let broken_custom = home.path().join(".ansi/plugins/broken-custom");
    fs::create_dir_all(&broken_custom).unwrap();
    fs::write(broken_custom.join("plugin.yaml"), "name: [not valid yaml\n").unwrap();

    // 3. `ansi plugins list` succeeds and renders both valid and invalid plugins inline.
    let list = ansi_cmd(&home, &workspace)
        .args(["plugins", "list"])
        .output()
        .unwrap();
    assert!(list.status.success(), "{}", stderr_of(&list));
    let list_text = stdout_of(&list);
    assert!(
        list_text.contains("notes-mcp") && list_text.contains("no auth"),
        "{list_text}"
    );
    assert!(
        list_text.contains("linear")
            && list_text.contains("invalid manifest")
            && list_text.contains(&fix),
        "{list_text}"
    );
    assert!(
        list_text.contains("broken-custom") && list_text.contains("invalid manifest"),
        "{list_text}"
    );

    let list_json: Value = serde_json::from_str(&stdout_of(
        &ansi_cmd(&home, &workspace)
            .args(["plugins", "list", "--json"])
            .output()
            .unwrap(),
    ))
    .unwrap();
    let entries = list_json.as_array().unwrap();
    assert_eq!(entries.len(), 3, "{list_json}");
    let linear_row = entries.iter().find(|e| e["name"] == "linear").unwrap();
    assert_eq!(linear_row["auth_status"], "invalid_manifest");
    assert_eq!(linear_row["auth_ok"], false);
    assert_eq!(linear_row["fix"], fix);

    // 4. `ansi plugins doctor` checks valid plugins live AND reports invalid ones inline.
    let doctor = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor", "--json"])
        .output()
        .unwrap();
    assert!(!doctor.status.success());
    let doc_json: Value = serde_json::from_str(&stdout_of(&doctor)).unwrap();
    assert_eq!(doc_json["ok"], false);
    let reports = doc_json["plugins"].as_array().unwrap();
    assert_eq!(reports.len(), 3, "{doc_json}");
    assert_eq!(
        reports.iter().find(|r| r["name"] == "notes-mcp").unwrap()["status"],
        "ok"
    );
    let linear_doc = reports.iter().find(|r| r["name"] == "linear").unwrap();
    assert_eq!(linear_doc["status"], "error");
    assert_eq!(linear_doc["auth_status"], "invalid_manifest");
    assert_eq!(linear_doc["fix"], fix);

    // Targeted `ansi plugins doctor linear --json` also emits structured JSON.
    let one_doc = ansi_cmd(&home, &workspace)
        .args(["plugins", "doctor", "linear", "--json"])
        .output()
        .unwrap();
    assert!(!one_doc.status.success());
    let one_json: Value = serde_json::from_str(&stdout_of(&one_doc)).unwrap();
    assert_eq!(one_json["ok"], false);
    assert_eq!(one_json["plugins"][0]["fix"], fix);

    // 5. Top-level `ansi doctor --json` surfaces the invalid manifests as an error.
    let top_doc = ansi_cmd(&home, &workspace)
        .args([
            "--session-store",
            database.to_str().unwrap(),
            "doctor",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!top_doc.status.success());
    let top_json: Value = serde_json::from_str(&stdout_of(&top_doc)).unwrap();
    let plugins_check = top_json["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "plugins")
        .unwrap();
    assert_eq!(plugins_check["status"], "error", "{plugins_check}");
    assert!(
        plugins_check["detail"].as_str().unwrap().contains(&fix),
        "{plugins_check}"
    );

    // 6. `ansi plugins remove broken-custom` cleans up an invalid global plugin without manual rm.
    let rm_broken = ansi_cmd(&home, &workspace)
        .args(["plugins", "remove", "broken-custom"])
        .output()
        .unwrap();
    assert!(rm_broken.status.success(), "{}", stderr_of(&rm_broken));
    assert!(!broken_custom.exists());
    assert!(
        stdout_of(&rm_broken).contains("had invalid manifest"),
        "{}",
        stdout_of(&rm_broken)
    );
}
