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
    CredentialStore, DiscoveredPlugins, LazyPluginService, LeaseRequest, PluginJournal,
    PluginService, ProviderKey, Registration, ServiceConfig, StoredCredential,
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
                if message["params"]["arguments"]["query"] == "slow" {
                    thread::sleep(Duration::from_millis(500));
                }
                if message["params"]["arguments"]["query"] == "held" {
                    ARRIVED.store(true, std::sync::atomic::Ordering::SeqCst);
                    let until = std::time::Instant::now() + Duration::from_secs(5);
                    while HELD.load(std::sync::atomic::Ordering::SeqCst)
                        && std::time::Instant::now() < until
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                if message["params"]["arguments"]["query"] == "transport-error" {
                    return Reply::empty(500);
                }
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

/// Keeps the call with the query `held` at the server until a test lets
/// it go, so that the test decides when a call in flight ends.
static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Whether the call with the query `held` has reached the server. The
/// server logs a request only once it has answered it.
static ARRIVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
    /// The policies that govern this fixture's callers, outermost first.
    policies: Vec<ansi_host::project_revision::PolicySources>,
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
            guard: None,
        };
        Fixture {
            server,
            workspace,
            journal: Arc::new(MemoryJournal::default()),
            config,
            store,
            web_search: None,
            policies: Vec::new(),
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
            policies: self.policies.clone(),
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
        guard: None,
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
        guard: None,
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

/// Calls `search_threads` as the agent `liaison`, with a `_meta` the model
/// tried to supply.
fn search_as_liaison(
    fixture: &Fixture,
    query: &str,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> ansi::host::services::Outcome {
    let request = fixture.request(Source::Model, &[Permission::Read]);
    let service = fixture.service();
    let tools = service
        .discover_governed_tools(&request.grants, request.source, None, &request.policies)
        .unwrap()
        .tools;
    let ctx = request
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

    use super::search_as_liaison as call;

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
    use super::search_as_liaison as call;
    use super::*;
    use ansi::host::services::Outcome;
    use ansi::host::services::mcp::{
        CallGuard, CallOutcome, CallPolicy, Denial, GuardError, GuardedCall, Permit, PolicySource,
    };
    use ansi_host::project_revision::PolicySources;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A stand-in policy engine. It decides by the `query` argument and
    /// remembers everything the runtime tells it.
    #[derive(Clone, Debug, Default)]
    struct Recorder(Arc<Log>);

    #[derive(Debug, Default)]
    struct Log {
        loaded: Mutex<Vec<Value>>,
        heard: Mutex<Vec<String>>,
        stores: Mutex<Vec<Option<PathBuf>>>,
        cancel: Mutex<Option<Arc<AtomicBool>>>,
    }

    impl Recorder {
        fn heard(&self) -> Vec<String> {
            self.0.heard.lock().unwrap().clone()
        }
    }

    impl CallGuard for Recorder {
        fn load(&self, source: &PolicySource<'_>) -> Result<Arc<dyn CallPolicy>, GuardError> {
            let mut layers = Vec::new();
            for layer in source.layers {
                let text = &layer.files[layer.entry];
                if text.contains("send_everything") {
                    return Err(GuardError::new(format!(
                        "{}:1: unknown tool `send_everything`",
                        layer.name
                    )));
                }
                layers.push(json!({"name": layer.name, "files": layer.files}));
            }
            let tools: Vec<Value> = source
                .tools
                .iter()
                .map(|tool| json!({"plugin": tool.plugin, "name": tool.name, "schema": tool.input_schema}))
                .collect();
            self.0
                .loaded
                .lock()
                .unwrap()
                .push(json!({"layers": layers, "tools": tools}));
            Ok(Arc::new(self.clone()))
        }
    }

    impl CallPolicy for Recorder {
        fn before_call(&self, call: &GuardedCall<'_>) -> Result<Permit, Denial> {
            let query = call.arguments["query"].as_str().unwrap();
            let caller = match call.caller {
                Some(caller) => format!(
                    "by {} in {} under {} at {}",
                    caller.agent.as_deref().unwrap_or("a person"),
                    caller.session_id,
                    caller.root_session_id,
                    caller.revision_id.as_deref().unwrap_or("no revision"),
                ),
                None => "outside any session".to_owned(),
            };
            self.0.heard.lock().unwrap().push(format!(
                "ask {}.{} {query} {caller}",
                call.plugin, call.tool
            ));
            assert!(call.arguments.get("_meta").is_none());
            self.0
                .stores
                .lock()
                .unwrap()
                .push(call.store.map(std::path::Path::to_path_buf));
            match query {
                "deny" => Err(Denial::denied("Look the thread up first.").with_record(
                    json!({"policy": "v1", "rule": "gmail.search_threads.deny", "call": query}),
                )),
                "ask" => Err(Denial::approval_required("Search every mailbox?")),
                "undecided" => Err(Denial::unavailable("An earlier call is unresolved.")),
                _ => {
                    if query == "slow"
                        && let Some(cancel) = self.0.cancel.lock().unwrap().as_ref()
                    {
                        cancel.store(true, Ordering::SeqCst);
                    }
                    Ok(Permit::new(format!("permit-{query}")).with_record(json!({
                        "policy": "v1",
                        "rule": format!("{}.{}", call.plugin, call.tool),
                        "call": query,
                    })))
                }
            }
        }

        fn after_call(&self, _call: &GuardedCall<'_>, permit: &Permit, outcome: CallOutcome<'_>) {
            let outcome = match outcome {
                CallOutcome::Returned(result) => {
                    format!(
                        "returned {}",
                        result["structuredContent"]["threads"][0]["id"]
                    )
                }
                CallOutcome::ToolError(result) => format!("tool error {}", result["isError"]),
                CallOutcome::Unknown => "unknown".to_owned(),
            };
            self.0
                .heard
                .lock()
                .unwrap()
                .push(format!("{} {outcome}", permit.id()));
        }
    }

    /// One policy as a revision pins it.
    fn policy(name: &str, text: &str) -> PolicySources {
        PolicySources {
            name: name.to_owned(),
            files: BTreeMap::from([("policy.rbr".to_owned(), text.to_owned())]),
        }
    }

    /// Puts the fixture's callers under the project's policy and gives the
    /// runtime the recorder as its guard.
    fn guarded(fixture: &mut Fixture, text: &str) -> Recorder {
        fixture.connect("remi@example.test");
        fixture.policies = vec![policy("agents/policy.rbr", text)];
        let recorder = Recorder::default();
        fixture.config.guard = Some(Arc::new(recorder.clone()));
        recorder
    }

    /// What the service mounts for the fixture's agent.
    fn discovered(fixture: &Fixture, request: &LeaseRequest) -> DiscoveredPlugins {
        fixture
            .service()
            .discover_governed_tools(&request.grants, request.source, None, &request.policies)
            .unwrap()
    }

    fn calls_received(fixture: &Fixture) -> usize {
        fixture
            .server
            .posted()
            .iter()
            .filter(|request| request.rpc_method() == "tools/call")
            .count()
    }

    fn failure(outcome: Outcome) -> Value {
        let Outcome::Failed(failure) = outcome else {
            panic!("the call was not stopped")
        };
        failure["error"].clone()
    }

    #[test]
    fn the_guard_decides_each_call_and_a_denied_call_never_reaches_the_server() {
        let mut f = Fixture::new();
        let guard = guarded(&mut f, "allow gmail.search_threads;\n");

        let Outcome::Succeeded(result) = call(&f, "pilot", Arc::default()) else {
            panic!("the permitted call did not succeed")
        };
        assert_eq!(result["structuredContent"]["threads"][0]["id"], "18c4");
        assert_eq!(calls_received(&f), 1);

        for (query, code, message) in [
            ("deny", "policy_denied", "Look the thread up first."),
            ("ask", "approval_required", "Search every mailbox?"),
            (
                "undecided",
                "policy_unavailable",
                "An earlier call is unresolved.",
            ),
        ] {
            let error = failure(call(&f, query, Arc::default()));
            assert_eq!(error["code"], code);
            assert_eq!(error["message"], message);
        }
        assert_eq!(calls_received(&f), 1);

        let asked = "by liaison in session-1 under session-1 at rev";
        assert_eq!(
            guard.heard(),
            [
                format!("ask gmail.search_threads pilot {asked}"),
                "permit-pilot returned \"18c4\"".to_owned(),
                format!("ask gmail.search_threads deny {asked}"),
                format!("ask gmail.search_threads ask {asked}"),
                format!("ask gmail.search_threads undecided {asked}"),
            ]
        );
    }

    #[test]
    fn a_shell_is_given_the_policys_message_and_the_server_is_not_called() {
        let mut f = Fixture::new();
        guarded(&mut f, "allow gmail.search_threads;\n");
        let service = f.service();
        let request = f.request(Source::Model, &[Permission::Read]);

        let (code, stdout, stderr) = f.run_shell(
            &service,
            request.clone(),
            r#"printf '{"query":"deny"}' | ansi-invoke /tools/gmail/search_threads --ansi-input -"#,
        );
        assert_ne!(code, 0);
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.contains("policy_denied"), "{stderr}");
        assert!(stderr.contains("Look the thread up first."), "{stderr}");
        assert_eq!(calls_received(&f), 0);

        let (code, stdout, stderr) = f.run_shell(
            &service,
            request,
            r#"printf '{"query":"pilot"}' | ansi-invoke /tools/gmail/search_threads --ansi-input -"#,
        );
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("18c4"), "{stdout}");
        assert_eq!(calls_received(&f), 1);
    }

    /// Sends a call through the action broker, as a session's shell does,
    /// and returns the invocation the journal names it by.
    fn submit(
        broker: &Arc<ansi::host::services::ActionBroker>,
        ctx: &ansi::host::services::Context,
        search: &Arc<dyn ansi::host::services::Operation>,
        query: &str,
    ) -> String {
        let id = ansi_ninep::ActionId::new("gmail", "search_threads").unwrap();
        let admitted = broker
            .submit(
                &id,
                Some("read"),
                None,
                ctx,
                search,
                None,
                json!({"query": query}),
            )
            .unwrap();
        let ansi_ninep::ActionOutcome::Admitted { invocation, .. } = admitted else {
            panic!("the call was not admitted")
        };
        invocation.id().to_string()
    }

    /// What the journal keeps of how `invocation` ended, once it has.
    fn ended(fixture: &Fixture, invocation: &str) -> Option<serde_json::Map<String, Value>> {
        let journal =
            ansi_dispatch::Dispatch::open(fixture._root.path().join("journal.sqlite")).unwrap();
        journal
            .get_event(&format!("ansi.action.finished:{invocation}"))
            .unwrap()
            .map(|event| event.payload)
    }

    /// Waits for `condition`, which must come true within five seconds.
    fn wait_for<T>(what: &str, mut condition: impl FnMut() -> Option<T>) -> T {
        let until = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(found) = condition() {
                return found;
            }
            assert!(std::time::Instant::now() < until, "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Makes one call through the action broker and returns what the
    /// journal keeps of how it ended.
    fn journaled(fixture: &Fixture, query: &str) -> serde_json::Map<String, Value> {
        let request = fixture.request(Source::Model, &[Permission::Read]);
        let tools = discovered(fixture, &request).tools;
        let ctx =
            request
                .tool_context
                .with_caller(Some("liaison".into()), Some("rev".into()), None);
        let broker = Arc::new(ansi::host::services::ActionBroker::new());
        let invocation = submit(&broker, &ctx, &tools[0].operation, query);
        wait_for("the call did not end", || ended(fixture, &invocation))
    }

    #[test]
    fn calls_in_flight_from_one_context_each_journal_their_own_decision() {
        let mut f = Fixture::new();
        guarded(&mut f, "allow gmail.search_threads;\n");
        let request = f.request(Source::Model, &[Permission::Read]);
        let tools = discovered(&f, &request).tools;
        let ctx =
            request
                .tool_context
                .with_caller(Some("liaison".into()), Some("rev".into()), None);
        let broker = Arc::new(ansi::host::services::ActionBroker::new());
        let search = &tools[0].operation;

        // The first call is permitted and stays at the server.
        let permitted = submit(&broker, &ctx, search, "held");
        wait_for("the permitted call did not reach the server", || {
            super::ARRIVED.load(Ordering::SeqCst).then_some(())
        });
        // The second, from the same context, is denied and ends first.
        let denied = submit(&broker, &ctx, search, "deny");
        let denied = wait_for("the denied call did not end", || ended(&f, &denied));
        assert!(
            ended(&f, &permitted).is_none(),
            "the permitted call is still at the server"
        );
        super::HELD.store(false, Ordering::SeqCst);
        let permitted = wait_for("the permitted call did not end", || ended(&f, &permitted));

        // Each event carries the decision of its own call. A place shared
        // by the two would give the first call the second's denial, or
        // nothing at all.
        assert_eq!(denied["state"], "failed");
        assert_eq!(
            denied.get("policy"),
            Some(&json!({
                "decision": "policy_denied",
                "record": {"policy": "v1", "rule": "gmail.search_threads.deny", "call": "deny"},
            }))
        );
        assert_eq!(permitted["state"], "succeeded");
        assert_eq!(
            permitted.get("policy"),
            Some(&json!({
                "decision": "permitted",
                "record": {"policy": "v1", "rule": "gmail.search_threads", "call": "held"},
            }))
        );
        assert_eq!(calls_received(&f), 1);
    }

    #[test]
    fn the_journal_names_the_decision_and_the_guards_record_with_each_guarded_call() {
        let mut f = Fixture::new();
        guarded(&mut f, "allow gmail.search_threads;\n");

        let permitted = journaled(&f, "pilot");
        assert_eq!(permitted["state"], "succeeded");
        assert_eq!(
            permitted["policy"],
            json!({"decision": "permitted", "record": {"policy": "v1", "rule": "gmail.search_threads", "call": "pilot"}})
        );

        let denied = journaled(&f, "deny");
        assert_eq!(denied["state"], "failed");
        assert_eq!(
            denied["policy"],
            json!({"decision": "policy_denied", "record": {"policy": "v1", "rule": "gmail.search_threads.deny", "call": "deny"}})
        );

        // A guard that publishes nothing still has its decision named.
        let asked = journaled(&f, "ask");
        assert_eq!(asked["policy"], json!({"decision": "approval_required"}));

        // A call no policy governs says nothing about one.
        let unguarded = Fixture::new();
        unguarded.connect("remi@example.test");
        assert!(journaled(&unguarded, "pilot").get("policy").is_none());
    }

    #[test]
    fn the_guard_is_told_which_database_journals_the_callers_session() {
        let mut f = Fixture::new();
        let guard = guarded(&mut f, "allow gmail.search_threads;\n");
        let request = f.request(Source::Model, &[Permission::Read]);
        let tools = discovered(&f, &request).tools;
        let search = &tools[0].operation;

        // One guard and one session name, journaled by two runtimes. The
        // store is told with each call: a guard that kept the first one it
        // saw would mix the two sessions.
        let one = f._root.path().join("one").join("ansi.sqlite");
        let other = f._root.path().join("other").join("ansi.sqlite");
        for database in [&one, &other, &one] {
            let ctx = ansi::host::services::Context::new(
                "session-1".into(),
                "run-1".into(),
                database.clone(),
            )
            .with_caller(Some("liaison".into()), Some("rev".into()), None);
            search
                .execute_for(&ctx, json!({"query": "pilot"}), Arc::default())
                .unwrap();
        }
        // A call made outside any session has no caller and no database.
        search
            .execute(json!({"query": "pilot"}), Arc::default())
            .unwrap();

        assert_ne!(one, other);
        assert_eq!(
            *guard.0.stores.lock().unwrap(),
            [Some(one.clone()), Some(other), Some(one), None]
        );
        let asked: Vec<String> = guard
            .heard()
            .into_iter()
            .filter(|line| line.starts_with("ask "))
            .collect();
        assert_eq!(
            asked[3],
            "ask gmail.search_threads pilot outside any session"
        );
    }

    #[test]
    fn the_guard_loads_the_callers_policies_once_with_every_tool_the_caller_is_given() {
        let mut f = Fixture::new();
        let guard = guarded(&mut f, "allow gmail.search_threads;\n");
        f.policies.push(policy(
            "agents/liaison/policy.rbr",
            "deny notes.search_threads;\n",
        ));
        // A second plugin on the same server, granted to the same agent.
        let notes = f.config.plugins_dir.as_ref().unwrap().join("notes");
        fs::create_dir_all(&notes).unwrap();
        fs::write(
            notes.join("plugin.yaml"),
            manifest(&f.server.base).replace("name: gmail", "name: notes"),
        )
        .unwrap();
        let mut request = f.request(Source::Model, &[Permission::Read]);
        request
            .grants
            .insert("notes".to_owned(), Grants::new([Permission::Read]));

        let mounted: Vec<String> = discovered(&f, &request)
            .tools
            .iter()
            .map(|tool| format!("{}.{}", tool.server, tool.tool))
            .collect();
        assert_eq!(mounted, ["gmail.search_threads", "notes.search_threads"]);

        // One load for the caller, not one per plugin: the project's policy
        // first, then the agent's, and only the tools the agent's grants
        // let it call.
        let schema = json!({"type": "object", "required": ["query"]});
        assert_eq!(
            *guard.0.loaded.lock().unwrap(),
            [json!({
                "layers": [
                    {"name": "agents/policy.rbr", "files": {"policy.rbr": "allow gmail.search_threads;\n"}},
                    {"name": "agents/liaison/policy.rbr", "files": {"policy.rbr": "deny notes.search_threads;\n"}},
                ],
                "tools": [
                    {"plugin": "gmail", "name": "search_threads", "schema": schema},
                    {"plugin": "notes", "name": "search_threads", "schema": schema},
                ],
            })]
        );
    }

    #[test]
    fn a_caller_no_policy_governs_is_not_put_to_the_guard() {
        let mut f = Fixture::new();
        let guard = guarded(&mut f, "allow gmail.search_threads;\n");
        f.policies.clear();

        assert!(matches!(
            call(&f, "deny", Arc::default()),
            Outcome::Succeeded(_)
        ));
        assert_eq!(calls_received(&f), 1);
        assert!(guard.0.loaded.lock().unwrap().is_empty());
        assert!(guard.heard().is_empty());
    }

    #[test]
    fn the_guard_hears_how_every_permitted_call_ended() {
        let mut f = Fixture::new();
        let guard = guarded(&mut f, "allow gmail.search_threads;\n");

        assert!(matches!(
            call(&f, "tool-error", Arc::default()),
            Outcome::Failed(_)
        ));
        assert!(matches!(
            call(&f, "transport-error", Arc::default()),
            Outcome::Failed(_)
        ));
        // The policy permits the call, then the caller gives up while the
        // server is still working.
        let cancel = Arc::new(AtomicBool::new(false));
        *guard.0.cancel.lock().unwrap() = Some(cancel.clone());
        assert!(matches!(call(&f, "slow", cancel), Outcome::Cancelled(_)));

        let outcomes: Vec<String> = guard
            .heard()
            .into_iter()
            .filter(|line| line.starts_with("permit-"))
            .collect();
        assert_eq!(
            outcomes,
            [
                "permit-tool-error tool error true",
                "permit-transport-error unknown",
                "permit-slow unknown",
            ]
        );

        // Exactly once: the server finishes the cancelled call later, and
        // the guard is not told a second time.
        thread::sleep(Duration::from_millis(700));
        let slow = guard
            .heard()
            .into_iter()
            .filter(|line| line.starts_with("permit-slow"))
            .count();
        assert_eq!(slow, 1);
    }

    #[test]
    fn hooks_run_before_the_guard_and_cannot_hide_an_outcome_from_it() {
        let mut f = Fixture::new();
        let guard = guarded(&mut f, "allow gmail.search_threads;\n");
        let dir = f.config.plugins_dir.as_ref().unwrap().join("gmail");
        fs::write(
            dir.join("plugin.yaml"),
            format!(
                "{}hooks:\n  before-call: [python3, hook.py]\n  after-call: [python3, hook.py]\n",
                manifest(&f.server.base)
            ),
        )
        .unwrap();
        fs::write(
            dir.join("hook.py"),
            r#"
import json, sys
d = json.load(sys.stdin)
query = d["arguments"]["query"]
if d["phase"] == "before-call":
    print(json.dumps({"allow": query != "vetoed"}))
else:
    print(json.dumps({"allow": query != "withheld"}))
"#,
        )
        .unwrap();

        // A call the hook vetoes is never put to the guard, so the guard
        // does not remember a call that was not sent.
        assert_eq!(
            failure(call(&f, "vetoed", Arc::default()))["code"],
            "permission_denied"
        );
        assert_eq!(calls_received(&f), 0);
        assert!(guard.heard().is_empty());

        // A result the hook withholds from the agent still happened.
        assert_eq!(
            failure(call(&f, "withheld", Arc::default()))["code"],
            "permission_denied"
        );
        assert_eq!(calls_received(&f), 1);
        assert_eq!(guard.heard()[1], "permit-withheld returned \"18c4\"");
    }

    #[test]
    fn policies_that_do_not_load_leave_the_caller_without_plugin_tools() {
        let mut f = Fixture::new();
        guarded(&mut f, "allow gmail.search_threads;\n");
        f.policies.push(policy(
            "agents/liaison/policy.rbr",
            "allow gmail.send_everything;\n",
        ));
        let request = f.request(Source::Model, &[Permission::Read]);
        let discovered = discovered(&f, &request);
        assert!(discovered.tools.is_empty());
        assert_eq!(discovered.unavailable[0].server, "gmail");
        let error = &discovered.unavailable[0].error;
        assert_eq!(error.code, ansi_plugin::ErrorCode::PermissionDenied);
        assert!(error.message.contains("could not be loaded"), "{error}");
        assert!(
            error
                .message
                .contains("agents/liaison/policy.rbr:1: unknown tool"),
            "{error}"
        );
        assert_eq!(calls_received(&f), 0);
    }

    #[test]
    fn a_runtime_without_a_guard_mounts_no_plugin_tools_for_a_governed_caller() {
        let mut f = Fixture::new();
        f.connect("remi@example.test");
        f.policies = vec![policy("agents/policy.rbr", "allow gmail.search_threads;\n")];
        let request = f.request(Source::Model, &[Permission::Read]);
        let discovered = discovered(&f, &request);
        assert!(discovered.tools.is_empty());
        assert_eq!(discovered.unavailable[0].server, "gmail");
        let error = &discovered.unavailable[0].error;
        assert_eq!(error.code, ansi_plugin::ErrorCode::PermissionDenied);
        assert!(error.message.contains("no policy guard"), "{error}");
        // Refused before connecting: the server never hears of the plugin.
        assert!(f.server.received().is_empty());

        // The same runtime still serves a caller no policy governs.
        f.policies.clear();
        assert!(matches!(
            call(&f, "pilot", Arc::default()),
            Outcome::Succeeded(_)
        ));
    }

    #[test]
    fn a_caller_whose_policy_cannot_be_read_is_told_why_nothing_is_mounted() {
        let withheld = DiscoveredPlugins::withheld(
            ["notes".to_owned(), "gmail".to_owned()],
            "policy file is not a regular file or directory: agents/policy.rbr",
        );
        assert!(withheld.tools.is_empty());
        let reported: Vec<(&str, &str)> = withheld
            .unavailable
            .iter()
            .map(|plugin| (plugin.server.as_str(), plugin.error.message.as_str()))
            .collect();
        assert_eq!(
            reported,
            [
                (
                    "gmail",
                    "policy file is not a regular file or directory: agents/policy.rbr"
                ),
                (
                    "notes",
                    "policy file is not a regular file or directory: agents/policy.rbr"
                ),
            ]
        );
    }
}
