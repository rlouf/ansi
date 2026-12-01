//! Drives one configured model endpoint over bounded streaming HTTP.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use jiff::{SignedDuration, Timestamp};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};

use super::anthropic::{AnthropicStreamDecoder, anthropic_request};
use super::chat_completions::{ChatStreamDecoder, chat_completions_request};
use super::responses::{ResponsesStreamDecoder, responses_request};
use super::{
    AbortReason, AbortSignal, AgentObserver, DecodedModelStream, ModelGateway, ModelInput,
    ModelOutput, ModelRequest, Observation, SseByteDecoder,
};
use crate::error::AgentError;

const CHAT_COMPLETIONS_API: &str = "chat-completions";
const RESPONSES_API: &str = "codex-responses";
const ANTHROPIC_API: &str = "anthropic-messages";
const DEFAULT_MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const DEFAULT_MAX_RETRIES: usize = 3;
const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Supplies one model endpoint and its caller-provided authentication data.
#[derive(Clone)]
pub struct ModelHttpEndpoint {
    url: String,
    bearer_token: Option<String>,
    headers: BTreeMap<String, String>,
}

impl ModelHttpEndpoint {
    /// Creates one endpoint without implicit credentials or headers.
    ///
    /// # Examples
    ///
    /// ```
    /// let endpoint = ansi_agent::ModelHttpEndpoint::new("http://127.0.0.1:8080/v1/chat/completions");
    /// let _gateway = ansi_agent::HttpModelGateway::new(
    ///     ansi_agent::HttpModelGatewayConfig::new(Some(endpoint), None),
    /// ).unwrap();
    /// ```
    pub fn new(url: impl Into<String>) -> Self {
        ModelHttpEndpoint {
            url: url.into(),
            bearer_token: None,
            headers: BTreeMap::new(),
        }
    }

    /// Adds a caller-provided bearer token.
    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }

    /// Adds one caller-provided request header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }
}

/// Defines first-output, idle, and total request bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelTransportTimeouts {
    /// Bounds the complete request through its first response bytes.
    pub first_output: Duration,
    /// Bounds silence between received response byte chunks.
    pub idle: Duration,
    /// Bounds the complete request including all streamed output.
    pub total: Duration,
}

impl ModelTransportTimeouts {
    /// Creates explicit transport timeout bounds.
    pub fn new(first_output: Duration, idle: Duration, total: Duration) -> Self {
        ModelTransportTimeouts {
            first_output,
            idle,
            total,
        }
    }
}

impl Default for ModelTransportTimeouts {
    fn default() -> Self {
        ModelTransportTimeouts {
            first_output: Duration::from_secs(600),
            idle: Duration::from_secs(120),
            total: Duration::from_secs(1800),
        }
    }
}

/// Configures bounded retry and backoff for transient model HTTP failures.
///
/// Retries apply only before any response bytes are streamed to the observer:
/// rate limits (`429`), request timeouts (`408`), server/overload statuses
/// (`500`, `502`, `503`, `504`, `529`), and pre-response transport errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelRetryPolicy {
    /// Maximum number of retries after the initial attempt fails.
    pub max_retries: usize,
    /// Base backoff delay before the first retry; doubles on each attempt.
    pub initial_backoff: Duration,
    /// Upper bound on any single retry delay, including `Retry-After`.
    pub max_backoff: Duration,
}

impl ModelRetryPolicy {
    /// Creates an explicit transient retry policy.
    pub fn new(max_retries: usize, initial_backoff: Duration, max_backoff: Duration) -> Self {
        ModelRetryPolicy {
            max_retries,
            initial_backoff,
            max_backoff,
        }
    }

    /// Disables automatic retries.
    pub fn none() -> Self {
        ModelRetryPolicy {
            max_retries: 0,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        }
    }
}

impl Default for ModelRetryPolicy {
    fn default() -> Self {
        ModelRetryPolicy {
            max_retries: DEFAULT_MAX_RETRIES,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
        }
    }
}

