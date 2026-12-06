use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::{
    AbortReason, AbortSignal, AgentObserver, HttpModelGateway, HttpModelGatewayConfig, ModelApi,
    ModelGateway, ModelHttpEndpoint, ModelInput, ModelRequest, ModelTransportTimeouts, Observation,
    SseByteDecoder,
};

#[derive(Default)]
struct RecordingObserver {
    observations: Vec<Observation>,
}

impl AgentObserver for RecordingObserver {
    fn observe(&mut self, observation: Observation) {
        self.observations.push(observation);
    }
}

#[derive(Default)]
struct AtomicAbort {
    cancelled: AtomicBool,
}

impl AbortSignal for AtomicAbort {
    fn reason(&self) -> Option<AbortReason> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Some(AbortReason::Cancelled);
        }
        None
    }
}

struct ResponseChunk {
    delay: Duration,
    bytes: Vec<u8>,
}

async fn fake_server(chunks: Vec<ResponseChunk>) -> (String, JoinHandle<Vec<u8>>) {
    fake_server_with_timing("200 OK", Duration::ZERO, chunks).await
}

async fn fake_server_with_status(
    status: &str,
    chunks: Vec<ResponseChunk>,
) -> (String, JoinHandle<Vec<u8>>) {
    fake_server_with_timing(status, Duration::ZERO, chunks).await
}

async fn fake_server_with_timing(
    status: &str,
    header_delay: Duration,
    chunks: Vec<ResponseChunk>,
) -> (String, JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let status = status.to_owned();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        tokio::time::sleep(header_delay).await;
        let headers = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        for chunk in chunks {
            tokio::time::sleep(chunk.delay).await;
            if chunk.bytes.starts_with(b": ready") {
                let _result = socket.write_all(b"1\r\n:\r\n").await;
                let _result = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                continue;
            }
            let header = format!("{:X}\r\n", chunk.bytes.len());
            if socket.write_all(header.as_bytes()).await.is_err() {
                return request;
            }
            if socket.write_all(&chunk.bytes).await.is_err() {
                return request;
            }
            if socket.write_all(b"\r\n").await.is_err() {
                return request;
            }
        }
        let _result = socket.write_all(b"0\r\n\r\n").await;
        request
    });
    (format!("http://{address}/model"), task)
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let count = socket.read(&mut buffer).await.unwrap();
        if count == 0 {
            return request;
        }
        request.extend_from_slice(&buffer[..count]);
        let Some(headers_end) = find_bytes(&request, b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..headers_end]);
        let mut content_length = 0;
        for line in headers.lines() {
            let Some(value) = line
                .to_ascii_lowercase()
                .strip_prefix("content-length: ")
                .map(str::to_owned)
            else {
                continue;
            };
            content_length = value.parse().unwrap();
        }
        if request.len() >= headers_end + 4 + content_length {
            return request;
        }
    }
}

fn find_bytes(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > bytes.len() {
        return None;
    }
    bytes
        .windows(needle.len())
        .position(|window| window == needle)
}

fn input() -> ModelInput {
    ModelInput {
        messages: vec![
            json!({"role": "user", "content": "Hello"})
                .as_object()
                .unwrap()
                .clone(),
        ],
        tools: Vec::new(),
        tool_choice: json!("auto"),
        max_tokens: 64,
        selected_model: Some("unit-model".to_owned()),
        session_id: Some("session-vector".to_owned()),
        thinking: None,
        temperature: None,
        output_schema: None,
        force_output_schema: false,
    }
}

fn request(api: ModelApi) -> ModelRequest {
    ModelRequest {
        api: Some(api),
        model: Some("unit-model".to_owned()),
        url: None,
        thinking: None,
        session_id: Some("session-vector".to_owned()),
    }
}

fn config(api: ModelApi, url: String, timeouts: ModelTransportTimeouts) -> HttpModelGatewayConfig {
    let endpoint = ModelHttpEndpoint::new(url)
        .with_bearer_token("secret-token")
        .with_header("x-vector", "present");
    if api == ModelApi::CodexResponses {
        return HttpModelGatewayConfig::new(None, Some(endpoint)).with_timeouts(timeouts);
    }
    HttpModelGatewayConfig::new(Some(endpoint), None).with_timeouts(timeouts)
}

