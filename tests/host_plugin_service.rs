use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ansi::host::plugins::{
    CredentialStore, InvokeRequest, LazyPluginService, LeaseRequest, PluginJournal, PluginService,
    ProviderKey, Registration, ServiceConfig, StoredCredential, WEB_COMPLETED_EVENT,
    WEB_STARTED_EVENT,
};
use ansi_agent::{AbortReason, AbortSignal, CommandRunner, ShellContext, SystemCommandRunner};
use ansi_journal::DraftEvent;
use ansi_plugin::{ErrorCode, Grants, OAuthProvider, Permission, Source};
use serde_json::{Value, json};

struct Active;

impl AbortSignal for Active {
    fn reason(&self) -> Option<AbortReason> {
        None
    }
}

#[derive(Clone, Debug)]
struct Received {
    bearer: Option<String>,
    message: Value,
}

/// A fake MCP server and attachment endpoint on one port.
struct FakeServer {
    base: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl FakeServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    return;
                };
                let log = Arc::clone(&log);
                thread::spawn(move || serve_one(stream, &log));
            }
        });
        FakeServer { base, received }
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

fn serve_one(mut stream: TcpStream, log: &Mutex<Vec<Received>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("").to_owned();
    let mut length = 0;
    let mut bearer = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("authorization") {
                bearer = Some(value.trim().to_owned());
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    log.lock().unwrap().push(Received {
        bearer: bearer.clone(),
        message: message.clone(),
    });
    let (status, body) = if bearer.as_deref() != Some("Bearer at-fresh") {
        (401, json!({"error": "invalid_token"}).to_string())
    } else if method == "GET" && path.starts_with("/attachments/") {
        (
            200,
            json!({"attachmentId": "ATT1", "size": 5, "data": "aGVsbG8"}).to_string(),
        )
    } else if method == "GET" {
        (405, String::new())
    } else if method == "DELETE" {
        (200, String::new())
    } else {
        let id = message["id"].clone();
        match message["method"].as_str().unwrap_or("") {
            "initialize" => (
                200,
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "fake", "version": "0"},
                }})
                .to_string(),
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
        }
    };
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).unwrap();
    let _ = stream.shutdown(Shutdown::Both);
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
version: 2
description: Search and read Gmail, download attachments.
server: {{transport: http, url: {base}/mcp}}
auth: {{provider: google, scopes: [https://www.googleapis.com/auth/gmail.readonly]}}
commands:
  search:
    tool: search_threads
    permission: read
    args:
      - {{field: query, positional: true}}
      - {{field: pageSize, flag: limit, default: 20, max: 50, kind: int}}
    fixed: {{view: THREAD_VIEW_MINIMAL}}
    output: {{table: [id, subject], rows: threads, cursor: nextPageToken}}
  attachment.download:
    http: {{method: GET, url: "{base}/attachments/{{messageId}}/{{id}}"}}
    permission: read
    args:
      - {{field: messageId, positional: true}}
      - {{field: id, positional: true}}
    output: {{file: data, encoding: base64url, flag: output}}
  draft.send:
    tool: send_draft
    permission: sensitive
    args:
      - {{field: draftId, positional: true}}
    output: {{fields: [id]}}
"#
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Fixture {
    _root: tempfile::TempDir,
    server: FakeServer,
    workspace: PathBuf,
    journal: Arc<MemoryJournal>,
    config: ServiceConfig,
    store: CredentialStore,
    web_search: Option<ansi_agent::WebSearchConfig>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let server = FakeServer::start();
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
        let context = ShellContext {
            event_id: Some("tool_call:bash-1".to_owned()),
            environment: lease.environment.clone(),
            explicit_timeout: false,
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
        service.release(&lease.token);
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
fn a_forged_or_released_token_is_refused() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let reply = service.invoke(&InvokeRequest {
        token: "forged".to_owned(),
        plugin: "gmail".to_owned(),
        argv: vec!["search".to_owned(), "x".to_owned()],
        cwd: String::new(),
    });
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());
    let lease = service
        .lease(fixture.request(Source::Model, &read_only()))
        .unwrap();
    service.release(&lease.token);
    let reply = service.invoke(&InvokeRequest {
        token: lease.token,
        plugin: "gmail".to_owned(),
        argv: vec!["search".to_owned(), "x".to_owned()],
        cwd: String::new(),
    });
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());
    for received in fixture.server.received() {
        assert_ne!(received.message["method"], "tools/call");
    }
}

#[test]
fn only_granted_plugins_appear_on_the_path_and_the_socket_goes_with_the_service() {
    let fixture = Fixture::new();
    let service = fixture.service();
    let (status, _stdout, _stderr) = fixture.run_shell(
        &service,
        fixture.request(Source::Model, &[]),
        "gmail --help",
    );
    assert_ne!(status, 0);
    let socket = service.socket_path().to_path_buf();
    assert!(socket.exists());
    drop(service);
    assert!(!socket.exists());
    assert!(!socket.parent().unwrap().exists());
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

fn web_config(endpoint: &str) -> ansi_agent::WebSearchConfig {
    ansi_agent::WebSearchConfig::from_responses_endpoint(endpoint, "test-model", "session-1")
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
fn web_needs_enabled_search_and_a_live_shell_lease() {
    let fixture = Fixture::new();
    let service = fixture.service();
    let lease = service.lease(fixture.request(Source::Model, &[])).unwrap();
    let mut request = InvokeRequest {
        token: lease.token.clone(),
        plugin: "web".to_owned(),
        argv: vec!["search".to_owned(), "test".to_owned()],
        cwd: fixture.workspace.display().to_string(),
    };
    let reply = service.invoke(&request);
    assert_ne!(reply.exit_code, 0);
    assert!(reply.stdout.is_empty());
    assert!(
        reply.stderr.contains("web search is unavailable"),
        "{}",
        reply.stderr
    );
    service.release(&lease.token);
    let reply = service.invoke(&request);
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());
    request.token = "forged".to_owned();
    let reply = service.invoke(&request);
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());
}

#[test]
fn web_search_open_and_find_reach_the_provider_with_credentials_kept_in_the_service() {
    let cases = [
        (
            vec![
                "search",
                "a quoted query",
                "--domain",
                "example.test",
                "--recency",
                "2",
                "--limit",
                "1",
            ],
            json!({"search_query": [{"q": "a quoted query", "domains": ["example.test"], "recency": 2}]}),
        ),
        (
            vec!["open", "https://example.test/path?q=a&b=c", "--line", "12"],
            json!({"open": [{"ref_id": "https://example.test/path?q=a&b=c", "lineno": 12}]}),
        ),
        (
            vec!["find", "https://example.test/path", "some text"],
            json!({"find": [{"ref_id": "https://example.test/path", "pattern": "some text"}]}),
        ),
    ];
    for (arguments, expected) in cases {
        let mut fixture = Fixture::new();
        let (endpoint, server) = web_server(
            "200 OK",
            json!({"output": "Useful result", "results": [{"url": "https://example.test"}]}),
        );
        let mut headers = BTreeMap::new();
        headers.insert(
            "authorization".to_owned(),
            "Bearer provider-secret".to_owned(),
        );
        fixture.web_search = Some(web_config(&endpoint).with_headers(headers));
        let service = fixture.service();
        let lease = service.lease(fixture.request(Source::Model, &[])).unwrap();
        let bin = shim_dir(&lease);
        assert_eq!(
            fs::read_link(bin.join("web")).unwrap(),
            PathBuf::from(env!("CARGO_BIN_EXE_ansi"))
        );
        assert!(!bin.join("ansi").exists());
        assert!(!bin.join("gmail").exists());
        for value in lease.environment.values() {
            assert!(!value.contains("provider-secret"));
        }
        service.release(&lease.token);
        let mut argv = vec!["web"];
        argv.extend(arguments);
        let command = shell_words::join(argv);
        let (status, stdout, stderr) =
            fixture.run_shell(&service, fixture.request(Source::Model, &[]), &command);
        assert_eq!(status, 0, "{command}: {stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        let result: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["content"][0]["text"], "Useful result");
        let (headers, request) = server.join().unwrap();
        assert!(headers.starts_with("POST /alpha/search HTTP/1.1\r\n"));
        assert!(
            headers
                .to_lowercase()
                .contains("authorization: bearer provider-secret")
        );
        assert_eq!(request["commands"], expected);
        assert_eq!(request["id"], "session-1");
        let events = fixture.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].1.event_type, WEB_STARTED_EVENT);
        assert_eq!(events[0].1.caused_by.as_deref(), Some("tool_call:bash-1"));
        assert_eq!(events[0].1.payload["capability"], "zeta.web_search");
        assert_eq!(events[1].1.event_type, WEB_COMPLETED_EVENT);
        assert_eq!(events[1].1.caused_by.as_deref(), Some(events[0].0.as_str()));
        assert!(!format!("{events:?}").contains("provider-secret"));
    }
}

#[test]
fn web_help_and_argument_errors_do_not_call_the_provider() {
    let mut fixture = Fixture::new();
    fixture.web_search = Some(web_config("http://127.0.0.1:1/responses"));
    let service = fixture.service();
    let (status, stdout, stderr) =
        fixture.run_shell(&service, fixture.request(Source::Model, &[]), "web --help");
    assert_eq!(status, 0, "{stderr}");
    assert!(stderr.is_empty());
    assert!(stdout.contains("Usage: web"), "{stdout}");
    for command in ["search", "open", "find"] {
        assert!(stdout.contains(command), "{stdout}");
    }
    for command in [
        "web search query --limit 0",
        "web open",
        "web find https://example.test",
    ] {
        let (status, stdout, stderr) =
            fixture.run_shell(&service, fixture.request(Source::Model, &[]), command);
        assert_eq!(status, 2, "{command}: {stderr}");
        assert!(stdout.is_empty(), "{stdout}");
        assert!(stderr.starts_with("error:"), "{stderr}");
        assert!(stderr.contains("--help"), "{stderr}");
    }
    assert!(fixture.events().is_empty());
}

#[test]
fn web_errors_do_not_enter_stdout() {
    let mut fixture = Fixture::new();
    let (endpoint, server) = web_server(
        "503 Unavailable",
        json!({"error": {"message": "try later"}}),
    );
    fixture.web_search = Some(web_config(&endpoint));
    let service = fixture.service();
    let command = shell_words::join(["web", "open", "https://example.test"]);
    let (status, stdout, stderr) =
        fixture.run_shell(&service, fixture.request(Source::Model, &[]), &command);
    assert_ne!(status, 0);
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("try later"), "{stderr}");
    server.join().unwrap();
}