/// Configures the concrete streamed HTTP gateway.
#[derive(Clone)]
pub struct HttpModelGatewayConfig {
    chat_completions: Option<ModelHttpEndpoint>,
    responses: Option<ModelHttpEndpoint>,
    anthropic: Option<ModelHttpEndpoint>,
    timeouts: ModelTransportTimeouts,
    retry: ModelRetryPolicy,
    max_sse_event_bytes: usize,
}

impl HttpModelGatewayConfig {
    /// Creates a configuration with explicit protocol endpoints.
    pub fn new(
        chat_completions: Option<ModelHttpEndpoint>,
        responses: Option<ModelHttpEndpoint>,
    ) -> Self {
        HttpModelGatewayConfig {
            chat_completions,
            responses,
            anthropic: None,
            timeouts: ModelTransportTimeouts::default(),
            retry: ModelRetryPolicy::default(),
            max_sse_event_bytes: DEFAULT_MAX_SSE_EVENT_BYTES,
        }
    }

    /// Configures the endpoint for Anthropic Messages requests.
    pub fn with_anthropic(mut self, endpoint: ModelHttpEndpoint) -> Self {
        self.anthropic = Some(endpoint);
        self
    }

    /// Replaces all three timeout bounds.
    pub fn with_timeouts(mut self, timeouts: ModelTransportTimeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Replaces the transient retry policy.
    pub fn with_retry_policy(mut self, retry: ModelRetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Replaces the maximum buffered bytes for one SSE event.
    pub fn with_max_sse_event_bytes(mut self, max_sse_event_bytes: usize) -> Self {
        self.max_sse_event_bytes = max_sse_event_bytes;
        self
    }
}

/// Streams live model responses through the provider-neutral gateway boundary.
pub struct HttpModelGateway {
    client: reqwest::Client,
    config: HttpModelGatewayConfig,
}

impl HttpModelGateway {
    /// Creates a gateway without reading credentials or endpoint configuration.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError`] when an injected header cannot be represented by
    /// the HTTP client.
    pub fn new(config: HttpModelGatewayConfig) -> Result<Self, AgentError> {
        validate_endpoint(config.chat_completions.as_ref())?;
        validate_endpoint(config.responses.as_ref())?;
        validate_endpoint(config.anthropic.as_ref())?;
        let client = reqwest::Client::builder()
            .connect_timeout(config.timeouts.first_output)
            .build()
            .map_err(|error| AgentError::model(format!("model client failed: {error}")))?;
        Ok(HttpModelGateway { client, config })
    }
}

impl ModelGateway for HttpModelGateway {
    fn generate<'a>(
        &'a mut self,
        input: &'a ModelInput,
        request: &'a ModelRequest,
        observer: &'a mut dyn AgentObserver,
        abort: &'a dyn AbortSignal,
    ) -> Pin<Box<dyn Future<Output = Result<ModelOutput, AgentError>> + 'a>> {
        Box::pin(async move {
            if let Some(reason) = abort.reason() {
                return Err(abort_error(reason));
            }
            let protocol = Protocol::parse(request.api.as_deref())?;
            let endpoint = self.endpoint(protocol, request.url.as_deref())?;
            let input = resolved_input(input, request);
            let mut body = match protocol {
                Protocol::ChatCompletions => chat_completions_request(&input)?,
                Protocol::Responses => responses_request(&input)?,
                Protocol::Anthropic => anthropic_request(&input)?,
            };
            body.insert("stream".to_owned(), Value::Bool(true));
            let future = self.stream_with_retries(protocol, endpoint, body, observer, abort);
            match tokio::time::timeout(self.config.timeouts.total, future).await {
                Ok(result) => result,
                Err(_) => Err(AgentError::model("model request exceeded total timeout")),
            }
        })
    }
}

enum StreamAttemptError {
    Fatal(AgentError),
    Retryable {
        error: AgentError,
        retry_after: Option<Duration>,
        summary: String,
    },
}

