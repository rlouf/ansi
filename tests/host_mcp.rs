use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use ansi::host::McpClient;
use ansi_plugin::ErrorCode;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
struct Received {
    headers: BTreeMap<String, String>,
    message: Value,
}

impl Received {
    fn method(&self) -> &str {
        self.message["method"].as_str().unwrap_or_default()
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
    session_id: Option<String>,
}

impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Reply {
            status,
            content_type: "application/json",
            body: body.to_string(),
            session_id: None,
        }
    }

    fn result(request: &Received, result: Value) -> Self {
        let id = request.message["id"].clone();
        Reply::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn accepted() -> Self {
        Reply {
            status: 202,
            content_type: "text/plain",
            body: String::new(),
            session_id: None,
        }
    }
}

type Handler = dyn Fn(&Received) -> Reply + Send + 'static;

struct FakeServer {
    url: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl FakeServer {
    fn start(handler: impl Fn(&Received) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let address = listener.local_addr().expect("read the bound address");
        let received: Arc<Mutex<Vec<Received>>> = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let handler: Box<Handler> = Box::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                serve_one(stream, &log, &handler);
            }
        });
        FakeServer {
            url: format!("http://{address}/mcp"),
            received,
        }
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().expect("lock the request log").clone()
    }
}

fn serve_one(mut stream: TcpStream, log: &Mutex<Vec<Received>>, handler: &Handler) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .expect("read the request line");
    if request_line.is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    assert_eq!(
        parts.next(),
        Some("/mcp"),
        "unexpected request line {request_line:?}"
    );
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read a header line");
        let line = line.trim_end_matches("\r\n");
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            panic!("malformed header line {line:?}");
        };
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    let reply = match method.as_str() {
        "POST" => {
            let length: usize = headers
                .get("content-length")
                .expect("every request carries a content length")
                .parse()
                .expect("the content length is a number");
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("read the request body");
            let message: Value = serde_json::from_slice(&body).expect("the body is JSON");
            let received = Received { headers, message };
            let reply = handler(&received);
            log.lock().expect("lock the request log").push(received);
            reply
        }
        "GET" => Reply {
            status: 405,
            content_type: "text/plain",
            body: String::new(),
            session_id: None,
        },
        "DELETE" => Reply {
            status: 200,
            content_type: "text/plain",
            body: String::new(),
            session_id: None,
        },
        method => panic!("unexpected method {method}"),
    };
    let Reply {
        status,
        content_type,
        body,
        session_id,
    } = reply;
    let mut response = format!(
        "HTTP/1.1 {status} Reply\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(session_id) = session_id {
        response.push_str(&format!("Mcp-Session-Id: {session_id}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&body);
    stream
        .write_all(response.as_bytes())
        .expect("write the response");
    stream.flush().expect("flush the response");
    let _ = stream.shutdown(Shutdown::Both);
}

fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "fake", "version": "0"},
    })
}

fn handshake(request: &Received) -> Option<Reply> {
    match request.method() {
        "initialize" => Some(Reply::result(request, initialize_result())),
        "notifications/initialized" => Some(Reply::accepted()),
        "tools/list" | "tools/call" => None,
        method => panic!("unexpected method {method}"),
    }
}

