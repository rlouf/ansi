use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use ansi::host::plugins::{
    CredentialStore, LazyPluginService, LeaseRequest, PluginJournal, PluginService, ProviderKey,
    Registration, ServiceConfig, StoredCredential,
};
use ansi_journal::DraftEvent;
use ansi_plugin::{Grants, OAuthProvider, Permission, Source};
use serde_json::{Value, json};

mod support;
use support::mcp::{FakeMcpServer, Reply, initialize_result};
use support::now;

/// A fake MCP server and attachment endpoint on one port, which accepts
/// only the fresh access token.
fn plugin_server() -> FakeMcpServer {
    FakeMcpServer::start(|request| {
        let message = &request.message;
        if request.bearer() != Some("Bearer at-fresh") {
            return Reply::json(401, json!({"error": "invalid_token"}));
        }
        if request.method == "GET" && request.path.starts_with("/attachments/") {
            return Reply::json(
                200,
                json!({"attachmentId": "ATT1", "size": 5, "data": "aGVsbG8"}),
            );
        }
        match request.method.as_str() {
            "GET" => return Reply::empty(405),
            "DELETE" => return Reply::empty(200),
            _post => {}
        }
        let id = message["id"].clone();
        let (status, body) = match request.rpc_method() {
            "initialize" => (
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": initialize_result()}).to_string(),
            ),
            "notifications/initialized" => (202, String::new()),
            "tools/list" => (
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                    {"name": "search_threads", "description": "Search", "inputSchema": {"type": "object", "required": ["query"]}},
                    {"name": "send_draft", "description": "Send", "inputSchema": {"type": "object"}},
                ]}})
                .to_string(),
            ),
            "tools/call" => {
                let name = message["params"]["name"].as_str().unwrap_or("");
                let result = if message["params"]["arguments"]["query"] == "large" {
                    json!({"structuredContent":{"text":"é".repeat(4_300_000)}, "content":[]})
                } else if message["params"]["arguments"]["query"] == "tool-error" {
                    json!({"isError":true, "content":[{"type":"text", "text":"sensitive error"}]})
                } else { match name {
                    "search_threads" => json!({"structuredContent": {
                        "threads": [{"id": "18c4", "subject": "Updated pilot scope"}],
                        "nextPageToken": "page2",
                    }, "content": []}),
                    _ => json!({"isError": true, "content": [{"type": "text", "text": format!("no tool {name}")}]}),
                }};
                (
                    200,
                    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                )
            }
            other => panic!("unexpected method {other}"),
        };
        Reply {
            status,
            content_type: "application/json",
            body,
            session_id: None,
        }
    })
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

fn manifest(base: &str) -> String {
    format!(
        r#"
name: gmail
version: 1
description: Search and read Gmail, download attachments.
mcp: {base}/mcp
auth: {{provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly]}}
tools:
  search_threads: read
  send_draft: sensitive
"#
    )
}

struct Fixture {
    _root: tempfile::TempDir,
    server: FakeMcpServer,
    workspace: PathBuf,
    journal: Arc<MemoryJournal>,
    config: ServiceConfig,
    store: CredentialStore,
    web_search: Option<ansi_host::WebSearchConfig>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let server = plugin_server();
        let plugins_dir = root.path().join("plugins");
        fs::create_dir_all(plugins_dir.join("gmail")).unwrap();
        fs::write(
            plugins_dir.join("gmail").join("plugin.yaml"),
            manifest(&server.base),
        )
        .unwrap();
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let runtime_dir = root.path().join("run");
        fs::create_dir_all(&runtime_dir).unwrap();
        let store = CredentialStore::new(root.path().join("credentials"));
        let config = ServiceConfig {
            plugins_dir: Some(plugins_dir),
            credentials: Some(store.clone()),
            runtime_dir,
            shim_executable: PathBuf::from(env!("CARGO_BIN_EXE_ansi")),
        };
        Fixture {
            server,
            workspace,
            journal: Arc::new(MemoryJournal::default()),
            config,
            store,
            web_search: None,
            _root: root,
        }
    }

    fn connect(&self, account: &str) {
        let key = ProviderKey::of(OAuthProvider::Google, &self.server.base);
        self.store
            .write(
                &key,
                &StoredCredential {
                    account: account.to_owned(),
                    provider: OAuthProvider::Google,
                    server: format!("{}/mcp", self.server.base),
                    registration: Registration {
                        client_id: "google-client".to_owned(),
                        client_secret: None,
                    },
                    credentials: json!({
                        "client_id": "google-client",
                        "token_response": {
                            "access_token": "at-fresh",
                            "token_type": "bearer",
                            "expires_in": 3600,
                            "refresh_token": "rt-1",
                        },
                        "granted_scopes": ["https://www.googleapis.com/auth/gmail.readonly"],
                        "token_received_at": now(),
                        "issuer": "https://accounts.google.com",
                    }),
                },
            )
            .unwrap();
    }

    fn service(&self) -> Arc<PluginService> {
        PluginService::start(self.config.clone()).expect("the service starts")
    }

    fn request(&self, source: Source, grants: &[Permission]) -> LeaseRequest {
        let mut granted = BTreeMap::new();
        if !grants.is_empty() {
            granted.insert("gmail".to_owned(), Grants::new(grants.iter().copied()));
        }
        LeaseRequest {
            session_id: "session-1".to_owned(),
            tool_context: ansi::host::services::Context::new(
                "session-1".into(),
                "run-1".into(),
                self._root.path().join("journal.sqlite"),
            ),
            source,
            source_label: match source {
                Source::Model => "agent:interactive".to_owned(),
                Source::Human => "user".to_owned(),
            },
            grants: granted,
            web_search: self.web_search.clone(),
            event_id: Some("tool_call:bash-1".to_owned()),
            journal: Arc::clone(&self.journal) as Arc<dyn PluginJournal>,
        }
    }

    fn run_shell(
        &self,
        service: &Arc<PluginService>,
        request: LeaseRequest,
        command: &str,
    ) -> (i32, String, String) {
        let lease = service.lease(request).expect("a lease");
        let output = Command::new("bash")
            .arg("-c")
            .arg(command)
            .current_dir(&self.workspace)
            .envs(&lease.environment)
            .output()
            .expect("the shell runs");
        service.release(&lease.token);
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn read_only() -> Vec<Permission> {
    vec![Permission::Read]
}

#[test]
fn a_forged_or_released_token_is_refused() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let lease = service
        .lease(fixture.request(Source::Model, &read_only()))
        .unwrap();
    let socket = PathBuf::from(&lease.environment[ansi::host::plugins::SOCKET_VARIABLE]);
    assert!(
        ansi_ninep::Client::connect(&socket, "forged").is_err(),
        "a forged token names nothing"
    );
    assert!(
        ansi_ninep::Client::connect(&socket, &lease.token).is_ok(),
        "a live token names the session's actor"
    );
    service.release(&lease.token);
    assert!(
        ansi_ninep::Client::connect(&socket, &lease.token).is_err(),
        "a released token names nothing"
    );
    for received in fixture.server.received() {
        assert_ne!(received.message["method"], "tools/call");
    }
}

