//! Fixtures shared by the integration tests: a scripted chat-completions
//! server and the SSE bodies it serves.
//!
//! Every test binary compiles this module on its own, so an unused helper
//! in one binary is not a defect.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

/// How long the scripted model waits for each expected request.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// A scripted chat-completions server that yields requests as they arrive and
/// optionally routes each response based on the incoming request body.
pub struct FakeServer {
    pub endpoint: String,
    pub requests: Receiver<Value>,
    thread: Option<JoinHandle<()>>,
}

impl FakeServer {
    pub fn new(responses: Vec<String>) -> Self {
        let count = responses.len();
        let mut responses = responses.into_iter();
        Self::routed(count, move |_request| {
            responses.next().expect("one scripted response per request")
        })
    }

    pub fn routed(
        count: usize,
        mut response: impl FnMut(&Value) -> String + Send + 'static,
    ) -> Self {
        Self::routed_optional(count, move |request| Some(response(request)))
    }

    /// A cancelled request can close before the fixture sends its first byte.
    pub fn routed_optional(
        count: usize,
        mut response: impl FnMut(&Value) -> Option<String> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the model fixture must bind");
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener
                .local_addr()
                .expect("the model fixture must have an address")
        );
        let (sender, requests) = mpsc::channel();
        let thread = thread::spawn(move || {
            for _request in 0..count {
                let (mut stream, _address) = listener.accept().expect("accept model request");
                let request = read_request(&mut stream);
                let body = response(&request);
                sender
                    .send(request)
                    .expect("the test retains its request receiver");
                if let Some(body) = body {
                    write_sse_response(&mut stream, &body);
                }
            }
        });
        Self {
            endpoint,
            requests,
            thread: Some(thread),
        }
    }

    pub fn finish(mut self, count: usize) -> Vec<Value> {
        let requests = (0..count)
            .map(|_index| {
                self.requests
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the agent sends every request")
            })
            .collect();
        self.thread
            .take()
            .expect("the server thread is present")
            .join()
            .expect("the server thread finishes");
        requests
    }
}

/// Serves `responses` as chat-completions SSE bodies, one per request, each
/// held back for `delay`, and returns the endpoint URL and a handle that
/// yields every request body the server saw.
///
/// The server panics when a scripted response is never requested within
/// [`REQUEST_DEADLINE`], so a test that stops calling the model fails
/// instead of hanging.
pub fn scripted_model(responses: Vec<String>, delay: Duration) -> (String, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the model fixture must bind");
    let address = listener
        .local_addr()
        .expect("the model fixture must have an address");
    listener
        .set_nonblocking(true)
        .expect("the model fixture must poll for connections");
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let mut socket = accept_within(&listener, REQUEST_DEADLINE);
            requests.push(read_request(&mut socket));
            thread::sleep(delay);
            write_sse_response(&mut socket, &response);
        }
        requests
    });
    (format!("http://{address}/v1/chat/completions"), server)
}

fn write_sse_response(socket: &mut TcpStream, body: &str) {
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket
        .write_all(headers.as_bytes())
        .expect("the model fixture must write headers");
    socket
        .write_all(body.as_bytes())
        .expect("the model fixture must write its response");
}

fn accept_within(listener: &TcpListener, deadline: Duration) -> TcpStream {
    let started = Instant::now();
    loop {
        match listener.accept() {
            Ok((socket, _peer)) => {
                socket
                    .set_nonblocking(false)
                    .expect("the model fixture must read blocking");
                return socket;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    started.elapsed() < deadline,
                    "the model fixture must receive a request within {deadline:?}"
                );
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("the model fixture must accept a request: {error}"),
        }
    }
}

fn read_request(socket: &mut TcpStream) -> Value {
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the model fixture must set a read timeout");
    let mut request = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let count = socket
            .read(&mut buffer)
            .expect("the model fixture must read a request");
        assert!(count > 0, "the request ended before its body arrived");
        request.extend_from_slice(&buffer[..count]);
        let Some(headers_end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..headers_end]).to_ascii_lowercase();
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map(|value| {
                value
                    .trim()
                    .parse::<usize>()
                    .expect("content length must be numeric")
            })
            .expect("the request must have a content length");
        let body_start = headers_end + 4;
        if request.len() < body_start + content_length {
            continue;
        }
        return serde_json::from_slice(&request[body_start..body_start + content_length])
            .expect("the model request body must be JSON");
    }
}

/// Encodes arbitrary JSON frames as an SSE stream ending with `[DONE]`.
pub fn sse_frames(frames: &[Value]) -> String {
    let mut body = String::new();
    for frame in frames {
        body.push_str("data: ");
        body.push_str(&frame.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// An SSE body answering with `parts` as successive content deltas.
pub fn answer_stream(parts: &[&str]) -> String {
    let mut stream = String::new();
    for (index, part) in parts.iter().enumerate() {
        let finish_reason = if index + 1 == parts.len() {
            json!("stop")
        } else {
            Value::Null
        };
        let role = if index == 0 {
            json!("assistant")
        } else {
            Value::Null
        };
        let chunk = json!({
            "id": "chat-answer",
            "choices": [{
                "index": 0,
                "delta": {"role": role, "content": part},
                "finish_reason": finish_reason,
            }],
        });
        stream.push_str(&format!("data: {chunk}\n\n"));
    }
    stream.push_str("data: [DONE]\n\n");
    stream
}

/// An SSE body requesting one tool call.
pub fn tool_call_stream(call_id: &str, name: &str, arguments: Value) -> String {
    let arguments = serde_json::to_string(&arguments).expect("tool arguments must serialize");
    let chunk = json!({
        "id": "chat-tool",
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments},
                }],
            },
            "finish_reason": "tool_calls",
        }],
    });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// The object inside a JSON value a test wrote as an object literal.
pub fn object(value: Value) -> Map<String, Value> {
    let Value::Object(value) = value else {
        panic!("the test value must be an object")
    };
    value
}

/// The current Unix time in whole seconds.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the Unix epoch")
        .as_secs()
}

pub mod mcp;

/// Calls `ready` every 20 ms until it yields a value, and returns it.
///
/// Panics with `what` when `timeout` passes first, so a test that waits on
/// something that never happens fails with a reason instead of hanging or
/// carrying on without it.
pub fn poll_until<T>(
    timeout: Duration,
    what: impl std::fmt::Display,
    mut ready: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}
