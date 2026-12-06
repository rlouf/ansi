use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::{
    HttpModelGateway, HttpModelGatewayConfig, ModelHttpEndpoint, ModelRetryPolicy,
    ModelTransportTimeouts, compute_backoff, parse_retry_after,
};
use crate::model::{
    AbortReason, AbortSignal, AgentObserver, ModelApi, ModelGateway, ModelInput, ModelRequest,
    Observation,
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
        self.cancelled
            .load(Ordering::SeqCst)
            .then_some(AbortReason::Cancelled)
    }
}

fn input() -> ModelInput {
    ModelInput {
        messages: vec![
            json!({"role": "user", "content": "Hello"})
                .as_object()
                .expect("object")
                .clone(),
        ],
        tools: Vec::new(),
        tool_choice: json!("auto"),
        max_tokens: 64,
        selected_model: Some("unit-model".to_owned()),
        session_id: Some("session-retry".to_owned()),
        thinking: None,
        temperature: None,
        output_schema: None,
        force_output_schema: false,
    }
}

fn request() -> ModelRequest {
    ModelRequest {
        api: Some(ModelApi::ChatCompletions),
        model: Some("unit-model".to_owned()),
        url: None,
        thinking: None,
        session_id: Some("session-retry".to_owned()),
    }
}