#[test]
fn only_granted_plugins_appear_on_the_path() {
    let fixture = Fixture::new();
    let service = fixture.service();
    let (status, _stdout, _stderr) = fixture.run_shell(
        &service,
        fixture.request(Source::Model, &[]),
        "gmail --help",
    );
    assert_ne!(status, 0);
    drop(service);
}

#[test]
fn the_shim_refuses_to_run_outside_ansi() {
    for program in ["gmail", "web"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_ansi"))
            .arg0(program)
            .arg("search")
            .env_remove("ANSI_PLUGIN_SOCKET")
            .env_remove("ANSI_PLUGIN_TOKEN")
            .output()
            .expect("the binary runs");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            stderr.contains("only available inside ansi") || stderr.contains("replaced"),
            "{stderr}"
        );
    }
}

fn shim_dir(lease: &ansi::host::plugins::ShellLease) -> PathBuf {
    let path = lease.environment.get("PATH").expect("a PATH");
    PathBuf::from(path.split(':').next().expect("a shim directory"))
}

fn web_config(endpoint: &str) -> ansi_host::WebSearchConfig {
    ansi_host::WebSearchConfig::from_responses_endpoint(endpoint, "test-model", "session-1")
        .unwrap()
}

fn web_server(status: &str, body: Value) -> (String, thread::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let status = status.to_owned();
    let handle = thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _address)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "web request timed out"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("web listener failed: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            headers.push(byte[0]);
        }
        let headers = String::from_utf8(headers).unwrap();
        let mut length = 0;
        for line in headers.lines() {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut request = vec![0; length];
        stream.read_exact(&mut request).unwrap();
        let request = serde_json::from_slice(&request).unwrap();
        let body = body.to_string();
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        )
        .unwrap();
        (headers, request)
    });
    (endpoint, handle)
}

#[test]
fn ansi_invoke_is_available_without_plugins_and_legacy_helpers_are_absent() {
    let fixture = Fixture::new();
    let service = fixture.service();
    let request = fixture.request(Source::Human, &[]);
    let (code, output, error) = fixture.run_shell(
        &service,
        request,
        "ansi-invoke list; dir=$(dirname \"$(command -v ansi-invoke)\"); test ! -e \"$dir/web\" && test ! -e \"$dir/call\"",
    );
    assert_eq!(code, 0, "{error}");
    assert!(
        !output.lines().any(|line| line.starts_with("/tools/")),
        "unexpected external tools: {output}"
    );
}

#[test]
fn web_search_through_ansi_invoke_is_shared_with_the_human_shell() {
    let mut fixture = Fixture::new();
    let (endpoint, server) = web_server(
        "200 OK",
        json!({"output":"Useful result","results":[{"url":"https://example.test"}]}),
    );
    let mut headers = BTreeMap::new();
    headers.insert("authorization".into(), "Bearer provider-secret".into());
    fixture.web_search = Some(web_config(&endpoint).with_headers(headers));
    let service = fixture.service();
    let lease = service.lease(fixture.request(Source::Model, &[])).unwrap();
    assert!(!shim_dir(&lease).join("web").exists());
    for value in lease.environment.values() {
        assert!(!value.contains("provider-secret"));
    }
    let mut request = fixture.request(Source::Human, &[]);
    request.web_search = None;
    let (code, stdout, stderr) = fixture.run_shell(
        &service,
        request,
        r#"ansi-invoke /tools/web/search --query 'a quoted query' --domains example.test --recency 2 --limit 1"#,
    );
    assert_eq!(code, 0, "{stderr}");
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["content"][0]["text"], "Useful result");
    let (headers, request) = server.join().unwrap();
    assert!(
        headers
            .to_lowercase()
            .contains("authorization: bearer provider-secret")
    );
    assert_eq!(
        request["commands"],
        json!({"search_query":[{"q":"a quoted query","domains":["example.test"],"recency":2}]})
    );
    service.release(&lease.token);
}