impl HttpModelGateway {
    async fn stream_with_retries(
        &self,
        protocol: Protocol,
        endpoint: ModelHttpEndpoint,
        body: Map<String, Value>,
        observer: &mut dyn AgentObserver,
        abort: &dyn AbortSignal,
    ) -> Result<ModelOutput, AgentError> {
        let headers = endpoint_headers(&endpoint)?;
        let max_attempts = self.config.retry.max_retries.saturating_add(1);
        for attempt in 0..max_attempts {
            if let Some(reason) = abort.reason() {
                return Err(abort_error(reason));
            }
            match self
                .stream_once(protocol, &endpoint.url, &headers, &body, observer, abort)
                .await
            {
                Ok(output) => return Ok(output),
                Err(StreamAttemptError::Fatal(error)) => return Err(error),
                Err(StreamAttemptError::Retryable {
                    error,
                    retry_after,
                    summary,
                }) => {
                    if attempt + 1 >= max_attempts {
                        return Err(error);
                    }
                    let delay = compute_backoff(self.config.retry, attempt, retry_after);
                    observer.observe(Observation::Status {
                        status: "retrying".to_owned(),
                        text: format!(
                            "{summary}; retrying in {} (attempt {}/{max_attempts})",
                            format_delay(delay),
                            attempt + 2
                        ),
                    });
                    sleep_abortable(delay, abort).await?;
                }
            }
        }
        Err(AgentError::model("model request failed: retries exhausted"))
    }

