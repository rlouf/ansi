//! Fixtures shared by the integration tests: a scripted chat-completions
//! server and the SSE bodies it serves.
//!
//! Every test binary compiles this module on its own, so an unused helper
//! in one binary is not a defect.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

/// How long the scripted model waits for each expected request.
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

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
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            );
            socket
                .write_all(headers.as_bytes())
                .expect("the model fixture must write headers");
            socket
                .write_all(response.as_bytes())
                .expect("the model fixture must write its response");
        }
        requests
    });
    (format!("http://{address}/v1/chat/completions"), server)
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