fn ok_sse_response() -> String {
    let body = concat!(
        "data: {\"id\":\"chat-ok\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn error_response(status: &str, extra_headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) {
    let mut buf = [0_u8; 4096];
    let _ = socket.read(&mut buf).await;
}

async fn scripted_server(responses: Vec<String>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            server_hits.fetch_add(1, Ordering::SeqCst);
            read_http_request(&mut socket).await;
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://{addr}/v1/chat/completions"), hits)
}

#[tokio::test]
async fn retries_transient_429_and_529_and_recovers() {
    let (url, hits) = scripted_server(vec![
        error_response(
            "429 Too Many Requests",
            "Retry-After: 0\r\n",
            r#"{"error":{"message":"rate limited"}}"#,
        ),
        error_response(
            "529 Overloaded",
            "retry-after-ms: 1\r\n",
            r#"{"error":{"message":"overloaded"}}"#,
        ),
        ok_sse_response(),
    ])
    .await;
    let config = HttpModelGatewayConfig::new(Some(ModelHttpEndpoint::new(url)), None)
        .with_timeouts(ModelTransportTimeouts::new(
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(5),
        ))
        .with_retry_policy(ModelRetryPolicy::new(
            3,
            Duration::from_millis(5),
            Duration::from_millis(50),
        ));
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let mut observer = RecordingObserver::default();

    let output = gateway
        .generate(&input(), &request(), &mut observer, &AtomicAbort::default())
        .await
        .expect("should recover on attempt 3");

    assert_eq!(output.message["content"], "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert!(
        observer
            .observations
            .iter()
            .any(|o| matches!(o, Observation::Status { status, text } if status == "retrying" && text.contains("429")))
    );
    assert!(
        observer
            .observations
            .iter()
            .any(|o| matches!(o, Observation::Status { status, text } if status == "retrying" && text.contains("529")))
    );
}

#[tokio::test]
async fn does_not_retry_non_retryable_4xx_errors() {
    for status in ["400 Bad Request", "401 Unauthorized", "403 Forbidden"] {
        let (url, hits) = scripted_server(vec![
            error_response(status, "", r#"{"error":{"message":"bad request"}}"#),
            ok_sse_response(),
        ])
        .await;
        let config =
            HttpModelGatewayConfig::new(Some(ModelHttpEndpoint::new(url)), None).with_retry_policy(
                ModelRetryPolicy::new(3, Duration::from_millis(1), Duration::from_millis(10)),
            );
        let mut gateway = HttpModelGateway::new(config).expect("gateway");
        let err = gateway
            .generate(
                &input(),
                &request(),
                &mut RecordingObserver::default(),
                &AtomicAbort::default(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("bad request"), "{status}: {err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "{status} must not retry");
    }
}

#[tokio::test]
async fn returns_provider_error_after_exhausting_retries() {
    let (url, hits) = scripted_server(vec![
        error_response(
            "503 Service Unavailable",
            "",
            r#"{"error":{"message":"busy 1"}}"#,
        ),
        error_response(
            "503 Service Unavailable",
            "",
            r#"{"error":{"message":"busy 2"}}"#,
        ),
        error_response(
            "503 Service Unavailable",
            "",
            r#"{"error":{"message":"busy 3"}}"#,
        ),
    ])
    .await;
    let config =
        HttpModelGatewayConfig::new(Some(ModelHttpEndpoint::new(url)), None).with_retry_policy(
            ModelRetryPolicy::new(2, Duration::from_millis(1), Duration::from_millis(10)),
        );
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let err = gateway
        .generate(
            &input(),
            &request(),
            &mut RecordingObserver::default(),
            &AtomicAbort::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert!(err.to_string().contains("503 Service Unavailable"));
    assert!(err.to_string().ends_with(": busy 3"));
}

#[tokio::test]
async fn retry_policy_none_disables_retries() {
    let (url, hits) = scripted_server(vec![
        error_response(
            "429 Too Many Requests",
            "",
            r#"{"error":{"message":"slow down"}}"#,
        ),
        ok_sse_response(),
    ])
    .await;
    let config = HttpModelGatewayConfig::new(Some(ModelHttpEndpoint::new(url)), None)
        .with_retry_policy(ModelRetryPolicy::none());
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let err = gateway
        .generate(
            &input(),
            &request(),
            &mut RecordingObserver::default(),
            &AtomicAbort::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(err.to_string().contains("429 Too Many Requests"));
}

#[tokio::test]
async fn abort_interrupts_retry_backoff_immediately() {
    let (url, hits) = scripted_server(vec![
        error_response(
            "429 Too Many Requests",
            "Retry-After: 5\r\n",
            r#"{"error":{"message":"wait"}}"#,
        ),
        ok_sse_response(),
    ])
    .await;
    let config =
        HttpModelGatewayConfig::new(Some(ModelHttpEndpoint::new(url)), None).with_retry_policy(
            ModelRetryPolicy::new(3, Duration::from_secs(5), Duration::from_secs(10)),
        );
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let abort = Arc::new(AtomicAbort::default());
    let trigger = Arc::clone(&abort);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        trigger.cancelled.store(true, Ordering::SeqCst);
    });

    let started = Instant::now();
    let err = gateway
        .generate(
            &input(),
            &request(),
            &mut RecordingObserver::default(),
            abort.as_ref(),
        )
        .await
        .unwrap_err();

    assert_eq!(err.to_string(), "model request aborted: cancelled");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn does_not_retry_after_partial_stream_output() {
    let partial = concat!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half\"}}]}\n\n"
    )
    .to_owned();
    let (url, hits) = scripted_server(vec![partial, ok_sse_response()]).await;
    let config =
        HttpModelGatewayConfig::new(Some(ModelHttpEndpoint::new(url)), None).with_retry_policy(
            ModelRetryPolicy::new(3, Duration::from_millis(1), Duration::from_millis(10)),
        );
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let mut observer = RecordingObserver::default();

    let err = gateway
        .generate(&input(), &request(), &mut observer, &AtomicAbort::default())
        .await
        .unwrap_err();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(err.to_string().contains("stream ended before [DONE]"));
    assert_eq!(
        observer.observations,
        vec![Observation::TextDelta {
            text: "half".to_owned()
        }]
    );
}

#[test]
fn parses_retry_after_seconds_millis_http_date_and_clamps_backoff() {
    let mut headers = HeaderMap::new();
    headers.insert(RETRY_AFTER, HeaderValue::from_static("3"));
    assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(3)));

    headers.insert("retry-after-ms", HeaderValue::from_static("250"));
    assert_eq!(
        parse_retry_after(&headers),
        Some(Duration::from_millis(250))
    );

    let mut date_headers = HeaderMap::new();
    let future = jiff::fmt::rfc2822::DateTimePrinter::new()
        .timestamp_to_string(&(Timestamp::now() + SignedDuration::from_secs(10)))
        .expect("rfc2822 timestamp");
    date_headers.insert(
        RETRY_AFTER,
        HeaderValue::from_str(&future).expect("header value"),
    );
    let parsed = parse_retry_after(&date_headers).expect("parsed date");
    assert!(parsed <= Duration::from_secs(11));

    let policy = ModelRetryPolicy::new(3, Duration::from_millis(100), Duration::from_millis(500));
    assert_eq!(
        compute_backoff(policy, 0, Some(Duration::from_secs(60))),
        Duration::from_millis(500)
    );
    let exp = compute_backoff(policy, 1, None);
    assert!(exp >= Duration::from_millis(200) && exp <= Duration::from_millis(250));
}

fn sse_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn ok_responses_sse() -> String {
    sse_response(concat!(
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"recovered\"}]}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        "data: [DONE]\n\n"
    ))
}

fn ok_anthropic_sse() -> String {
    sse_response(concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ok\",\"model\":\"claude\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":10}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"recovered\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    ))
}

fn request_with_api(api: ModelApi) -> ModelRequest {
    ModelRequest {
        api: Some(api),
        model: Some("unit-model".to_owned()),
        url: None,
        thinking: None,
        session_id: Some("session-retry".to_owned()),
    }
}

#[tokio::test]
async fn retries_pre_output_responses_overload_sse_error_and_recovers() {
    let overloaded = sse_response(concat!(
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.in_progress\",\"sequence_number\":1,\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"error\",\"sequence_number\":3,\"error\":{\"message\":\"Our servers are currently overloaded. Please try again later.\",\"type\":\"service_unavailable_error\",\"param\":null,\"code\":\"server_is_overloaded\",\"headers\":{\"retry-after\":\"364\",\"retry-after-ms\":\"364000\"}}}\n\n"
    ));
    let (url, hits) = scripted_server(vec![overloaded, ok_responses_sse()]).await;
    let config = HttpModelGatewayConfig::new(None, Some(ModelHttpEndpoint::new(url)))
        .with_timeouts(ModelTransportTimeouts::new(
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(5),
        ))
        .with_retry_policy(ModelRetryPolicy::new(
            3,
            Duration::from_millis(5),
            Duration::from_millis(25),
        ));
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let mut observer = RecordingObserver::default();

    let output = gateway
        .generate(
            &input(),
            &request_with_api(ModelApi::CodexResponses),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .expect("should recover on retry after pre-output overload SSE error");

    assert_eq!(output.message["content"], "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(observer.observations.iter().any(|observation| matches!(
        observation,
        Observation::Status { status, text }
            if status == "retrying" && text.contains("server_is_overloaded") && text.contains("25ms")
    )));
}

#[tokio::test]
async fn retries_pre_output_responses_failed_server_error_and_recovers() {
    let failed = sse_response(concat!(
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_error\",\"message\":\"temporary failure\"}}}\n\n"
    ));
    let (url, hits) = scripted_server(vec![failed, ok_responses_sse()]).await;
    let config =
        HttpModelGatewayConfig::new(None, Some(ModelHttpEndpoint::new(url))).with_retry_policy(
            ModelRetryPolicy::new(2, Duration::from_millis(1), Duration::from_millis(10)),
        );
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let mut observer = RecordingObserver::default();

    let output = gateway
        .generate(
            &input(),
            &request_with_api(ModelApi::CodexResponses),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .expect("should recover from pre-output response.failed server_error");

    assert_eq!(output.message["content"], "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn retries_pre_output_anthropic_overloaded_sse_error_and_recovers() {
    let overloaded = sse_response(concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":10}}}\n\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
    ));
    let (url, hits) = scripted_server(vec![overloaded, ok_anthropic_sse()]).await;
    let config = HttpModelGatewayConfig::new(None, None)
        .with_anthropic(ModelHttpEndpoint::new(url))
        .with_retry_policy(ModelRetryPolicy::new(
            2,
            Duration::from_millis(1),
            Duration::from_millis(10),
        ));
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let mut observer = RecordingObserver::default();

    let output = gateway
        .generate(
            &input(),
            &request_with_api(ModelApi::AnthropicMessages),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .expect("should recover from pre-output Anthropic overloaded_error");

    assert_eq!(output.message["content"], "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(observer.observations.iter().any(|observation| matches!(
        observation,
        Observation::Status { status, text }
            if status == "retrying" && text.contains("overloaded_error")
    )));
}

#[tokio::test]
async fn does_not_retry_sse_overload_after_partial_output() {
    let partial_then_overloaded = sse_response(concat!(
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"half\"}\n\n",
        "data: {\"type\":\"error\",\"sequence_number\":3,\"error\":{\"message\":\"Overloaded\",\"type\":\"service_unavailable_error\",\"code\":\"server_is_overloaded\"}}\n\n"
    ));
    let (url, hits) = scripted_server(vec![partial_then_overloaded, ok_responses_sse()]).await;
    let config =
        HttpModelGatewayConfig::new(None, Some(ModelHttpEndpoint::new(url))).with_retry_policy(
            ModelRetryPolicy::new(3, Duration::from_millis(1), Duration::from_millis(10)),
        );
    let mut gateway = HttpModelGateway::new(config).expect("gateway");
    let mut observer = RecordingObserver::default();

    let err = gateway
        .generate(
            &input(),
            &request_with_api(ModelApi::CodexResponses),
            &mut observer,
            &AtomicAbort::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(err.to_string().contains("server_is_overloaded"));
    assert_eq!(
        observer.observations,
        vec![Observation::TextDelta {
            text: "half".to_owned()
        }]
    );
}

#[tokio::test]
async fn does_not_retry_non_retryable_pre_output_sse_error() {
    let invalid = sse_response(concat!(
        "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"status\":\"in_progress\"}}\n\n",
        "data: {\"type\":\"error\",\"sequence_number\":1,\"error\":{\"message\":\"context window exceeded\",\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\"}}\n\n"
    ));
    let (url, hits) = scripted_server(vec![invalid, ok_responses_sse()]).await;
    let config =
        HttpModelGatewayConfig::new(None, Some(ModelHttpEndpoint::new(url))).with_retry_policy(
            ModelRetryPolicy::new(3, Duration::from_millis(1), Duration::from_millis(10)),
        );
    let mut gateway = HttpModelGateway::new(config).expect("gateway");

    let err = gateway
        .generate(
            &input(),
            &request_with_api(ModelApi::CodexResponses),
            &mut RecordingObserver::default(),
            &AtomicAbort::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(err.to_string().contains("context_length_exceeded"));
}