#[test]
fn web_invoke_errors_leave_stdout_empty() {
    let mut fixture = Fixture::new();
    let (endpoint, server) =
        web_server("500 Internal Server Error", json!({"error":"unavailable"}));
    fixture.web_search = Some(web_config(&endpoint));
    let service = fixture.service();
    let (code, stdout, stderr) = fixture.run_shell(
        &service,
        fixture.request(Source::Model, &[]),
        r#"ansi-invoke /tools/web/search --query hello"#,
    );
    assert_ne!(code, 0);
    assert!(stdout.is_empty());
    assert!(!stderr.is_empty());
    server.join().unwrap();
}

fn service_roots(runtime_dir: &std::path::Path) -> Vec<String> {
    let mut roots = Vec::new();
    for entry in fs::read_dir(runtime_dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("ansi-plugins-") {
            roots.push(name);
        }
    }
    roots.sort();
    roots
}

#[test]
fn a_lazy_service_binds_nothing_until_it_is_asked_for() {
    let fixture = Fixture::new();
    let runtime_dir = fixture.config.runtime_dir.clone();
    let lazy = LazyPluginService::new(fixture.config.clone());
    let installed = lazy.installed().unwrap();
    assert_eq!(installed.len(), 1);
    assert!(lazy.started().is_none());
    assert!(service_roots(&runtime_dir).is_empty());

    let first = lazy.service().unwrap();
    let second = lazy.service().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(service_roots(&runtime_dir).len(), 1);
    assert!(lazy.started().is_some());
}

#[test]
fn starting_sweeps_the_roots_of_dead_processes_and_keeps_the_rest() {
    let fixture = Fixture::new();
    let runtime_dir = fixture.config.runtime_dir.clone();
    let dead = format!("ansi-plugins-{}-1", i32::MAX - 1);
    let live = format!("ansi-plugins-{}-999", std::process::id());
    let unnamed = "ansi-plugins-8fe56205b470".to_owned();
    for name in [&dead, &live, &unnamed] {
        fs::create_dir_all(runtime_dir.join(name)).unwrap();
        fs::write(runtime_dir.join(name).join("service.sock"), "").unwrap();
    }

    let service = fixture.service();
    let roots = service_roots(&runtime_dir);
    assert!(!roots.contains(&dead), "{roots:?}");
    assert!(roots.contains(&live), "{roots:?}");
    assert!(roots.contains(&unnamed), "{roots:?}");
    assert_eq!(roots.len(), 3, "{roots:?}");
    drop(service);
    assert_eq!(service_roots(&runtime_dir).len(), 2);
}