#[test]
fn web_rejects_invalid_input_without_network_access() {
    let mut fixture = Fixture::new();
    fixture.web_search = Some(web_config("http://127.0.0.1:1/responses"));
    let service = fixture.service();
    let request = InvokeRequest {
        token: service
            .lease(fixture.request(Source::Model, &[]))
            .unwrap()
            .token,
        plugin: "web".to_owned(),
        argv: vec!["search".to_owned(), String::new()],
        cwd: fixture.workspace.display().to_string(),
    };
    let reply = service.invoke(&request);
    assert_ne!(reply.exit_code, 0);
    assert!(reply.stdout.is_empty());
    assert!(reply.stderr.contains("non-empty query"), "{}", reply.stderr);
}

#[test]
fn web_cancels_an_in_flight_search_when_its_shell_lease_ends() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let (started, request_started) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _address) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = [0; 1024];
        assert!(stream.read(&mut bytes).unwrap() > 0);
        started.send(()).unwrap();
        thread::sleep(Duration::from_millis(500));
    });
    let mut fixture = Fixture::new();
    fixture.web_search = Some(web_config(&endpoint));
    let service = fixture.service();
    let lease = service.lease(fixture.request(Source::Model, &[])).unwrap();
    let request = InvokeRequest {
        token: lease.token.clone(),
        plugin: "web".to_owned(),
        argv: vec!["search".to_owned(), "pending request".to_owned()],
        cwd: fixture.workspace.display().to_string(),
    };
    let (completed, reply) = std::sync::mpsc::channel();
    let serving = Arc::clone(&service);
    let caller = thread::spawn(move || completed.send(serving.invoke(&request)).unwrap());
    request_started
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    service.release(&lease.token);
    let reply = reply.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_ne!(reply.exit_code, 0);
    assert!(reply.stdout.is_empty());
    assert!(reply.stderr.contains("aborted"), "{}", reply.stderr);
    caller.join().unwrap();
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
    assert_eq!(
        file["socket"].as_str().unwrap(),
        service.socket_path().to_str().unwrap()
    );
    assert!(
        PathBuf::from(file["path"].as_str().unwrap())
            .join("call")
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
    let reply = service.invoke(&InvokeRequest {
        token,
        plugin: "gmail".to_owned(),
        argv: vec!["--help".to_owned()],
        cwd: fixture.workspace.display().to_string(),
    });
    assert_eq!(reply.exit_code, ErrorCode::PermissionDenied.exit_code());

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
    for input in [
        json!({"query":"hello"}),
        json!({"query":"hello","view":"UNRESTRICTED"}),
        json!({"query":"hello","view":"THREAD_VIEW_MINIMAL","pageSize":51}),
        json!({"query":"hello","view":"THREAD_VIEW_MINIMAL","undeclared":true}),
    ] {
        assert!(tool.operation.validate(&input).is_err());
    }
    let input = json!({"query":"hello","view":"THREAD_VIEW_MINIMAL","pageSize":5});
    tool.operation.validate(&input).unwrap();
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let ninep = ansi_ninep::Server::bind(directory.path().join("tools.sock")).unwrap();
    ninep.add_actor("actor", "Read /tools/help").unwrap();
    ninep
        .add_service(
            "actor",
            &tool.server,
            &tool.tool,
            Arc::new(ansi::host::services::JournaledService::for_session(
                "gmail/search_threads".into(),
                "session".into(),
                "run".into(),
                directory.path().join("journal.sqlite"),
                Arc::clone(&tool.operation),
            )),
        )
        .unwrap();
    let result = call_over_ninep(ninep.socket(), "actor/tools/gmail/search_threads", &input);
    assert!(result["content"].is_array());
    let (status, _stdout, stderr) = fixture.run_shell(
        &service,
        request.clone(),
        r#"call gmail/search_threads '{"query":"hello","view":"THREAD_VIEW_MINIMAL"}'"#,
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
            assert_eq!(received.bearer.as_deref(), Some("Bearer at-fresh"));
            calls.push(received.message);
        }
    }
    assert_eq!(
        initialized, 1,
        "CLI and filesystem must share their connection"
    );
    assert_eq!(calls[0]["params"]["arguments"], input);
}