    async fn stream_once(
        &self,
        protocol: Protocol,
        url: &str,
        headers: &HeaderMap,
        body: &Map<String, Value>,
        observer: &mut dyn AgentObserver,
        abort: &dyn AbortSignal,
    ) -> Result<ModelOutput, StreamAttemptError> {
        let request = self.client.post(url).headers(headers.clone()).json(body);
        let first_output_started = tokio::time::Instant::now();
        let response = wait_for(request.send(), self.config.timeouts.first_output, abort)
            .await
            .map_err(|failure| {
                StreamAttemptError::Fatal(failure.into_error(WaitPhase::FirstOutput))
            })?
            .map_err(|error| {
                let agent_error = AgentError::model(format!("model request failed: {error}"));
                if is_retryable_transport_error(&error) {
                    StreamAttemptError::Retryable {
                        error: agent_error,
                        retry_after: None,
                        summary: format!("Model transport error ({error})"),
                    }
                } else {
                    StreamAttemptError::Fatal(agent_error)
                }
            })?;
        let status = response.status();
        if status.is_client_error() || status.is_server_error() || status.is_redirection() {
            let status_code = status.as_u16();
            let retry_after = parse_retry_after(response.headers());
            let response_url = response.url().to_string();
            let body = wait_for(response.bytes(), self.config.timeouts.idle, abort)
                .await
                .map_err(|failure| StreamAttemptError::Fatal(failure.into_error(WaitPhase::Idle)))?
                .map_err(|error| {
                    StreamAttemptError::Fatal(AgentError::model(format!(
                        "model request failed: {error}"
                    )))
                })?;
            let body = if body.len() > 2048 {
                &body[..2048]
            } else {
                &body
            };
            let body = serde_json::from_slice::<Value>(body)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body).trim().to_owned()));
            let error =
                AgentError::model(super::http_error_detail(status_code, &response_url, &body));
            if is_retryable_status(status_code) {
                return Err(StreamAttemptError::Retryable {
                    error,
                    retry_after,
                    summary: format!("Provider returned HTTP {status_code}"),
                });
            }
            return Err(StreamAttemptError::Fatal(error));
        }
        let mut stream = response.bytes_stream();
        let mut sse = SseByteDecoder::new(self.config.max_sse_event_bytes);
        let mut decoder = ProtocolDecoder::new(protocol);
        let mut received_output = false;
        loop {
            let (timeout, phase) = if received_output {
                (self.config.timeouts.idle, WaitPhase::Idle)
            } else {
                let timeout = self
                    .config
                    .timeouts
                    .first_output
                    .checked_sub(first_output_started.elapsed())
                    .filter(|timeout| !timeout.is_zero())
                    .ok_or_else(|| {
                        StreamAttemptError::Fatal(AgentError::model(
                            "model request timed out before first output",
                        ))
                    })?;
                (timeout, WaitPhase::FirstOutput)
            };
            let next = wait_for(stream.next(), timeout, abort)
                .await
                .map_err(|failure| StreamAttemptError::Fatal(failure.into_error(phase)))?;
            let Some(next) = next else {
                break;
            };
            received_output = true;
            let bytes = next.map_err(|error| {
                StreamAttemptError::Fatal(AgentError::model(format!(
                    "model request failed: {error}"
                )))
            })?;
            for frame in sse.push(&bytes).map_err(StreamAttemptError::Fatal)? {
                let observations = decoder
                    .push_frame(&frame)
                    .map_err(StreamAttemptError::Fatal)?;
                forward_observations(observations, observer);
            }
        }
        for frame in sse.finish().map_err(StreamAttemptError::Fatal)? {
            let observations = decoder
                .push_frame(&frame)
                .map_err(StreamAttemptError::Fatal)?;
            forward_observations(observations, observer);
        }
        if let Some(reason) = abort.reason() {
            return Err(StreamAttemptError::Fatal(abort_error(reason)));
        }
        let decoded = decoder.finish().map_err(StreamAttemptError::Fatal)?;
        model_output(decoded).map_err(StreamAttemptError::Fatal)
    }

    fn endpoint(
        &self,
        protocol: Protocol,
        selected_url: Option<&str>,
    ) -> Result<ModelHttpEndpoint, AgentError> {
        let endpoint = match protocol {
            Protocol::ChatCompletions => self.config.chat_completions.as_ref(),
            Protocol::Responses => self.config.responses.as_ref(),
            Protocol::Anthropic => self.config.anthropic.as_ref(),
        };
        let Some(endpoint) = endpoint else {
            return Err(AgentError::model(format!(
                "model request failed: no {} endpoint is configured",
                protocol.as_str()
            )));
        };
        let mut endpoint = endpoint.clone();
        if let Some(selected_url) = selected_url {
            endpoint.url = selected_url.to_owned();
        }
        Ok(endpoint)
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

fn is_retryable_transport_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request()
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(ms) = headers
        .get("retry-after-ms")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .and_then(parse_nonnegative_number)
    {
        return Some(Duration::from_secs_f64(ms / 1000.0));
    }
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)?;
    if let Some(seconds) = parse_nonnegative_number(raw) {
        return Some(Duration::from_secs_f64(seconds));
    }
    let target = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(raw)
        .ok()?;
    let delta = target.duration_since(Timestamp::now());
    if delta < SignedDuration::ZERO {
        Some(Duration::ZERO)
    } else {
        Duration::try_from(delta).ok()
    }
}