fn generous_timeouts() -> ModelTransportTimeouts {
    ModelTransportTimeouts::new(
        Duration::from_secs(1),
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
}

#[tokio::test]
async fn http_gateway_streams_byte_fragmented_chat_completion() {
    let event = concat!(
        "data: {\"id\":\"chat-live\",\"choices\":[{\"index\":0,",
        "\"delta\":{\"role\":\"assistant\",\"content\":\"hé\"},",
        "\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    )
    .as_bytes();
    let split = event.iter().position(|byte| *byte == 0xc3).unwrap() + 1;
    let chunks = vec![
        ResponseChunk {
            delay: Duration::ZERO,
            bytes: event[..7].to_vec(),
        },
        ResponseChunk {
            delay: Duration::ZERO,
            bytes: event[7..split].to_vec(),
        },
        ResponseChunk {
            delay: Duration::ZERO,
            bytes: event[split..].to_vec(),
        },
    ];
    let (url, server) = fake_server(chunks).await;
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::ChatCompletions, url, generous_timeouts())).unwrap();
    let mut observer = RecordingObserver::default();

    let output = gateway
        .generate(
            &input(),
            &request(ModelApi::ChatCompletions),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .unwrap();

    assert_eq!(output.message["content"], "hé");
    assert!(output.streamed_content);
    assert_eq!(
        observer.observations,
        [Observation::TextDelta {
            text: "hé".to_owned()
        }]
    );
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    assert!(request.starts_with("POST /model HTTP/1.1\r\n"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer secret-token")
    );
    assert!(request.to_ascii_lowercase().contains("x-vector: present"));
    let body = request.split("\r\n\r\n").nth(1).unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["stream"], true);
    assert!(body.get("tools").is_none());
}

#[tokio::test]
async fn http_gateway_selects_responses_and_normalizes_usage() {
    let chunks = vec![ResponseChunk {
        delay: Duration::ZERO,
        bytes: concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"draft\"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5}}}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
    }];
    let (url, server) = fake_server(chunks).await;
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::CodexResponses, url, generous_timeouts())).unwrap();
    let mut observer = RecordingObserver::default();

    let output = gateway
        .generate(
            &input(),
            &request(ModelApi::CodexResponses),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .unwrap();

    assert_eq!(output.message["content"], "done");
    assert_eq!(
        output.telemetry,
        Map::from_iter([(
            "usage".to_owned(),
            json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}),
        )])
    );
    assert_eq!(
        observer.observations,
        [Observation::TextDelta {
            text: "draft".to_owned()
        }]
    );
    let request = String::from_utf8(server.await.unwrap()).unwrap();
    let body = request.split("\r\n\r\n").nth(1).unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert!(body.get("max_output_tokens").is_none());
    assert!(body.get("tools").is_none());
}

#[tokio::test]
async fn http_gateway_selects_final_answer_without_losing_responses_replay_items() {
    let answer = r#"{"outcome":"completed","result":"Reviewed","artifact":"No findings"}"#;
    let commentary = json!({
        "type": "message",
        "id": "message-commentary",
        "role": "assistant",
        "phase": "commentary",
        "content": [{"type": "output_text", "text": "I will review this."}],
    });
    let final_answer = json!({
        "type": "message",
        "id": "message-final",
        "role": "assistant",
        "phase": "final_answer",
        "content": [{"type": "output_text", "text": answer}],
    });
    let events = [
        json!({"type": "response.output_text.delta", "delta": "I will review this."}),
        json!({"type": "response.output_item.done", "item": commentary}),
        json!({"type": "response.output_text.delta", "delta": answer}),
        json!({"type": "response.output_item.done", "item": final_answer}),
        json!({"type": "response.completed", "response": {"status": "completed"}}),
    ];
    let mut bytes = Vec::new();
    for event in events {
        bytes.extend_from_slice(format!("data: {event}\n\n").as_bytes());
    }
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    let (url, server) = fake_server(vec![ResponseChunk {
        delay: Duration::ZERO,
        bytes,
    }])
    .await;
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::CodexResponses, url, generous_timeouts())).unwrap();
    let mut observer = RecordingObserver::default();
    let output = gateway
        .generate(
            &input(),
            &request(ModelApi::CodexResponses),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .unwrap();

    assert_eq!(output.message["content"], answer);
    assert_eq!(
        output.message["_responses_items"],
        json!([commentary, final_answer])
    );
    let mut replay = input();
    replay.messages.push(output.message);
    let replay = super::responses_request(&replay).unwrap();
    assert_eq!(replay["input"][1], commentary);
    assert_eq!(replay["input"][2], final_answer);
    assert_eq!(
        observer.observations,
        [
            Observation::TextDelta {
                text: "I will review this.".to_owned(),
            },
            Observation::TextDelta {
                text: answer.to_owned(),
            },
        ]
    );
    server.await.unwrap();
}