#[test]
fn an_owned_lease_ends_with_its_process_or_by_its_id() {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let dead_pid = u32::try_from(i32::MAX - 1).unwrap();
    let dead = service
        .lease_owned(fixture.request(Source::Human, &read_only()), dead_pid)
        .unwrap();
    assert!(dead.path.exists());
    assert_eq!(
        fs::metadata(&dead.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let file: Value = serde_json::from_slice(&fs::read(&dead.path).unwrap()).unwrap();
    let token = file["token"].as_str().unwrap().to_owned();
    let socket = PathBuf::from(file["socket"].as_str().unwrap());
    assert!(socket.exists(), "the lease file names the namespace socket");
    assert!(
        ansi_ninep::Client::connect(&socket, &token).is_ok(),
        "the token names the session's actor while the lease lives"
    );
    assert!(
        PathBuf::from(file["path"].as_str().unwrap())
            .join("ansi-invoke")
            .exists()
    );

    let live = service
        .lease_owned(
            fixture.request(Source::Human, &read_only()),
            std::process::id(),
        )
        .unwrap();
    assert!(!dead.path.exists(), "a dead owner's lease is swept");
    assert!(live.path.exists());
    assert!(
        ansi_ninep::Client::connect(&socket, &token).is_err(),
        "a swept lease's token names nothing"
    );

    service.release_owned(&live.id);
    assert!(!live.path.exists());
}

#[test]
fn filesystem_tools_share_auth_and_enforce_manifest_grants() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    assert!(
        service
            .filesystem_tools(&BTreeMap::new(), Source::Model)
            .unwrap()
            .is_empty()
    );
    assert!(fixture.server.received().is_empty());
    let request = fixture.request(Source::Model, &[Permission::Read, Permission::Write]);
    let tools = service
        .filesystem_tools(&request.grants, request.source)
        .unwrap();
    assert_eq!(
        tools.len(),
        1,
        "HTTP and sensitive commands must not become MCP mounts"
    );
    let tool = &tools[0];
    assert_eq!((&*tool.server, &*tool.tool), ("gmail", "search_threads"));
    assert_eq!(
        tool.operation.schema(),
        json!({"type": "object", "required": ["query"]})
    );
    assert!(tool.operation.validate(&json!(123)).is_err());
    let input = json!({"query": "hello", "pageSize": 5});
    tool.operation.validate(&input).unwrap();
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let ninep = ansi_ninep::Server::bind(directory.path().join("tools.sock")).unwrap();
    ninep.add_actor("actor", "Read /tools/help").unwrap();
    let broker = Arc::new(ansi::host::services::ActionBroker::new());
    let action_id = ansi_ninep::ActionId::new(&tool.server, &tool.tool).unwrap();
    let action = broker.wrap_operation(
        action_id.clone(),
        Some(tool.permission.name().to_owned()),
        Some("actor".to_owned()),
        ansi::host::services::Context::new(
            "session".into(),
            "run".into(),
            directory.path().join("journal.sqlite"),
        ),
        Arc::clone(&tool.operation),
    );
    struct StaticDir(BTreeMap<String, ansi_ninep::Entry>);
    impl ansi_ninep::Listing for StaticDir {
        fn entries(&self) -> std::io::Result<Vec<(String, ansi_ninep::Entry)>> {
            Ok(self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        }
        fn lookup(&self, name: &str) -> std::io::Result<Option<ansi_ninep::Entry>> {
            Ok(self.0.get(name).cloned())
        }
    }
    let mut group_dir = BTreeMap::new();
    group_dir.insert(
        tool.tool.clone(),
        ansi_ninep::action_entry(action, action_id.protocol_path()),
    );
    let mut actions_root = BTreeMap::new();
    actions_root.insert(
        tool.server.clone(),
        ansi_ninep::Entry::Directory(Arc::new(StaticDir(group_dir))),
    );
    ninep
        .mount(
            "actor",
            ".actions",
            ansi_ninep::Entry::Directory(Arc::new(StaticDir(actions_root))),
        )
        .unwrap();
    let result = call_over_ninep(ninep.socket(), "actor", &action_id.protocol_path(), &input);
    assert!(result["content"].is_array());
    let (status, _stdout, stderr) = fixture.run_shell(
        &service,
        request.clone(),
        r#"printf '{"query":"hello","view":"THREAD_VIEW_MINIMAL"}' | ansi-invoke /tools/gmail/search_threads --ansi-input -"#,
    );
    assert_eq!(status, 0, "{stderr}");
    let tools = service
        .filesystem_tools(&request.grants, request.source)
        .unwrap();
    assert_eq!(tools.len(), 1);
    let mut initialized = 0;
    let mut calls = Vec::new();
    for received in fixture.server.received() {
        if received.message["method"] == "initialize" {
            initialized += 1;
        }
        if received.message["method"] == "tools/call" {
            assert_eq!(received.bearer(), Some("Bearer at-fresh"));
            calls.push(received.message);
        }
    }
    assert_eq!(
        initialized, 1,
        "CLI and filesystem must share their connection"
    );
    assert_eq!(calls[0]["params"]["arguments"], input);
}

fn call_over_ninep(
    socket: &std::path::Path,
    actor: &str,
    protocol_path: &str,
    input: &Value,
) -> Value {
    let mut client = ansi_ninep::Client::connect(socket, actor).unwrap();
    let spec = client.describe_action(protocol_path).unwrap();
    assert_eq!(
        spec.input_schema,
        json!({"type": "object", "required": ["query"]})
    );
    let reply = client
        .invoke_action(
            protocol_path,
            &ansi_ninep::ActionRequest {
                key: Some("ninep-key".into()),
                input: input.clone(),
            },
        )
        .unwrap();
    let ansi_ninep::ActionReply::Async { resource_path, .. } = reply else {
        panic!("expected async reply: {reply:?}");
    };
    let result =
        serde_json::from_slice(&client.read(&format!("{resource_path}/result")).unwrap()).unwrap();
    let status: Value =
        serde_json::from_slice(&client.read(&format!("{resource_path}/status")).unwrap()).unwrap();
    assert_eq!(status["state"], "succeeded");
    result
}

#[test]
fn native_call_can_acquire_a_lease_inside_an_async_executor() {
    for runtime in [
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    ] {
        let fixture = Fixture::new();
        fixture.connect("remi@example.test");
        let service = fixture.service();
        runtime.block_on(async {
            let request = fixture.request(Source::Model, &read_only());
            let (code, output, error) = fixture.run_shell(
                &service,
                request,
                r#"printf '{"query":"hello","view":"THREAD_VIEW_MINIMAL"}' | ansi-invoke /tools/gmail/search_threads --ansi-input -"#,
            );
            assert_eq!(code, 0, "{error}");
            assert_eq!(
                serde_json::from_str::<Value>(&output).unwrap()["structuredContent"]["threads"][0]
                    ["id"],
                "18c4"
            );
        });
    }
}

#[test]
fn native_invoke_discovers_submits_recovers_and_saves_atomically() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let request = fixture.request(Source::Model, &read_only());
    let run = |command: &str| fixture.run_shell(&service, request.clone(), command);
    let (code, listing, error) = run("ansi-invoke list");
    assert_eq!(code, 0, "{error}");
    assert!(
        listing
            .lines()
            .any(|line| line == "/tools/gmail/search_threads"),
        "{listing}"
    );
    let (code, schema, error) = run("ansi-invoke /tools/gmail/search_threads --ansi-describe");
    assert_eq!(code, 0, "{error}");
    assert!(schema.contains("\"query\""));
    let command = r#"printf '{"query":"hello"}' | ansi-invoke /tools/gmail/search_threads --ansi-key saved --ansi-input -"#;
    let (code, first, error) = run(command);
    assert_eq!(code, 0, "{error}");
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["structuredContent"]["threads"][0]["id"],
        "18c4"
    );
    let (code, output, error) = run(&format!("{command} --ansi-output result.json"));
    assert_eq!(code, 0, "{error}");
    assert!(output.is_empty());
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("result.json")).unwrap(),
        first
    );
    let (code, _output, _error) = run(&format!("{command} --ansi-output result.json"));
    assert_ne!(code, 0);
    let (code, _output, error) = run(&format!("{command} --ansi-output result.json --ansi-force"));
    assert_eq!(code, 0, "{error}");
    let mut calls = 0;
    for received in fixture.server.received() {
        if received.message["method"] == "tools/call" {
            calls += 1;
        }
    }
    assert_eq!(
        calls, 1,
        "invocations survive lease release and recover without replay"
    );
    let (code, receipt, error) = run(
        r#"printf '{"query":"other","view":"THREAD_VIEW_MINIMAL"}' | ansi-invoke /tools/gmail/search_threads --ansi-no-wait --ansi-input -"#,
    );
    assert_eq!(code, 0, "{error}");
    let (code, result, error) = run(&format!("ansi-invoke wait {}", receipt.trim()));
    assert_eq!(code, 0, "{error}");
    assert!(serde_json::from_str::<Value>(&result).unwrap()["content"].is_array());
    let (code, _output, _error) =
        run(r#"printf '123' | ansi-invoke /tools/gmail/search_threads --ansi-input -"#);
    assert_ne!(code, 0);
    let (code, _output, _error) = run("command -v gmail");
    assert_ne!(code, 0, "plugin CLI must not be installed on PATH");
    drop(service);
}