fn methods(received: &[Received]) -> Vec<&str> {
    let mut methods = Vec::new();
    for request in received {
        methods.push(request.method());
    }
    methods
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_completes_the_handshake_and_echoes_the_session() {
    let server = FakeServer::start(|request| match request.method() {
        "initialize" => {
            let mut reply = Reply::result(request, initialize_result());
            reply.session_id = Some("session-7".to_owned());
            reply
        }
        "notifications/initialized" => Reply::accepted(),
        "tools/list" => Reply::result(request, json!({"tools": []})),
        method => panic!("unexpected method {method}"),
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    client.list_tools().await.expect("list tools");

    let received = server.received();
    assert_eq!(
        methods(&received),
        ["initialize", "notifications/initialized", "tools/list"]
    );
    let initialize = &received[0];
    assert!(initialize.message["id"].is_number());
    assert_eq!(
        initialize.message["params"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(initialize.message["params"]["clientInfo"]["name"], "ansi");
    let accept = initialize
        .headers
        .get("accept")
        .expect("the request says what it accepts");
    let mut accepted = Vec::new();
    for mime_type in accept.split(',') {
        accepted.push(mime_type.trim());
    }
    accepted.sort_unstable();
    assert_eq!(accepted, ["application/json", "text/event-stream"]);
    assert_eq!(
        initialize.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(initialize.headers.get("mcp-session-id"), None);
    let initialized = &received[1];
    assert_eq!(initialized.message.get("id"), None);
    assert_eq!(
        initialized
            .headers
            .get("mcp-session-id")
            .map(String::as_str),
        Some("session-7")
    );
    assert_eq!(
        initialized
            .headers
            .get("mcp-protocol-version")
            .map(String::as_str),
        Some("2025-06-18")
    );
    let list = &received[2];
    assert_eq!(
        list.headers.get("mcp-session-id").map(String::as_str),
        Some("session-7")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_request_carries_the_bearer_token_and_extra_headers() {
    let server = FakeServer::start(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(request, json!({"tools": []})),
    });
    let project = ("x-goog-user-project".to_owned(), "proj-1".to_owned());

    let client = McpClient::connect(&server.url, "secret-token", &[project])
        .await
        .expect("connect");
    client.list_tools().await.expect("list tools");

    let received = server.received();
    assert_eq!(received.len(), 3);
    for request in &received {
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer secret-token")
        );
        assert_eq!(
            request
                .headers
                .get("x-goog-user-project")
                .map(String::as_str),
            Some("proj-1")
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_tools_follows_the_cursor_across_pages() {
    let server = FakeServer::start(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        match request.message["params"]
            .get("cursor")
            .and_then(Value::as_str)
        {
            None => Reply::result(
                request,
                json!({
                    "tools": [{
                        "name": "get_thread",
                        "description": "Reads one thread.",
                        "inputSchema": {"type": "object", "required": ["threadId"]},
                    }],
                    "nextCursor": "page-2",
                }),
            ),
            Some("page-2") => Reply::result(
                request,
                json!({"tools": [{"name": "search", "inputSchema": {"type": "object"}}]}),
            ),
            Some(cursor) => panic!("unexpected cursor {cursor}"),
        }
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let catalogue = client.list_tools().await.expect("list tools");

    assert_eq!(catalogue.names(), ["get_thread", "search"]);
    let get_thread = catalogue.get("get_thread").expect("get_thread is listed");
    assert_eq!(get_thread.description, "Reads one thread.");
    assert_eq!(
        get_thread.input_schema,
        json!({"type": "object", "required": ["threadId"]})
    );
    let search = catalogue.get("search").expect("search is listed");
    assert_eq!(search.description, "");
    assert_eq!(methods(&server.received()).len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_returns_structured_content() {
    let server = FakeServer::start(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({
                "content": [{"type": "text", "text": "ignored"}],
                "structuredContent": {"subject": "Invoice"},
            }),
        ),
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("get_thread", &json!({"threadId": "18c4"}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!({"subject": "Invoice"}));
    let received = server.received();
    let call = &received[2];
    assert_eq!(call.message["method"], "tools/call");
    assert_eq!(call.message["params"]["name"], "get_thread");
    assert_eq!(
        call.message["params"]["arguments"],
        json!({"threadId": "18c4"})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_parses_a_single_json_text_item() {
    let server = FakeServer::start(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"content": [{"type": "text", "text": "{\"count\": 3}"}]}),
        ),
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("count", &json!({}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!({"count": 3}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_joins_plain_text_items() {
    let server = FakeServer::start(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"content": [
                {"type": "text", "text": "first"},
                {"type": "image", "data": "", "mimeType": "image/png"},
                {"type": "text", "text": "second"},
            ]}),
        ),
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("describe", &json!({}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!("first\nsecond"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_tool_reports_an_error_result() {
    let server = FakeServer::start(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"isError": true, "content": [{"type": "text", "text": "quota exceeded"}]}),
        ),
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let error = client
        .call_tool("search", &json!({}))
        .await
        .expect_err("the tool reported an error");

    assert_eq!(error.code, ErrorCode::ConnectorUnavailable);
    assert_eq!(error.message, "quota exceeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_result_opening_with_the_invalid_params_code_is_invalid_arguments() {
    let server = FakeServer::start(|request| match handshake(request) {
        Some(reply) => reply,
        None => Reply::result(
            request,
            json!({"isError": true, "content": [{"type": "text", "text": "MCP error -32602: Invalid enum value"}]}),
        ),
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let error = client
        .call_tool("search", &json!({}))
        .await
        .expect_err("the tool refused the arguments");

    assert_eq!(error.code, ErrorCode::InvalidArguments);
    assert_eq!(error.message, "MCP error -32602: Invalid enum value");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_may_arrive_as_an_event_stream() {
    let server = FakeServer::start(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        let id = request.message["id"].clone();
        let notification =
            json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}});
        let response =
            json!({"jsonrpc": "2.0", "id": id, "result": {"structuredContent": {"ok": true}}});
        Reply {
            status: 200,
            content_type: "text/event-stream",
            body: format!(
                ": keep-alive\r\n\r\nevent: message\r\ndata: {notification}\r\n\r\nid: 42\r\ndata: {response}\r\n\r\n"
            ),
            session_id: None,
        }
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let result = client
        .call_tool("ping", &json!({}))
        .await
        .expect("call the tool");

    assert_eq!(result, json!({"ok": true}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unauthorized_status_requires_authentication() {
    let server = FakeServer::start(|_| Reply::json(401, json!({"error": "invalid_token"})));

    let error = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect_err("rejected");

    assert_eq!(
        error.code,
        ErrorCode::AuthenticationRequired,
        "{}",
        error.message
    );
    assert!(
        !error.message.contains("secret-token"),
        "the message leaks the token: {}",
        error.message
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_statuses_map_onto_plugin_codes() {
    let cases = [
        (403, ErrorCode::AuthorizationScopeRequired),
        (404, ErrorCode::NotFound),
        (429, ErrorCode::RateLimited),
        (503, ErrorCode::ConnectorUnavailable),
    ];
    for (status, code) in cases {
        let server = FakeServer::start(move |_| Reply::json(status, json!({})));
        let error = McpClient::connect(&server.url, "secret-token", &[])
            .await
            .expect_err("rejected");
        assert_eq!(error.code, code, "HTTP {status}: {}", error.message);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_json_rpc_error_maps_onto_a_plugin_code() {
    let server = FakeServer::start(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        let id = request.message["id"].clone();
        let code = match request.message["params"]["name"].as_str() {
            Some("invalid") => -32602,
            Some(_) | None => -32603,
        };
        Reply::json(
            200,
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": "rejected"}}),
        )
    });

    let client = McpClient::connect(&server.url, "secret-token", &[])
        .await
        .expect("connect");
    let invalid = client
        .call_tool("invalid", &json!({}))
        .await
        .expect_err("invalid params");
    let internal = client
        .call_tool("internal", &json!({}))
        .await
        .expect_err("internal error");

    assert_eq!(invalid.code, ErrorCode::InvalidArguments);
    assert_eq!(invalid.message, "rejected");
    assert_eq!(internal.code, ErrorCode::ConnectorUnavailable);
    assert_eq!(internal.message, "rejected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_server_is_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = listener.local_addr().expect("read the bound address");
    drop(listener);

    let error = McpClient::connect(&format!("http://{address}/mcp"), "secret-token", &[])
        .await
        .expect_err("nothing listens");

    assert_eq!(error.code, ErrorCode::ConnectorUnavailable);
    assert!(!error.message.contains("secret-token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_mcp_client_preserves_catalogue_metadata_and_complete_error_results() {
    let server = FakeServer::start(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        if request.method() == "tools/list" {
            return Reply::result(
                request,
                json!({"tools":[{
                    "name":"inspect", "title":"Inspect a resource", "description":"Inspect.",
                    "inputSchema":{"type":"object"}, "outputSchema":{"type":"object"},
                    "annotations":{"readOnlyHint":true}, "_meta":{"source":"fixture"}
                }]}),
            );
        }
        Reply::result(
            request,
            json!({
                "content":[
                    {"type":"text","text":"Could not complete"},
                    {"type":"image","mimeType":"image/png","data":"aW1hZ2U="},
                    {"type":"resource_link","uri":"file:///report","name":"report"}
                ],
                "structuredContent":{"partial":true},
                "isError":true,
                "_meta":{"request":"42"}
            }),
        )
    });
    let client = ansi_mcp::McpClient::connect(&server.url, "secret-token", &[])
        .await
        .unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    let tool = serde_json::to_value(&tools[0]).unwrap();
    assert_eq!(tool["title"], "Inspect a resource");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["outputSchema"], json!({"type":"object"}));
    assert_eq!(tool["_meta"]["source"], "fixture");
    let result = client.call_tool("inspect", &json!({})).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    let result = serde_json::to_value(result).unwrap();
    assert_eq!(result["content"].as_array().unwrap().len(), 3);
    assert_eq!(result["content"][1]["data"], "aW1hZ2U=");
    assert_eq!(result["content"][2]["uri"], "file:///report");
    assert_eq!(result["structuredContent"]["partial"], true);
    assert_eq!(result["_meta"]["request"], "42");
    let before = server.received().len();
    let error = client
        .call_tool("inspect", &json!([1, 2]))
        .await
        .unwrap_err();
    assert_eq!(error.code, ansi_mcp::ErrorKind::InvalidArguments);
    assert_eq!(server.received().len(), before);
    client.close().await;
}

#[test]
fn mcp_service_mount_retains_results_and_recovers_without_remote_reexecution() {
    use ansi::host::services::{JournaledService, Operation, mcp::McpTool};
    use ansi_ninep::Service;
    use std::time::{Duration, Instant};

    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("journal.sqlite");
    let server = FakeServer::start(|request| {
        if let Some(reply) = handshake(request) {
            return reply;
        }
        if request.method() == "tools/list" {
            return Reply::result(
                request,
                json!({"tools":[{
                    "name":"inspect", "description":"Inspect a resource.",
                    "inputSchema":{"type":"object"}
                }]}),
            );
        }
        assert_eq!(request.method(), "tools/call");
        Reply::result(
            request,
            json!({
                "content":[{"type":"image","mimeType":"image/png","data":"aW1hZ2U="}],
                "structuredContent":{"partial":true}, "isError":true, "_meta":{"request":"42"}
            }),
        )
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().unwrap());
    let client = Arc::new(
        runtime
            .block_on(ansi_mcp::McpClient::connect(&server.url, "token", &[]))
            .unwrap(),
    );
    let mut tools = McpTool::discover(client, runtime).unwrap();
    let operation = Arc::new(tools.remove(0));
    assert_eq!(operation.descriptor().name, "inspect");
    assert_eq!(operation.schema(), json!({"type":"object"}));
    let cancelled = operation
        .execute(
            json!({}),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
        .unwrap();
    match cancelled {
        ansi::host::services::Outcome::Cancelled(value) => {
            assert_eq!(value["error"]["code"], "cancelled")
        }
        ansi::host::services::Outcome::Succeeded(value)
        | ansi::host::services::Outcome::Failed(value) => panic!("unexpected outcome: {value}"),
    }
    for request in server.received() {
        assert_ne!(
            request.method(),
            "tools/call",
            "cancelled work must not be submitted"
        );
    }
    let create = || {
        Arc::new(JournaledService::for_session(
            "fixture/inspect".into(),
            "session".into(),
            "run".into(),
            database.clone(),
            operation.clone(),
        ))
    };
    let service = create();
    let ninep = ansi_ninep::Server::bind(directory.path().join("9p.sock")).unwrap();
    ninep.add_actor("actor", "test").unwrap();
    ninep
        .add_service("actor", "fixture", "inspect", service.clone())
        .unwrap();
    assert!(service.call("invalid", json!([])).is_err());
    let call = service.call("key", json!({})).unwrap();
    let dispatch = ansi_dispatch::Dispatch::open(&database).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let event = loop {
        if let Some(event) = dispatch
            .get_event(&format!("ansi.filesystem.tool.finished:{}", call.id()))
            .unwrap()
        {
            break event;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(event.payload["state"], "failed");
    let result = dispatch
        .trace_object(event.payload["result_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(result.data["result"]["content"][0]["data"], "aW1hZ2U=");
    assert_eq!(result.data["result"]["structuredContent"]["partial"], true);
    assert_eq!(result.data["result"]["_meta"]["request"], "42");
    assert!(service.call("key", json!({"different":true})).is_err());
    let recovered = create().call("key", json!({})).unwrap();
    assert_eq!(recovered.id(), call.id());
    let mut calls = 0;
    for request in server.received() {
        if request.method() == "tools/call" {
            calls += 1;
        }
    }
    assert_eq!(calls, 1);
}