fn parse_nonnegative_number(raw: &str) -> Option<f64> {
    let parsed = raw.parse::<f64>().ok()?;
    if parsed.is_finite() && parsed >= 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn compute_backoff(
    policy: ModelRetryPolicy,
    attempt: usize,
    retry_after: Option<Duration>,
) -> Duration {
    if let Some(server_delay) = retry_after {
        return server_delay.min(policy.max_backoff);
    }
    let factor = 1_u32
        .checked_shl(attempt.min(20) as u32)
        .unwrap_or(u32::MAX);
    let base = policy
        .initial_backoff
        .saturating_mul(factor)
        .min(policy.max_backoff);
    if base.is_zero() {
        return Duration::ZERO;
    }
    let jitter_budget_ms = (base.as_millis() / 4) as u64;
    if jitter_budget_ms == 0 {
        return base;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos.wrapping_add((attempt as u64).wrapping_mul(0x9e37_79b9));
    let jitter_ms = mixed % (jitter_budget_ms + 1);
    base.saturating_add(Duration::from_millis(jitter_ms))
        .min(policy.max_backoff)
}

fn format_delay(delay: Duration) -> String {
    let millis = delay.as_millis();
    if millis >= 1000 && millis.is_multiple_of(1000) {
        format!("{}s", millis / 1000)
    } else if millis >= 1000 {
        format!("{:.1}s", delay.as_secs_f64())
    } else {
        format!("{millis}ms")
    }
}

async fn sleep_abortable(delay: Duration, abort: &dyn AbortSignal) -> Result<(), AgentError> {
    if let Some(reason) = abort.reason() {
        return Err(abort_error(reason));
    }
    if delay.is_zero() {
        return Ok(());
    }
    let sleep = tokio::time::sleep(delay);
    let mut sleep = Box::pin(sleep);
    loop {
        if let Some(reason) = abort.reason() {
            return Err(abort_error(reason));
        }
        tokio::select! {
            () = &mut sleep => return Ok(()),
            () = tokio::time::sleep(ABORT_POLL_INTERVAL) => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Protocol {
    ChatCompletions,
    Responses,
    Anthropic,
}

impl Protocol {
    fn parse(value: Option<&str>) -> Result<Self, AgentError> {
        match value.unwrap_or(CHAT_COMPLETIONS_API) {
            CHAT_COMPLETIONS_API => Ok(Protocol::ChatCompletions),
            RESPONSES_API => Ok(Protocol::Responses),
            ANTHROPIC_API => Ok(Protocol::Anthropic),
            value => Err(AgentError::model(format!(
                "model request failed: unsupported model API {value}"
            ))),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Protocol::ChatCompletions => CHAT_COMPLETIONS_API,
            Protocol::Responses => RESPONSES_API,
            Protocol::Anthropic => ANTHROPIC_API,
        }
    }
}

enum ProtocolDecoder {
    ChatCompletions(ChatStreamDecoder),
    Responses(ResponsesStreamDecoder),
    Anthropic(AnthropicStreamDecoder),
}

impl ProtocolDecoder {
    fn new(protocol: Protocol) -> Self {
        match protocol {
            Protocol::ChatCompletions => {
                ProtocolDecoder::ChatCompletions(ChatStreamDecoder::default())
            }
            Protocol::Responses => ProtocolDecoder::Responses(ResponsesStreamDecoder::default()),
            Protocol::Anthropic => ProtocolDecoder::Anthropic(AnthropicStreamDecoder::default()),
        }
    }

    fn push_frame(&mut self, frame: &str) -> Result<Vec<Observation>, AgentError> {
        match self {
            ProtocolDecoder::ChatCompletions(decoder) => decoder.push_frame(frame),
            ProtocolDecoder::Responses(decoder) => decoder.push_frame(frame),
            ProtocolDecoder::Anthropic(decoder) => decoder.push_frame(frame),
        }
    }

    fn finish(self) -> Result<DecodedModelStream, AgentError> {
        match self {
            ProtocolDecoder::ChatCompletions(decoder) => decoder.finish(),
            ProtocolDecoder::Responses(decoder) => decoder.finish(),
            ProtocolDecoder::Anthropic(decoder) => decoder.finish(),
        }
    }
}

enum WaitFailure {
    Aborted(AbortReason),
    TimedOut,
}

#[derive(Clone, Copy)]
enum WaitPhase {
    FirstOutput,
    Idle,
}

impl WaitFailure {
    fn into_error(self, phase: WaitPhase) -> AgentError {
        match self {
            WaitFailure::Aborted(reason) => abort_error(reason),
            WaitFailure::TimedOut => match phase {
                WaitPhase::FirstOutput => {
                    AgentError::model("model request timed out before first output")
                }
                WaitPhase::Idle => {
                    AgentError::model("model request timed out waiting for streamed output")
                }
            },
        }
    }
}

async fn wait_for<F, T>(
    future: F,
    timeout: Duration,
    abort: &dyn AbortSignal,
) -> Result<T, WaitFailure>
where
    F: Future<Output = T>,
{
    let mut future = Box::pin(future);
    let deadline = tokio::time::sleep(timeout);
    let mut deadline = Box::pin(deadline);
    loop {
        if let Some(reason) = abort.reason() {
            return Err(WaitFailure::Aborted(reason));
        }
        tokio::select! {
            output = &mut future => return Ok(output),
            () = &mut deadline => return Err(WaitFailure::TimedOut),
            () = tokio::time::sleep(ABORT_POLL_INTERVAL) => {}
        }
    }
}

fn validate_endpoint(endpoint: Option<&ModelHttpEndpoint>) -> Result<(), AgentError> {
    let Some(endpoint) = endpoint else {
        return Ok(());
    };
    endpoint_headers(endpoint).map(|_| ())
}

fn endpoint_headers(endpoint: &ModelHttpEndpoint) -> Result<HeaderMap, AgentError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(token) = &endpoint.bearer_token {
        let value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| AgentError::model("model client failed: invalid bearer token"))?;
        headers.insert(AUTHORIZATION, value);
    }
    for (name, value) in &endpoint.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            AgentError::model(format!("model client failed: invalid header {name}"))
        })?;
        let value = HeaderValue::from_str(value).map_err(|_| {
            AgentError::model(format!(
                "model client failed: invalid header value for {name}"
            ))
        })?;
        headers.insert(name, value);
    }
    Ok(headers)
}