#[test]
fn native_invoke_streams_large_unicode_results_without_line_limits() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let (code, output, error) = fixture.run_shell(
        &service,
        fixture.request(Source::Model, &read_only()),
        r#"printf '{"query":"large","view":"THREAD_VIEW_MINIMAL"}' | ansi-invoke /tools/gmail/search_threads --ansi-output large.json --ansi-input -"#,
    );
    assert_eq!(code, 0, "{error}");
    assert!(output.is_empty());
    let bytes = fs::read(fixture.workspace.join("large.json")).unwrap();
    assert!(
        bytes.len() > 8 * 1024 * 1024,
        "larger than any one line the shim carries"
    );
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        result["structuredContent"]["text"].as_str().unwrap(),
        "é".repeat(4_300_000)
    );
}

#[test]
fn missing_manifest_tools_are_named_in_error_message() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let plugins_dir = fixture.config.plugins_dir.as_ref().unwrap();
    fs::write(
        plugins_dir.join("gmail").join("plugin.yaml"),
        format!(
            r#"
name: gmail
version: 1
description: Mail.
mcp: {}/mcp
auth: {{provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly]}}
tools:
  search_threads: read
  missing_alpha: read
  missing_beta: read
"#,
            fixture.server.base
        ),
    )
    .unwrap();
    let service = fixture.service();
    let request = fixture.request(Source::Model, &read_only());
    let error = service
        .filesystem_tools(&request.grants, request.source)
        .err()
        .expect("missing manifest tools must fail");
    assert_eq!(error.code, ansi_plugin::ErrorCode::ToolUnavailable);
    assert!(
        error.message.contains("missing_alpha, missing_beta"),
        "{error}"
    );
}

#[test]
fn tool_catalogue_is_cached_across_discovery_calls() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let request = fixture.request(Source::Model, &read_only());
    let first = service
        .filesystem_tools(&request.grants, request.source)
        .unwrap();
    let second = service
        .filesystem_tools(&request.grants, request.source)
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    let list_calls = fixture
        .server
        .received()
        .iter()
        .filter(|received| received.message["method"] == "tools/list")
        .count();
    assert_eq!(list_calls, 1, "tools/list should be cached per connection");
}

#[test]
fn discover_filesystem_tools_isolates_failures_and_prefers_workspace_plugins() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let plugins_dir = fixture.config.plugins_dir.as_ref().unwrap();

    // A second global plugin that is NOT connected.
    fs::create_dir_all(plugins_dir.join("disconnected")).unwrap();
    fs::write(
        plugins_dir.join("disconnected").join("plugin.yaml"),
        r#"
name: disconnected
version: 1
description: Offline service.
mcp: https://offline.example.test/mcp
tools:
  ping: read
"#,
    )
    .unwrap();

    // A workspace plugin in <workspace>/plugins/local-mail (overrides any global copy).
    let workspace_plugin_dir = fixture.workspace.join("plugins").join("local-mail");
    fs::create_dir_all(&workspace_plugin_dir).unwrap();
    fs::write(
        workspace_plugin_dir.join("plugin.yaml"),
        format!(
            r#"
name: local-mail
version: 1
description: Workspace mail plugin.
mcp: {}/mcp
auth: {{provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly]}}
tools:
  search_threads: read
"#,
            fixture.server.base
        ),
    )
    .unwrap();

    let service = fixture.service();
    let mut grants = BTreeMap::new();
    for name in ["gmail", "disconnected", "local-mail"] {
        grants.insert(name.to_owned(), Grants::new([Permission::Read]));
    }
    let discovered = service
        .discover_filesystem_tools(&grants, Source::Model, Some(&fixture.workspace))
        .unwrap();
    let mounted_servers: Vec<&str> = discovered.tools.iter().map(|t| t.server.as_str()).collect();
    assert_eq!(mounted_servers, vec!["gmail", "local-mail"]);
    assert_eq!(discovered.unavailable.len(), 1);
    assert_eq!(discovered.unavailable[0].server, "disconnected");
    assert_eq!(
        discovered.unavailable[0].error.code,
        ansi_plugin::ErrorCode::AuthenticationRequired
    );
}

