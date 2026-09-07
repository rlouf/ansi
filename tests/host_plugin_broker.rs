use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ansi::host::plugins::{
    AccessToken, BrokerConfig, CALL_COMPLETED_EVENT, CALL_FAILED_EVENT, CALL_STARTED_EVENT,
    InstalledPlugin, InvokeRequest, NoTokens, PluginBackend, PluginBroker, PluginJournal,
    TokenSource, installed_plugins,
};
use ansi_agent::{AbortReason, AbortSignal, CommandRunner, ShellContext, SystemCommandRunner};
use ansi_journal::DraftEvent;
use ansi_plugin::{
    ErrorCode, Grants, Permission, PluginError, PluginManifest, Source, ToolCatalogue, ToolSpec,
};
use serde_json::{Value, json};

const GMAIL: &str = r#"
name: gmail
version: 1
description: Search and read Gmail, download attachments.
server: {transport: http, url: https://gmailmcp.example.test/mcp/v1}
auth: {kind: oauth2, provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly], accounts: multiple}
commands:
  search:
    tool: search_threads
    permission: read
    args:
      query: {positional: 1}
      limit: {flag: limit, maps: pageSize, default: 20, max: 50, kind: int}
    fixed: {view: THREAD_VIEW_MINIMAL}
    output: {table: [id, subject], rows: threads, cursor: nextPageToken}
  attachment.download:
    http: {method: GET, url: "https://gmail.example.test/v1/users/me/messages/{message_id}/attachments/{attachment_id}"}
    permission: read
    args:
      message_id: {positional: 1}
      attachment_id: {positional: 2}
    output: {file: data, encoding: base64url, flag: output}
  draft.send:
    tool: send_draft
    permission: sensitive
    args:
      draft_id: {positional: 1, maps: draftId}
    output: {fields: [id]}
"#;

struct Active;

impl AbortSignal for Active {
    fn reason(&self) -> Option<AbortReason> {
        None
    }
}

#[derive(Default)]
struct FakeBackend {
    calls: Mutex<Vec<Value>>,
}

impl PluginBackend for FakeBackend {
    fn catalogue(
        &self,
        _manifest: &PluginManifest,
        access: &AccessToken,
    ) -> Result<ToolCatalogue, PluginError> {
        assert_eq!(access.secret, "secret-token");
        let mut catalogue = ToolCatalogue::default();
        catalogue.insert(
            "search_threads",
            ToolSpec {
                description: String::new(),
                input_schema: json!({"type": "object", "required": ["query"]}),
            },
        );
        catalogue.insert(
            "send_draft",
            ToolSpec {
                description: String::new(),
                input_schema: json!({"type": "object"}),
            },
        );
        Ok(catalogue)
    }

    fn call_tool(
        &self,
        _manifest: &PluginManifest,
        access: &AccessToken,
        name: &str,
        input: &Value,
    ) -> Result<Value, PluginError> {
        assert_eq!(access.secret, "secret-token");
        self.calls
            .lock()
            .unwrap()
            .push(json!({"tool": name, "input": input}));
        match name {
            "search_threads" => Ok(json!({
                "threads": [{"id": "18c4", "subject": "Updated pilot scope"}],
                "nextPageToken": "page2"
            })),
            other => Err(PluginError::new(
                ErrorCode::NotFound,
                format!("no tool {other}"),
            )),
        }
    }

    fn http_get(&self, access: &AccessToken, url: &str) -> Result<Value, PluginError> {
        assert_eq!(access.secret, "secret-token");
        self.calls.lock().unwrap().push(json!({"get": url}));
        Ok(json!({"attachmentId": "ATT1", "size": 5, "data": "aGVsbG8"}))
    }
}

struct OneToken;

impl TokenSource for OneToken {
    fn access_token(
        &self,
        _manifest: &PluginManifest,
        account: Option<&str>,
    ) -> Result<AccessToken, PluginError> {
        Ok(AccessToken {
            account: account.unwrap_or("remi@example.test").to_owned(),
            secret: "secret-token".to_owned(),
            headers: Vec::new(),
        })
    }
}

#[derive(Default)]
struct MemoryJournal {
    events: Mutex<Vec<(String, DraftEvent)>>,
}