#[tokio::test]
async fn http_gateway_rejects_fatal_stop_reasons_and_tags_length_truncation() {
    let answer = r#"{"outcome":"completed","result":"Done","artifact":"result"}"#;
    let fatal_cases = [
        (
            ModelApi::ChatCompletions,
            vec![json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": answer},
                    "finish_reason": "content_filter",
                }],
            })],
            "content_filter",
        ),
        (
            ModelApi::CodexResponses,
            vec![
                json!({"type": "response.output_text.delta", "delta": answer}),
                json!({"type": "response.done", "response": {"status": "cancelled"}}),
            ],
            "cancelled",
        ),
    ];
    for (api, events, reason) in fatal_cases {
        let mut bytes = Vec::new();
        for event in events {
            bytes.extend_from_slice(format!("data: {event}\n\n").as_bytes());
        }
        bytes.extend_from_slice(b"data: [DONE]\n\n");
        let (url, server) = fake_server(vec![ResponseChunk {
            delay: Duration::ZERO,
            bytes,
        }])
        .await;
        let mut gateway = HttpModelGateway::new(config(api, url, generous_timeouts())).unwrap();
        let error = gateway
            .generate(
                &input(),
                &request(api),
                &mut RecordingObserver::default(),
                &AtomicAbort::default(),
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("model stream failed: completion ended with {reason}"),
            "{api} {reason}",
        );
        server.await.unwrap();
    }

    let length_cases = [
        (
            ModelApi::ChatCompletions,
            vec![json!({
                "choices": [{
                    "index": 0,
                    "delta": {"content": answer},
                    "finish_reason": "length",
                }],
            })],
        ),
        (
            ModelApi::CodexResponses,
            vec![
                json!({"type": "response.output_text.delta", "delta": answer}),
                json!({"type": "response.incomplete", "response": {"status": "incomplete"}}),
            ],
        ),
    ];
    for (api, events) in length_cases {
        let mut bytes = Vec::new();
        for event in events {
            bytes.extend_from_slice(format!("data: {event}\n\n").as_bytes());
        }
        bytes.extend_from_slice(b"data: [DONE]\n\n");
        let (url, server) = fake_server(vec![ResponseChunk {
            delay: Duration::ZERO,
            bytes,
        }])
        .await;
        let mut gateway = HttpModelGateway::new(config(api, url, generous_timeouts())).unwrap();
        let output = gateway
            .generate(
                &input(),
                &request(api),
                &mut RecordingObserver::default(),
                &AtomicAbort::default(),
            )
            .await
            .expect("length-truncated responses surface for runner continuation");

        assert_eq!(
            output
                .telemetry
                .get("finish_reason")
                .and_then(Value::as_str),
            Some("length"),
            "{api} length",
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn http_gateway_preserves_completed_tool_batches() {
    let calls = [
        json!({"id": "call-first", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"pwd\"}"}}),
        json!({"id": "call-second", "type": "function", "function": {"name": "bash", "arguments": "{\"command\":\"git status\"}"}}),
    ];
    let mut response_events = vec![json!({
        "type": "response.output_item.done",
        "item": {
            "type": "message",
            "phase": "commentary",
            "content": [{"type": "output_text", "text": "Checking the workspace."}],
        },
    })];
    let mut chat_calls = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        response_events.push(json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "call_id": call["id"],
                "name": call["function"]["name"],
                "arguments": call["function"]["arguments"],
            },
        }));
        let mut chat_call = call.as_object().unwrap().clone();
        chat_call.insert("index".to_owned(), json!(index));
        chat_calls.push(chat_call);
    }
    response_events.push(json!({
        "type": "response.completed",
        "response": {"status": "completed"},
    }));
    let chat_events = vec![json!({
        "choices": [{
            "index": 0,
            "delta": {"content": "Checking the workspace.", "tool_calls": chat_calls},
            "finish_reason": "tool_calls",
        }],
    })];
    for (api, events) in [
        (ModelApi::ChatCompletions, chat_events),
        (ModelApi::CodexResponses, response_events),
    ] {
        let mut bytes = Vec::new();
        for event in events {
            bytes.extend_from_slice(format!("data: {event}\n\n").as_bytes());
        }
        bytes.extend_from_slice(b"data: [DONE]\n\n");
        let (url, server) = fake_server(vec![ResponseChunk {
            delay: Duration::ZERO,
            bytes,
        }])
        .await;
        let mut gateway = HttpModelGateway::new(config(api, url, generous_timeouts())).unwrap();
        let output = gateway
            .generate(
                &input(),
                &request(api),
                &mut RecordingObserver::default(),
                &AtomicAbort::default(),
            )
            .await
            .unwrap();

        assert_eq!(output.message["tool_calls"], json!(calls), "{api}");
        assert_eq!(output.message["content"], "Checking the workspace.");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn http_gateway_reports_first_output_idle_and_total_timeouts() {
    let cases = [
        (
            vec![ResponseChunk {
                delay: Duration::from_millis(40),
                bytes: b"data: [DONE]\n\n".to_vec(),
            }],
            ModelTransportTimeouts::new(
                Duration::from_millis(10),
                Duration::from_secs(1),
                Duration::from_secs(1),
            ),
            "model request timed out before first output",
        ),
        (
            vec![
                ResponseChunk {
                    delay: Duration::ZERO,
                    bytes: b": ready".to_vec(),
                },
                ResponseChunk {
                    delay: Duration::ZERO,
                    bytes: b"data: [DONE]\n\n".to_vec(),
                },
            ],
            ModelTransportTimeouts::new(
                Duration::from_secs(1),
                Duration::from_millis(10),
                Duration::from_secs(1),
            ),
            "model request timed out waiting for streamed output",
        ),
        (
            (0..20)
                .map(|_| ResponseChunk {
                    delay: Duration::from_millis(4),
                    bytes: b": keepalive\n\n".to_vec(),
                })
                .collect(),
            ModelTransportTimeouts::new(
                Duration::from_secs(1),
                Duration::from_millis(20),
                Duration::from_millis(15),
            ),
            "model request exceeded total timeout",
        ),
    ];
    for (chunks, timeouts, expected) in cases {
        let (url, server) = fake_server(chunks).await;
        let mut gateway =
            HttpModelGateway::new(config(ModelApi::ChatCompletions, url, timeouts)).unwrap();
        let error = gateway
            .generate(
                &input(),
                &request(ModelApi::ChatCompletions),
                &mut RecordingObserver::default(),
                &AtomicAbort::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), expected);
        server.abort();
    }
}