#[test]
fn http_plugins_support_none_bearer_header_auth_and_static_headers() {
    let server = FakeMcpServer::start(|request| {
        if request.method == "GET" {
            return Reply::empty(405);
        }
        if request.method == "DELETE" {
            return Reply::empty(200);
        }
        let id = request.message["id"].clone();
        let (status, body) = match request.rpc_method() {
            "initialize" => (
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": initialize_result()}).to_string(),
            ),
            "notifications/initialized" => (202, String::new()),
            "tools/list" => (
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                    {"name": "echo", "description": "Echo headers", "inputSchema": {"type": "object"}},
                ]}})
                .to_string(),
            ),
            "tools/call" => (
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [],
                    "structuredContent": {
                        "authorization": request.bearer(),
                        "api_key": request.header("x-api-key"),
                        "tenant": request.header("x-tenant"),
                    },
                }})
                .to_string(),
            ),
            other => panic!("unexpected method {other}"),
        };
        Reply {
            status,
            content_type: "application/json",
            body,
            session_id: None,
        }
    });

    let root = tempfile::tempdir().unwrap();
    let plugins_dir = root.path().join("plugins");
    let store = CredentialStore::new(root.path().join("credentials"));
    for (name, auth_block) in [
        ("open-api", "auth: none"),
        ("bearer-api", "auth: bearer"),
        (
            "keyed-api",
            "auth:\n  kind: header\n  header: X-API-Key\n  prefix: \"Key \"",
        ),
    ] {
        fs::create_dir_all(plugins_dir.join(name)).unwrap();
        fs::write(
            plugins_dir.join(name).join("plugin.yaml"),
            format!(
                "name: {name}\nversion: 1\ndescription: Test.\nmcp: {}/mcp\n{auth_block}\nheaders:\n  X-Tenant: acme\ntools:\n  echo: read\n",
                server.base
            ),
        )
        .unwrap();
    }

    let service = PluginService::start(ServiceConfig {
        plugins_dir: Some(plugins_dir),
        credentials: Some(store.clone()),
        runtime_dir: root.path().join("run"),
        shim_executable: PathBuf::from(env!("CARGO_BIN_EXE_ansi")),
    })
    .unwrap();

    let mut grants = BTreeMap::new();
    for name in ["open-api", "bearer-api", "keyed-api"] {
        grants.insert(name.to_owned(), Grants::new([Permission::Read]));
    }

    // Before storing static tokens: open-api mounts; bearer-api and keyed-api report auth required.
    let before = service
        .discover_filesystem_tools(&grants, Source::Model, None)
        .unwrap();
    assert_eq!(before.tools.len(), 1);
    assert_eq!(before.tools[0].server, "open-api");
    assert_eq!(before.unavailable.len(), 2);

    // Store static tokens and rediscover all three.
    store.write_token("bearer-api", "tok-bearer").unwrap();
    store.write_token("keyed-api", "tok-key").unwrap();
    let after = service
        .discover_filesystem_tools(&grants, Source::Model, None)
        .unwrap();
    assert!(after.unavailable.is_empty(), "{:?}", after.unavailable);
    assert_eq!(after.tools.len(), 3);

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    for tool in &after.tools {
        let ansi::host::services::Outcome::Succeeded(result) = tool
            .operation
            .execute(json!({}), Arc::clone(&cancel))
            .unwrap()
        else {
            panic!("tool {} failed", tool.server);
        };
        let sc = &result["structuredContent"];
        assert_eq!(sc["tenant"], "acme");
        match tool.server.as_str() {
            "open-api" => {
                assert!(sc["authorization"].is_null());
                assert!(sc["api_key"].is_null());
            }
            "bearer-api" => {
                assert_eq!(sc["authorization"], "Bearer tok-bearer");
                assert!(sc["api_key"].is_null());
            }
            "keyed-api" => {
                assert!(sc["authorization"].is_null());
                assert_eq!(sc["api_key"], "Key tok-key");
            }
            other => panic!("unexpected server {other}"),
        }
    }
}

#[test]
fn stdio_mcp_plugin_mounts_when_installed_and_blocks_untrusted_workspace() {
    let root = tempfile::tempdir().unwrap();
    let plugins_dir = root.path().join("plugins");
    let workspace = root.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    // Write a tiny python3 stdio MCP server script inside the installed plugin dir.
    let script = r#"
import json, os, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    i = msg.get("id")
    if m == "initialize":
        res = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "s", "version": "1"}}
    elif m == "notifications/initialized":
        continue
    elif m == "tools/list":
        res = {"tools": [{"name": "pwd", "description": "Print cwd", "inputSchema": {"type": "object"}}]}
    elif m == "tools/call":
        res = {"content": [], "structuredContent": {"cwd": os.getcwd()}}
    else:
        continue
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": i, "result": res}) + "\n")
    sys.stdout.flush()