impl PluginJournal for MemoryJournal {
    fn record(&self, event_id: &str, draft: &DraftEvent) -> Result<(), String> {
        self.events
            .lock()
            .unwrap()
            .push((event_id.to_owned(), draft.clone()));
        Ok(())
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    backend: Arc<FakeBackend>,
    journal: Arc<MemoryJournal>,
    plugins: Vec<InstalledPlugin>,
    runtime_dir: PathBuf,
    web_search: Option<ansi_agent::WebSearchConfig>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let plugins_dir = root.path().join("plugins");
        fs::create_dir_all(plugins_dir.join("gmail")).unwrap();
        fs::write(plugins_dir.join("gmail").join("plugin.yaml"), GMAIL).unwrap();
        let plugins = installed_plugins(&plugins_dir).expect("the fixture plugin installs");
        assert_eq!(plugins.len(), 1);
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let runtime_dir = root.path().join("run");
        fs::create_dir_all(&runtime_dir).unwrap();
        Fixture {
            workspace,
            backend: Arc::new(FakeBackend::default()),
            journal: Arc::new(MemoryJournal::default()),
            plugins,
            runtime_dir,
            web_search: None,
            _root: root,
        }
    }

    fn broker(
        &self,
        source: Source,
        grants: &[Permission],
        tokens: Arc<dyn TokenSource>,
    ) -> PluginBroker {
        let mut granted = BTreeMap::new();
        if !grants.is_empty() {
            granted.insert("gmail".to_owned(), Grants::new(grants.iter().copied()));
        }
        let source_label = match source {
            Source::Model => "agent:interactive".to_owned(),
            Source::Human => "user".to_owned(),
        };
        PluginBroker::start(BrokerConfig {
            session_id: "session-1".to_owned(),
            source,
            source_label,
            grants: granted,
            plugins: self.plugins.clone(),
            web_search: self.web_search.clone(),
            backend: Arc::clone(&self.backend) as Arc<dyn PluginBackend>,
            tokens,
            journal: Arc::clone(&self.journal) as Arc<dyn PluginJournal>,
            runtime_dir: self.runtime_dir.clone(),
            shim_executable: PathBuf::from(env!("CARGO_BIN_EXE_ansi")),
        })
        .expect("the broker starts")
    }

    fn run_shell(&self, broker: &PluginBroker, command: &str) -> (i32, String, String) {
        let lease = broker.lease(Some("tool_call:bash-1".to_owned()));
        let context = ShellContext {
            event_id: Some("tool_call:bash-1".to_owned()),
            environment: lease.environment.clone(),
        };
        let mut runner = SystemCommandRunner;
        let output = runner
            .run_shell(
                command,
                &self.workspace,
                &context,
                Duration::from_secs(30),
                &Active,
            )
            .expect("the shell runs");
        broker.release(&lease.token);
        (output.status, output.stdout, output.stderr)
    }

    fn events(&self) -> Vec<(String, DraftEvent)> {
        self.journal.events.lock().unwrap().clone()
    }
}

fn read_only() -> Vec<Permission> {
    vec![Permission::Read]
}

#[test]
fn a_shell_finds_the_plugin_on_its_path_and_the_call_is_journaled() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &read_only(), Arc::new(OneToken));
    let (status, stdout, stderr) = fixture.run_shell(&broker, "gmail search pilot --limit 5");
    assert_eq!(status, 0, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "ID    SUBJECT\n18c4  Updated pilot scope\nnext: --cursor page2\n"
    );
    let calls = fixture.backend.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![json!({
            "tool": "search_threads",
            "input": {"query": "pilot", "pageSize": 5, "view": "THREAD_VIEW_MINIMAL"}
        })]
    );

    let events = fixture.events();
    assert_eq!(events.len(), 2);
    let (started_id, started) = &events[0];
    assert_eq!(started.event_type, CALL_STARTED_EVENT);
    assert_eq!(started.source, "agent:interactive");
    assert_eq!(started.session_id.as_deref(), Some("session-1"));
    assert_eq!(started.caused_by.as_deref(), Some("tool_call:bash-1"));
    assert_eq!(started.payload["plugin"], "gmail");
    assert_eq!(started.payload["account"], "remi@example.test");
    assert_eq!(started.payload["command"], "search");
    assert_eq!(started.payload["tool"], "search_threads");
    assert_eq!(started.payload["permission"], "read");
    assert!(started_id.starts_with(CALL_STARTED_EVENT));
    let (_, completed) = &events[1];
    assert_eq!(completed.event_type, CALL_COMPLETED_EVENT);
    assert_eq!(completed.caused_by.as_deref(), Some(started_id.as_str()));
    assert!(completed.payload["duration_ms"].is_u64());
    assert_eq!(completed.payload["result"]["stdout_chars"], 61);
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains("secret-token"));
}

#[test]
fn help_needs_no_credential() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &read_only(), Arc::new(NoTokens));
    let (status, stdout, _stderr) = fixture.run_shell(&broker, "gmail --help");
    assert_eq!(status, 0);
    assert!(stdout.contains("search"));
    assert!(stdout.contains("attachment"));
    assert!(fixture.events().is_empty());
}

