//! A fake MCP server over HTTP: each connection is one request, answered by
//! the test's handler and logged, so a test states only what the server
//! says, not how HTTP is spoken.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

/// One request the server received.
#[derive(Clone, Debug)]
pub struct Received {
    /// The HTTP method.
    pub method: String,
    /// The request path.
    pub path: String,
    /// Header names, lowercased, and their values.
    pub headers: BTreeMap<String, String>,
    /// The JSON body; null when there was none.
    pub message: Value,
}

impl Received {
    /// The JSON-RPC method the body names.
    pub fn rpc_method(&self) -> &str {
        self.message["method"].as_str().unwrap_or_default()
    }

    /// The `Authorization` header.
    pub fn bearer(&self) -> Option<&str> {
        self.headers.get("authorization").map(String::as_str)
    }

    /// Any request header by lowercase name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

/// What the server answers.
pub struct Reply {
    /// The HTTP status.
    pub status: u16,
    /// The body's content type.
    pub content_type: &'static str,
    /// The body.
    pub body: String,
    /// An `Mcp-Session-Id` to echo, when the server assigns one.
    pub session_id: Option<String>,
}

impl Reply {
    /// A JSON body with `status`.
    pub fn json(status: u16, body: Value) -> Self {
        Reply {
            status,
            content_type: "application/json",
            body: body.to_string(),
            session_id: None,
        }
    }

    /// The JSON-RPC result of `request`.
    pub fn result(request: &Received, result: Value) -> Self {
        let id = request.message["id"].clone();
        Reply::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    /// An empty body with `status`.
    pub fn empty(status: u16) -> Self {
        Reply {
            status,
            content_type: "text/plain",
            body: String::new(),
            session_id: None,
        }
    }

    /// A notification's acknowledgement.
    pub fn accepted() -> Self {
        Reply::empty(202)
    }
}

/// The result of `initialize` for a server that offers tools.
pub fn initialize_result() -> Value {
    json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "fake", "version": "0"},
    })
}

type Handler = dyn Fn(&Received) -> Reply + Send + Sync;

/// A server on a loopback port, answering each request with its handler.
pub struct FakeMcpServer {
    /// `http://127.0.0.1:PORT`, without a path.
    pub base: String,
    received: Arc<Mutex<Vec<Received>>>,
}

impl FakeMcpServer {
    /// Starts serving; every connection is handled on its own thread.
    pub fn start(handler: impl Fn(&Received) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("the bound address")
        );
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let handler: Arc<Handler> = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let log = Arc::clone(&log);
                let handler = Arc::clone(&handler);
                thread::spawn(move || serve_one(stream, &log, handler.as_ref()));
            }
        });
        FakeMcpServer { base, received }
    }

    /// The MCP endpoint, `BASE/mcp`.
    pub fn url(&self) -> String {
        format!("{}/mcp", self.base)
    }

    /// Every request received so far, in the order they were answered.
    pub fn received(&self) -> Vec<Received> {
        self.received.lock().expect("lock the request log").clone()
    }

    /// The JSON-RPC exchange alone: the POSTs, without the transport's
    /// stream opening and session teardown.
    pub fn posted(&self) -> Vec<Received> {
        let mut posted = self.received();
        posted.retain(|request| request.method == "POST");
        posted
    }
}

fn serve_one(mut stream: TcpStream, log: &Mutex<Vec<Received>>, handler: &Handler) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read a header line");
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').expect("a header line has a colon");
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }
    let length = headers.get("content-length").map_or(0, |length| {
        length.parse().expect("the content length is a number")
    });
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("read the request body");
    let message = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).expect("the body is JSON")
    };
    let received = Received {
        method,
        path,
        headers,
        message,
    };
    let Reply {
        status,
        content_type,
        body,
        session_id,
    } = handler(&received);
    log.lock().expect("lock the request log").push(received);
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

/// Serves MCP at `/mcp` as the Streamable HTTP transport does: the
/// handler answers each POST, a GET for a server stream is refused, and a
/// DELETE ends the session.
pub fn mcp_server(handler: impl Fn(&Received) -> Reply + Send + Sync + 'static) -> FakeMcpServer {
    FakeMcpServer::start(move |request| {
        assert_eq!(request.path, "/mcp", "unexpected request {request:?}");
        match request.method.as_str() {
            "POST" => handler(request),
            "GET" => Reply::empty(405),
            "DELETE" => Reply::empty(200),
            method => panic!("unexpected method {method}"),
        }
    })
}

pub fn handshake(request: &Received) -> Option<Reply> {
    match request.rpc_method() {
        "initialize" => Some(Reply::result(request, initialize_result())),
        "notifications/initialized" => Some(Reply::accepted()),
        "tools/list" | "tools/call" => None,
        method => panic!("unexpected method {method}"),
    }
}