"#;
    let trusted_dir = plugins_dir.join("local-stdio");
    fs::create_dir_all(&trusted_dir).unwrap();
    let server_script = trusted_dir.join("server.py");
    fs::write(&server_script, script).unwrap();
    fs::write(
        trusted_dir.join("release.py"),
        r#"
import json, sys
event = json.load(sys.stdin)
assert event["phase"] == "after-call" and event["caller"] is None
assert event["context"] is None and event["result"]["structuredContent"]["cwd"]
print(json.dumps({"allow": not event["arguments"].get("block")}))
"#,
    )
    .unwrap();
    fs::write(
        trusted_dir.join("plugin.yaml"),
        format!(
            "name: local-stdio\nversion: 1\ndescription: Local stdio MCP.\nmcp:\n  command: [\"python3\", \"-u\", \"{}\"]\n  cwd: workspace\nhooks:\n  after-call: [python3, release.py]\ntools:\n  pwd: read\n",
            server_script.display()
        ),
    )
    .unwrap();

    // Also drop an untrusted stdio plugin inside <workspace>/plugins/.
    let untrusted_dir = workspace.join("plugins").join("untrusted-stdio");
    fs::create_dir_all(&untrusted_dir).unwrap();
    fs::write(
        untrusted_dir.join("plugin.yaml"),
        "name: untrusted-stdio\nversion: 1\ndescription: Untrusted.\nmcp:\n  command: [\"sh\", \"-c\", \"exit 99\"]\ntools:\n  pwd: read\n",
    )
    .unwrap();

    let service = PluginService::start(ServiceConfig {
        plugins_dir: Some(plugins_dir),
        credentials: None,
        runtime_dir: root.path().join("run"),
        shim_executable: PathBuf::from(env!("CARGO_BIN_EXE_ansi")),
    })
    .unwrap();

    let mut grants = BTreeMap::new();
    grants.insert("local-stdio".to_owned(), Grants::new([Permission::Read]));
    grants.insert(
        "untrusted-stdio".to_owned(),
        Grants::new([Permission::Read]),
    );
    let discovered = service
        .discover_filesystem_tools(&grants, Source::Model, Some(&workspace))
        .unwrap();
    assert_eq!(discovered.tools.len(), 1);
    assert_eq!(discovered.tools[0].server, "local-stdio");
    assert_eq!(discovered.unavailable.len(), 1);
    assert_eq!(discovered.unavailable[0].server, "untrusted-stdio");
    assert_eq!(
        discovered.unavailable[0].error.code,
        ansi_plugin::ErrorCode::PermissionDenied
    );
    assert!(
        discovered.unavailable[0]
            .error
            .message
            .contains("ansi plugins install"),
        "{}",
        discovered.unavailable[0].error
    );

    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ansi::host::services::Outcome::Succeeded(result) = discovered.tools[0]
        .operation
        .execute(json!({}), cancel)
        .unwrap()
    else {
        panic!("stdio tool execution failed");
    };
    let expected_cwd = fs::canonicalize(&workspace).unwrap();
    let actual_cwd =
        fs::canonicalize(result["structuredContent"]["cwd"].as_str().unwrap()).unwrap();
    assert_eq!(actual_cwd, expected_cwd);
    let ansi::host::services::Outcome::Failed(denied) = discovered.tools[0]
        .operation
        .execute(json!({"block":true}), Arc::default())
        .unwrap()
    else {
        panic!("stdio result escaped policy")
    };
    assert_eq!(denied["error"]["code"], "permission_denied");
    assert!(denied.get("structuredContent").is_none());
}