#[test]
fn a_disconnected_plugin_asks_for_authentication() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &read_only(), Arc::new(NoTokens));
    let (status, _stdout, stderr) = fixture.run_shell(&broker, "gmail search pilot");
    assert_eq!(status, ErrorCode::AuthenticationRequired.exit_code());
    assert!(stderr.contains("authentication_required"));
    assert!(stderr.contains("ansi plugins connect gmail"));
    assert!(fixture.events().is_empty());
}

#[test]
fn a_file_result_lands_in_the_shell_working_directory() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &read_only(), Arc::new(OneToken));
    let (status, stdout, stderr) = fixture.run_shell(
        &broker,
        "mkdir out && gmail attachment download m1 ATT1 --output out/proposal.pdf",
    );
    assert_eq!(status, 0, "stderr: {stderr}");
    assert_eq!(stdout, "wrote 5 bytes to out/proposal.pdf\n");
    assert_eq!(
        fs::read(fixture.workspace.join("out/proposal.pdf")).unwrap(),
        b"hello"
    );
    let calls = fixture.backend.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![json!({"get": "https://gmail.example.test/v1/users/me/messages/m1/attachments/ATT1"})]
    );
    let events = fixture.events();
    assert_eq!(events[1].1.payload["result"]["file_bytes"], 5);
}

#[test]
fn the_model_is_refused_what_it_was_not_granted() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &read_only(), Arc::new(OneToken));
    let (status, _stdout, stderr) = fixture.run_shell(&broker, "gmail draft send r-1");
    assert_eq!(status, ErrorCode::PermissionDenied.exit_code());
    assert!(stderr.contains("permission_denied"));
    assert!(fixture.backend.calls.lock().unwrap().is_empty());

    let broker = fixture.broker(
        Source::Model,
        &[Permission::Read, Permission::Write],
        Arc::new(OneToken),
    );
    let (status, _stdout, stderr) = fixture.run_shell(&broker, "gmail draft send 'r 1'");
    assert_eq!(status, ErrorCode::ApprovalRequired.exit_code());
    assert!(stderr.contains("approval_required"));
    assert!(stderr.contains("!!gmail draft send 'r 1'"));
    assert!(fixture.backend.calls.lock().unwrap().is_empty());
}

#[test]
fn a_person_running_the_command_is_its_own_approval() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Human, &[], Arc::new(OneToken));
    let reply = broker.invoke(&InvokeRequest {
        token: broker.lease(None).token,
        plugin: "gmail".to_owned(),
        argv: vec!["draft".to_owned(), "send".to_owned(), "r-1".to_owned()],
        cwd: fixture.workspace.display().to_string(),
    });
    assert_eq!(reply.exit_code, ErrorCode::NotFound.exit_code());
    assert!(reply.stderr.contains("no tool send_draft"));
    let events = fixture.events();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].1.source, "user");
    assert_eq!(events[0].1.caused_by, None);
    assert_eq!(events[1].1.event_type, CALL_FAILED_EVENT);
    assert_eq!(events[1].1.payload["error"]["code"], "not_found");
}

#[test]
fn a_forged_or_released_token_is_refused() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &read_only(), Arc::new(OneToken));
    let reply = broker.invoke(&InvokeRequest {
        token: "forged".to_owned(),
        plugin: "gmail".to_owned(),
        argv: vec!["search".to_owned(), "x".to_owned()],
        cwd: String::new(),
    });
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());

    let lease = broker.lease(None);
    broker.release(&lease.token);
    let reply = broker.invoke(&InvokeRequest {
        token: lease.token,
        plugin: "gmail".to_owned(),
        argv: vec!["search".to_owned(), "x".to_owned()],
        cwd: String::new(),
    });
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());
    assert!(fixture.backend.calls.lock().unwrap().is_empty());
}

#[test]
fn only_granted_plugins_appear_on_the_path_and_the_socket_goes_with_the_broker() {
    let fixture = Fixture::new();
    let broker = fixture.broker(Source::Model, &[], Arc::new(OneToken));
    let (status, _stdout, stderr) = fixture.run_shell(&broker, "gmail --help");
    assert_ne!(status, 0);
    assert!(stderr.contains("not found") || stderr.contains("gmail"));
    let socket = broker.socket_path().to_path_buf();
    assert!(socket.exists());
    drop(broker);
    assert!(!socket.exists());
    assert!(!Path::new(&socket).parent().unwrap().exists());
}

#[test]
fn the_shim_refuses_to_run_outside_ansi() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ansi"))
        .arg0("gmail")
        .arg("search")
        .env_remove("ANSI_PLUGIN_SOCKET")
        .env_remove("ANSI_PLUGIN_TOKEN")
        .output()
        .expect("the binary runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("only available inside ansi"), "{stderr}");
}