#[tokio::test]
async fn http_gateway_first_output_timeout_includes_headers_and_first_body_bytes() {
    let chunks = vec![ResponseChunk {
        delay: Duration::from_millis(20),
        bytes: concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
    }];
    let (url, server) = fake_server_with_timing("200 OK", Duration::from_millis(20), chunks).await;
    let timeouts = ModelTransportTimeouts::new(
        Duration::from_millis(30),
        Duration::from_secs(1),
        Duration::from_secs(1),
    );
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::ChatCompletions, url, timeouts)).unwrap();

    let error = gateway
        .generate(
            &input(),
            &request(ModelApi::ChatCompletions),
            &mut RecordingObserver::default(),
            &AtomicAbort::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "model request timed out before first output"
    );
    server.abort();
}

#[tokio::test]
async fn http_gateway_total_timeout_bounds_a_streaming_error_body() {
    let mut chunks = Vec::new();
    for _index in 0..20 {
        chunks.push(ResponseChunk {
            delay: Duration::from_millis(4),
            bytes: b"x".to_vec(),
        });
    }
    let (url, server) = fake_server_with_status("429 Too Many Requests", chunks).await;
    let timeouts = ModelTransportTimeouts::new(
        Duration::from_secs(1),
        Duration::from_millis(20),
        Duration::from_millis(15),
    );
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::ChatCompletions, url, timeouts)).unwrap();

    let error = gateway
        .generate(
            &input(),
            &request(ModelApi::ChatCompletions),
            &mut RecordingObserver::default(),
            &AtomicAbort::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "model request exceeded total timeout");
    server.abort();
}