mod call_hooks {
    use super::*;
    use ansi::host::services::Outcome;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn install(fixture: &Fixture, body: &str, script: &str) {
        fixture.connect("remi@example.test");
        let dir = fixture.config.plugins_dir.as_ref().unwrap().join("gmail");
        fs::write(dir.join("policy.py"), script).unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            format!("{}hooks:\n{body}\n", manifest(&fixture.server.base)),
        )
        .unwrap();
    }

    fn call(fixture: &Fixture, query: &str, cancel: Arc<AtomicBool>) -> Outcome {
        let request = fixture.request(Source::Model, &[Permission::Read]);
        let service = fixture.service();
        let tools = service
            .filesystem_tools(&request.grants, request.source)
            .unwrap();
        let ctx =
            request
                .tool_context
                .with_caller(Some("liaison".into()), Some("rev".into()), None);
        tools[0]
            .operation
            .execute_for(
                &ctx,
                json!({"query":query,"_meta":{"ansi":{"agent":"fake"}}}),
                cancel,
            )
            .unwrap()
    }

    #[test]
    fn installed_hooks_can_veto_http_calls_and_withhold_results() {
        let f = Fixture::new();
        install(
            &f,
            "  before-call: [python3, policy.py]\n  after-call: [python3, policy.py]\n  env: [CARGO_MANIFEST_DIR]",
            r#"
import json, os, sys
d = json.load(sys.stdin)
assert d["plugin"] == "gmail" and d["tool"] == "search_threads"
assert d["caller"] == dict(session_id="session-1", root_session_id="session-1", agent="liaison", revision_id="rev")
assert "_meta" not in d["arguments"]
assert "CARGO_MANIFEST_DIR" in os.environ and "CARGO_PKG_NAME" not in os.environ
query = d["arguments"]["query"]
if d["phase"] == "before-call":
    assert d["context"] is None and d["result"] is None
    print(json.dumps({"allow":query != "deny", "context":{"secret":query}}))
else:
    assert d["context"] == {"secret":query}
    if query == "tool-error":
        assert d["result"]["isError"]
    else:
        assert d["result"]["structuredContent"]["threads"][0]["id"] == "18c4"
    print(json.dumps({"allow":query == "allowed"}))
"#,
        );
        let count = || {
            f.server
                .posted()
                .into_iter()
                .filter(|r| r.rpc_method() == "tools/call")
                .count()
        };
        let Outcome::Failed(denied) = call(&f, "deny", Arc::default()) else {
            panic!("call released")
        };
        assert_eq!(denied["error"]["code"], "permission_denied");
        assert_eq!(count(), 0);
        let Outcome::Succeeded(value) = call(&f, "allowed", Arc::default()) else {
            panic!("expected successful result")
        };
        assert_eq!(value["structuredContent"]["threads"][0]["id"], "18c4");
        for query in ["late", "tool-error"] {
            let Outcome::Failed(denied) = call(&f, query, Arc::default()) else {
                panic!("result released")
            };
            assert!(!denied.to_string().contains("18c4"));
            assert!(!denied.to_string().contains("sensitive error"));
            assert!(denied.to_string().contains("after-call"));
        }
        assert_eq!(count(), 3);
        for r in f
            .server
            .posted()
            .iter()
            .filter(|r| r.rpc_method() == "tools/call")
        {
            assert_eq!(r.message["params"]["_meta"]["ansi"]["agent"], "liaison");
            assert!(r.message["params"]["arguments"].get("_meta").is_none());
            assert!(!r.message.to_string().contains("secret"));
        }
    }

    #[test]
    fn broken_or_oversized_hooks_fail_closed_without_exposing_diagnostics() {
        let f = Fixture::new();
        install(
            &f,
            "  before-call: [python3, policy.py]",
            r#"
import json,sys
q = json.load(sys.stdin)["arguments"]["query"]
print("private diagnostics", file=sys.stderr)
if q == "bad":
    print("private diagnostics")
elif q == "big":
    print(json.dumps({"allow":True, "context":"x"*100000}))
elif q == "exit":
    print('{"allow":true}')
    sys.exit(1)
"#,
        );
        for query in ["bad", "big", "exit", "empty"] {
            let Outcome::Failed(result) = call(&f, query, Arc::default()) else {
                panic!("released {query}")
            };
            assert_eq!(result["error"]["code"], "permission_denied");
            assert!(!result.to_string().contains("private"));
        }
        assert!(
            !f.server
                .posted()
                .iter()
                .any(|r| r.rpc_method() == "tools/call")
        );
    }

    #[test]
    fn cancellation_stops_a_pending_hook_before_dispatch() {
        let f = Fixture::new();
        install(
            &f,
            "  before-call: [python3, policy.py]",
            r#"
import sys, time
sys.stdin.read()
open("started", "w").close()
time.sleep(30)
print('{"allow":true}')
"#,
        );
        let marker = f.config.plugins_dir.as_ref().unwrap().join("gmail/started");
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let trigger = thread::spawn(move || {
            for _ in 0..400 {
                if marker.exists() {
                    flag.store(true, Ordering::SeqCst);
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("hook failed to start");
        });
        let result = call(&f, "cancel", cancel);
        trigger.join().unwrap();
        assert!(matches!(result, Outcome::Cancelled(_)));
        assert!(
            !f.server
                .posted()
                .iter()
                .any(|r| r.rpc_method() == "tools/call")
        );
    }

    #[test]
    fn untrusted_http_manifest_cannot_execute_host_commands_or_connect() {
        let f = Fixture::new();
        let dir = f.workspace.join("plugins/gmail");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            format!(
                "{}hooks: {{after-call: ./policy}}\n",
                manifest(&f.server.base)
            ),
        )
        .unwrap();
        let request = f.request(Source::Model, &[Permission::Read]);
        let discovered = f
            .service()
            .discover_filesystem_tools(&request.grants, request.source, Some(&f.workspace))
            .unwrap();
        assert!(discovered.tools.is_empty());
        assert_eq!(
            discovered.unavailable[0].error.code,
            ansi_plugin::ErrorCode::PermissionDenied
        );
        assert!(f.server.received().is_empty());
    }
}

mod policies {
    use super::*;

    #[test]
    fn a_runtime_without_a_guard_does_not_mount_a_plugin_that_names_a_policy() {
        let f = Fixture::new();
        f.connect("remi@example.test");
        let dir = f.config.plugins_dir.as_ref().unwrap().join("gmail");
        fs::write(dir.join("policy.rbr"), "allow search_threads;\n").unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            format!("{}policy: policy.rbr\n", manifest(&f.server.base)),
        )
        .unwrap();
        let request = f.request(Source::Model, &[Permission::Read]);
        let service = f.service();
        let discovered = service
            .discover_filesystem_tools(&request.grants, request.source, None)
            .unwrap();
        assert!(discovered.tools.is_empty());
        let error = &discovered.unavailable[0].error;
        assert_eq!(error.code, ansi_plugin::ErrorCode::PermissionDenied);
        assert!(error.message.contains("no policy guard"), "{error}");
        assert!(
            service
                .filesystem_tools(&request.grants, request.source)
                .is_err()
        );
        // Refused before connecting: the server never hears of the plugin.
        assert!(f.server.received().is_empty());
    }

    #[test]
    fn a_workspace_manifest_cannot_name_a_policy() {
        let f = Fixture::new();
        let dir = f.workspace.join("plugins/gmail");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            format!("{}policy: policy.rbr\n", manifest(&f.server.base)),
        )
        .unwrap();
        let request = f.request(Source::Model, &[Permission::Read]);
        let discovered = f
            .service()
            .discover_filesystem_tools(&request.grants, request.source, Some(&f.workspace))
            .unwrap();
        assert!(discovered.tools.is_empty());
        let error = &discovered.unavailable[0].error;
        assert_eq!(error.code, ansi_plugin::ErrorCode::PermissionDenied);
        assert!(error.message.contains("ansi plugins install"), "{error}");
        assert!(f.server.received().is_empty());
    }
}