fn call_over_ninep(socket: &std::path::Path, path: &str, input: &Value) -> Value {
    use rs9p::{FCall, Msg};
    use std::os::unix::net::UnixStream;
    fn exchange(stream: &mut UnixStream, body: FCall) -> FCall {
        let mut bytes = Vec::new();
        rs9p::serialize::write_msg(&mut bytes, &Msg { tag: 1, body }).unwrap();
        stream
            .write_all(&(bytes.len() as u32 + 4).to_le_bytes())
            .unwrap();
        stream.write_all(&bytes).unwrap();
        let mut size = [0; 4];
        stream.read_exact(&mut size).unwrap();
        let mut bytes = vec![0; u32::from_le_bytes(size) as usize - 4];
        stream.read_exact(&mut bytes).unwrap();
        rs9p::serialize::read_msg(&mut bytes.as_slice())
            .unwrap()
            .body
    }
    fn open(stream: &mut UnixStream, fid: u32, path: &str, flags: u32) {
        let mut wnames = Vec::new();
        for name in path.split('/') {
            wnames.push(name.into());
        }
        let count = wnames.len();
        let reply = exchange(
            stream,
            FCall::TWalk {
                fid: 0,
                newfid: fid,
                wnames,
            },
        );
        let FCall::RWalk { wqids } = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(wqids.len(), count);
        let reply = exchange(stream, FCall::TlOpen { fid, flags });
        let FCall::RlOpen {
            qid: _qid,
            iounit: _iounit,
        } = reply
        else {
            panic!("{reply:?}");
        };
    }
    fn read(stream: &mut UnixStream, fid: u32) -> Vec<u8> {
        let reply = exchange(
            stream,
            FCall::TRead {
                fid,
                offset: 0,
                count: 8192,
            },
        );
        let FCall::RRead { data } = reply else {
            panic!("{reply:?}");
        };
        data.0
    }
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    exchange(
        &mut stream,
        FCall::TVersion {
            msize: 16384,
            version: "9P2000.L".into(),
        },
    );
    exchange(
        &mut stream,
        FCall::TAttach {
            fid: 0,
            afid: u32::MAX,
            uname: "agent".into(),
            aname: "".into(),
            n_uname: 0,
        },
    );
    open(&mut stream, 1, &format!("{path}/input.schema.json"), 0);
    let schema: Value = serde_json::from_slice(&read(&mut stream, 1)).unwrap();
    assert_eq!(
        schema["allOf"][1]["anyOf"][0]["properties"]["view"]["const"],
        "THREAD_VIEW_MINIMAL"
    );
    open(&mut stream, 2, &format!("{path}/call"), 2);
    let request = format!("{}\n", json!({"id":"ninep-key", "input":input}));
    let reply = exchange(
        &mut stream,
        FCall::TWrite {
            fid: 2,
            offset: 0,
            data: rs9p::Data(request.into_bytes()),
        },
    );
    let FCall::RWrite { count: _count } = reply else {
        panic!("{reply:?}");
    };
    let receipt = String::from_utf8(read(&mut stream, 2)).unwrap();
    open(
        &mut stream,
        3,
        &format!("actor{}/result", receipt.trim()),
        0,
    );
    let result = serde_json::from_slice(&read(&mut stream, 3)).unwrap();
    open(
        &mut stream,
        4,
        &format!("actor{}/status", receipt.trim()),
        0,
    );
    let status: Value = serde_json::from_slice(&read(&mut stream, 4)).unwrap();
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
                r#"call gmail/search_threads '{"query":"hello","view":"THREAD_VIEW_MINIMAL"}'"#,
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
fn native_call_discovers_submits_recovers_and_saves_atomically() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let request = fixture.request(Source::Model, &read_only());
    let run = |command: &str| fixture.run_shell(&service, request.clone(), command);
    let (code, listing, error) = run("call --list");
    assert_eq!(code, 0, "{error}");
    assert_eq!(listing, "/tools/gmail/search_threads\n");
    let (code, schema, error) = run("call gmail/search_threads --schema");
    assert_eq!(code, 0, "{error}");
    assert!(schema.contains("THREAD_VIEW_MINIMAL"));
    let command =
        r#"call gmail/search_threads --key saved '{"query":"hello","view":"THREAD_VIEW_MINIMAL"}'"#;
    let (code, first, error) = run(command);
    assert_eq!(code, 0, "{error}");
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["structuredContent"]["threads"][0]["id"],
        "18c4"
    );
    let (code, output, error) = run(&format!("{command} -o result.json"));
    assert_eq!(code, 0, "{error}");
    assert!(output.is_empty());
    assert_eq!(
        fs::read_to_string(fixture.workspace.join("result.json")).unwrap(),
        first
    );
    let (code, _output, _error) = run(&format!("{command} -o result.json"));
    assert_ne!(code, 0);
    let (code, _output, error) = run(&format!("{command} -o result.json --force"));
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
        r#"call gmail/search_threads --no-wait '{"query":"other","view":"THREAD_VIEW_MINIMAL"}'"#,
    );
    assert_eq!(code, 0, "{error}");
    let (code, result, error) = run(&format!("call wait {}", receipt.trim()));
    assert_eq!(code, 0, "{error}");
    assert!(serde_json::from_str::<Value>(&result).unwrap()["content"].is_array());
    let (code, _output, _error) =
        run(r#"call gmail/search_threads '{"query":"hello","view":"unsafe"}'"#);
    assert_ne!(code, 0);
    let (code, _output, _error) = run("command -v gmail");
    assert_ne!(code, 0, "plugin CLI must not be installed on PATH");
    let socket = service.socket_path().to_path_buf();
    drop(service);
    assert!(
        !socket.exists(),
        "namespace ownership must not retain the plugin broker"
    );
}

#[test]
fn native_call_streams_large_unicode_results_without_ipc_frame_limits() {
    let fixture = Fixture::new();
    fixture.connect("remi@example.test");
    let service = fixture.service();
    let (code, output, error) = fixture.run_shell(&service, fixture.request(Source::Model, &read_only()),
        r#"call -o large.json gmail/search_threads '{"query":"large","view":"THREAD_VIEW_MINIMAL"}'"#);
    assert_eq!(code, 0, "{error}");
    assert!(output.is_empty());
    let bytes = fs::read(fixture.workspace.join("large.json")).unwrap();
    assert!(bytes.len() > ansi_ipc::MAX_FRAME_BYTES);
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        result["structuredContent"]["text"].as_str().unwrap(),
        "é".repeat(4_300_000)
    );
}