fn resolved_input(input: &ModelInput, request: &ModelRequest) -> ModelInput {
    let mut input = input.clone();
    if request.model.is_some() {
        input.selected_model = request.model.clone();
    }
    if request.session_id.is_some() {
        input.session_id = request.session_id.clone();
    }
    if request.thinking.is_some() {
        input.thinking = request.thinking.clone();
    }
    input
}

fn forward_observations(observations: Vec<Observation>, observer: &mut dyn AgentObserver) {
    for observation in observations {
        observer.observe(observation);
    }
}

fn model_output(decoded: DecodedModelStream) -> Result<ModelOutput, AgentError> {
    let choices = decoded.response.get("choices").and_then(Value::as_array);
    let Some(choice) = choices
        .and_then(|choices| choices.first())
        .and_then(Value::as_object)
    else {
        return Err(AgentError::model(
            "model stream failed: no completion choice received",
        ));
    };
    match choice.get("finish_reason").and_then(Value::as_str) {
        Some("stop" | "tool_calls") => {}
        Some(reason) => {
            return Err(AgentError::model(format!(
                "model stream failed: completion ended with {reason}"
            )));
        }
        None => {
            return Err(AgentError::model(
                "model stream failed: completion finish reason is missing",
            ));
        }
    }
    let Some(message) = choice.get("message").and_then(Value::as_object).cloned() else {
        return Err(AgentError::model(
            "model stream failed: completion message is invalid",
        ));
    };
    let mut telemetry = Map::new();
    for key in ["usage", "stop_reason", "model", "id"] {
        if let Some(value) = decoded.response.get(key) {
            telemetry.insert(key.to_owned(), value.clone());
        }
    }
    let mut streamed_content = false;
    for observation in decoded.observations {
        match observation {
            Observation::TextDelta { text: _ } => streamed_content = true,
            Observation::ReasoningDelta { text: _ } => {}
            Observation::Status { status: _, text: _ } => {}
            Observation::ToolCallStarted {
                name: _,
                capability_id: _,
                input: _,
            } => {}
            Observation::ToolCallFinished {
                name: _,
                capability_id: _,
                status: _,
                result: _,
            } => {}
        }
    }
    Ok(ModelOutput {
        message,
        telemetry,
        streamed_content,
    })
}

fn abort_error(reason: AbortReason) -> AgentError {
    AgentError::model(format!("model request aborted: {reason}"))
}