#[tokio::test]
async fn http_gateway_checks_cancellation_while_waiting_for_output() {
    let chunks = vec![ResponseChunk {
        delay: Duration::from_secs(1),
        bytes: b"data: [DONE]\n\n".to_vec(),
    }];
    let (url, server) = fake_server(chunks).await;
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::ChatCompletions, url, generous_timeouts())).unwrap();
    let abort = Arc::new(AtomicAbort::default());
    let cancel = Arc::clone(&abort);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancel.cancelled.store(true, Ordering::SeqCst);
    });

    let error = gateway
        .generate(
            &input(),
            &request(ModelApi::ChatCompletions),
            &mut RecordingObserver::default(),
            abort.as_ref(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "model request aborted: cancelled");
    server.abort();
}

#[test]
fn sse_byte_decoder_bounds_partial_events_and_preserves_split_utf8() {
    let mut decoder = SseByteDecoder::new(64);
    assert!(decoder.push(b"data: h\xc3").unwrap().is_empty());
    assert_eq!(decoder.push(b"\xa9\n\n").unwrap(), ["hé"]);

    let endpoint = ModelHttpEndpoint::new("http://127.0.0.1:1/model");
    let _config = HttpModelGatewayConfig::new(Some(endpoint), None).with_max_sse_event_bytes(8);
    let mut decoder = SseByteDecoder::new(8);
    let error = decoder.push(b"data: too much").unwrap_err();
    assert_eq!(
        error.to_string(),
        "model stream failed: SSE event exceeded 8 bytes"
    );
}

#[tokio::test]
async fn http_gateway_sends_response_format_for_chat_completions_output_schema() {
    let schema = json!({
        "type": "object",
        "properties": {
            "action": {"enum": ["noop", "reply"]},
            "text": {"type": "string"},
        },
        "required": ["action"],
        "additionalProperties": false,
    })
    .as_object()
    .unwrap()
    .clone();
    let chunks = vec![ResponseChunk {
        delay: Duration::ZERO,
        bytes: concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"{\\\"action\\\":\\\"reply\\\"}\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
        .as_bytes()
        .to_vec(),
    }];
    let (url, server) = fake_server(chunks).await;
    let mut gateway =
        HttpModelGateway::new(config(ModelApi::ChatCompletions, url, generous_timeouts())).unwrap();
    let mut model_input = input();
    model_input.tools = vec![json!({
        "type": "function",
        "function": {"name": "bash", "parameters": {"type": "object"}},
    })];
    model_input.output_schema = Some(schema.clone());
    model_input.force_output_schema = true;
    let output = gateway
        .generate(
            &model_input,
            &request(ModelApi::ChatCompletions),
            &mut RecordingObserver::default(),
            &AtomicAbort::default(),
        )
        .await
        .unwrap();
    assert_eq!(output.message["content"], "{\"action\":\"reply\"}");

    let raw_request = server.await.unwrap();
    let headers_end = find_bytes(&raw_request, b"\r\n\r\n").expect("HTTP header terminator");
    let body: Value =
        serde_json::from_slice(&raw_request[headers_end + 4..]).expect("JSON request body");
    assert!(body.get("tools").is_none());
    assert!(body.get("tool_choice").is_none());
    assert_eq!(
        body["response_format"],
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": "agent_output",
                "schema": Value::Object(schema),
            },
        })
    );
}
