//! ChatGPT-subscription authentication and Codex Responses transport.

use std::collections::BTreeSet;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use fs2::FileExt as _;
use serde::Deserialize;

use crate::provider::conversation::{
    AssistantMessage, Conversation, ConversationMessage, ProviderState, ToolCall,
};
use crate::provider::model::{
    CancellationToken, ConversationModel, ModelConfigError, ModelError, ModelEvent, ModelEventSink,
    ModelGeneration, ModelOutput, ModelRequest, ModelRequestMetadata, ModelRequestMode,
    ModelTiming, ModelToolDefinition, ModelUsage, ProviderResponseArtifact, ReasoningEffort,
};
use crate::runtime::context::Prompt;

const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";
const DEFAULT_MODEL: &str = "gpt-5.6-sol";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_RESPONSE_LIMIT: u64 = 4_194_304;
const OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const PROVIDER_STATE_ID: &str = "openai-codex-responses";
const EXPIRY_MARGIN_SECONDS: u64 = 300;

/// Configures the Responses endpoint available through a ChatGPT subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatGptCodexConfig {
    endpoint: String,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    auth_path: PathBuf,
    timeout: Duration,
    response_body_limit: u64,
}

impl ChatGptCodexConfig {
    /// Creates the default subscription-backed Codex configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the Codex home directory cannot be determined.
    pub fn default_subscription() -> Result<Self, CodexAuthError> {
        Self::subscription(None, None)
    }

    /// Creates subscription configuration with optional endpoint and model overrides.
    ///
    /// # Errors
    ///
    /// Returns an error when credentials cannot be located or an override is invalid.
    pub fn subscription(
        base_url: Option<&str>,
        model: Option<&str>,
    ) -> Result<Self, CodexAuthError> {
        Self::new(
            base_url.unwrap_or(DEFAULT_BASE_URL),
            model.unwrap_or(DEFAULT_MODEL),
            default_auth_path()?,
        )
        .map_err(CodexAuthError::Configuration)
    }

    /// Creates a configuration with an explicit endpoint, model, and auth file.
    ///
    /// This constructor is useful for self-hosted protocol proxies and tests.
    ///
    /// # Errors
    ///
    /// Returns an error when the base URL or model identifier is invalid.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        auth_path: impl Into<PathBuf>,
    ) -> Result<Self, ModelConfigError> {
        let base_url = base_url.into();
        let model = model.into();
        if model.trim().is_empty() {
            return Err(ModelConfigError::EmptyModel);
        }
        let endpoint = format!("{}/codex/responses", base_url.trim_end_matches('/'));
        let uri = endpoint.parse::<ureq::http::Uri>().map_err(|_error| {
            ModelConfigError::InvalidBaseUrl {
                value: base_url.clone(),
            }
        })?;
        let valid_scheme = match uri.scheme_str() {
            Some("http") | Some("https") => true,
            Some(_scheme) => false,
            None => false,
        };
        if !valid_scheme || uri.authority().is_none() || base_url.contains(['?', '#']) {
            return Err(ModelConfigError::InvalidBaseUrl { value: base_url });
        }
        Ok(Self {
            endpoint,
            model,
            reasoning_effort: None,
            auth_path: auth_path.into(),
            timeout: DEFAULT_TIMEOUT,
            response_body_limit: DEFAULT_RESPONSE_LIMIT,
        })
    }

    /// Requests an explicit reasoning effort from Codex.
    #[must_use]
    pub const fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }

    /// Replaces the deadline for name resolution, connection, upload, the wait
    /// for response headers, and each pause between response-body reads. A
    /// generation may run longer than this in total as long as the server
    /// keeps sending.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Replaces the maximum accepted response size.
    #[must_use]
    pub const fn with_response_body_limit(mut self, limit: u64) -> Self {
        self.response_body_limit = limit;
        self
    }

    /// Returns the exact Codex Responses endpoint.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the selected model identifier.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Returns the Codex CLI credential file used by this adapter.
    #[must_use]
    pub fn auth_path(&self) -> &Path {
        &self.auth_path
    }
}

/// Reports failures while locating or refreshing a Codex CLI login.
#[derive(Debug)]
pub enum CodexAuthError {
    /// Reports invalid Responses configuration.
    Configuration(ModelConfigError),
    /// Reports that no Codex home directory is available.
    MissingHome,
    /// Reports an unavailable Codex CLI login file.
    MissingLogin {
        /// Stores the credential path that was not found.
        path: PathBuf,
    },
    /// Reports an unreadable or malformed login file.
    InvalidLogin {
        /// Stores the credential path that could not be used.
        path: PathBuf,
        /// Stores bounded filesystem or decoding diagnostics.
        message: String,
    },
    /// Reports a failed OAuth refresh.
    Refresh {
        /// Stores bounded OAuth diagnostics.
        message: String,
    },
}

impl fmt::Display for CodexAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => error.fmt(formatter),
            Self::MissingHome => formatter.write_str(
                "could not locate Codex credentials because neither CODEX_HOME nor HOME is set",
            ),
            Self::MissingLogin { path } => write!(
                formatter,
                "Codex login not found at {}; run `codex login` with ChatGPT first",
                path.display()
            ),
            Self::InvalidLogin { path, message } => {
                write!(
                    formatter,
                    "invalid Codex login at {}: {message}",
                    path.display()
                )
            }
            Self::Refresh { message } => {
                write!(formatter, "could not refresh Codex login: {message}")
            }
        }
    }
}

impl Error for CodexAuthError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Configuration(error) => Some(error),
            Self::MissingHome
            | Self::MissingLogin { .. }
            | Self::InvalidLogin { .. }
            | Self::Refresh { .. } => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct AccessToken(String);

impl AccessToken {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AccessToken([REDACTED])")
    }
}

#[derive(Debug)]
struct CodexCredentials {
    access_token: AccessToken,
    account_id: String,
}

#[derive(Debug)]
struct CredentialStore {
    path: PathBuf,
    token_url: String,
    agent: ureq::Agent,
}

impl CredentialStore {
    fn new(path: PathBuf) -> Self {
        let config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        Self {
            path,
            token_url: OAUTH_TOKEN_URL.to_owned(),
            agent: ureq::Agent::new_with_config(config),
        }
    }

    fn load(&self) -> Result<CodexCredentials, CodexAuthError> {
        if !self.path.exists() {
            return Err(CodexAuthError::MissingLogin {
                path: self.path.clone(),
            });
        }
        let mut lock_path = self.path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = open_lock(&lock_path)?;
        lock.lock_exclusive()
            .map_err(|error| invalid_login(&self.path, error))?;
        let result = self.load_locked();
        fs2::FileExt::unlock(&lock).map_err(|error| invalid_login(&self.path, error))?;
        result
    }

    fn load_locked(&self) -> Result<CodexCredentials, CodexAuthError> {
        let mut document = read_auth_document(&self.path)?;
        let tokens = read_tokens(&self.path, &document)?;
        let expiring = token_expiry(&tokens.access_token)
            .is_some_and(|expiry| expiry <= unix_timestamp().saturating_add(EXPIRY_MARGIN_SECONDS));
        let tokens = if expiring {
            let mut refreshed = self.refresh(&tokens.refresh_token)?;
            if refreshed.id_token.is_none() {
                refreshed.id_token.clone_from(&tokens.id_token);
            }
            refreshed.account_id = account_id(&tokens);
            update_auth_document(&mut document, &tokens, &refreshed)?;
            write_auth_document(&self.path, &document)?;
            refreshed
        } else {
            tokens
        };
        let account_id = account_id(&tokens).ok_or_else(|| CodexAuthError::InvalidLogin {
            path: self.path.clone(),
            message: String::from("login does not contain a ChatGPT account identifier"),
        })?;
        Ok(CodexCredentials {
            access_token: AccessToken(tokens.access_token),
            account_id,
        })
    }

    fn refresh(&self, refresh_token: &str) -> Result<AuthTokens, CodexAuthError> {
        if refresh_token.trim().is_empty() {
            return Err(CodexAuthError::Refresh {
                message: String::from("login has no refresh token; run `codex login` again"),
            });
        }
        let body = serde_json::json!({
            "client_id": OAUTH_CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        });
        let mut response = self
            .agent
            .post(&self.token_url)
            .send_json(&body)
            .map_err(|error| CodexAuthError::Refresh {
                message: error.to_string(),
            })?;
        let status = response.status().as_u16();
        let response_body = response
            .body_mut()
            .with_config()
            .limit(1_048_576)
            .read_to_string()
            .map_err(|error| CodexAuthError::Refresh {
                message: error.to_string(),
            })?;
        if !(200..300).contains(&status) {
            return Err(CodexAuthError::Refresh {
                message: format!(
                    "OAuth endpoint returned HTTP {status}: {}",
                    bounded(&response_body)
                ),
            });
        }
        let response: RefreshResponse =
            serde_json::from_str(&response_body).map_err(|error| CodexAuthError::Refresh {
                message: format!("malformed OAuth response: {error}"),
            })?;
        if response.access_token.trim().is_empty() {
            return Err(CodexAuthError::Refresh {
                message: String::from("OAuth response did not contain an access token"),
            });
        }
        Ok(AuthTokens {
            access_token: response.access_token,
            refresh_token: response
                .refresh_token
                .unwrap_or_else(|| refresh_token.to_owned()),
            id_token: response.id_token,
            account_id: None,
        })
    }
}

struct AuthTokens {
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    account_id: Option<String>,
}

#[derive(Deserialize)]
struct RefreshResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

/// Calls the ChatGPT Codex Responses endpoint with Codex CLI credentials.
pub struct ChatGptCodexModel {
    config: ChatGptCodexConfig,
    credentials: CredentialStore,
    agent: ureq::Agent,
    session_id: String,
}

impl ChatGptCodexModel {
    /// Creates a reusable subscription-backed model adapter.
    #[must_use]
    pub fn new(config: ChatGptCodexConfig) -> Self {
        let http_config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_resolve(Some(config.timeout))
            .timeout_connect(Some(config.timeout))
            .timeout_send_request(Some(config.timeout))
            .timeout_send_body(Some(config.timeout))
            .timeout_recv_body(Some(config.timeout))
            .build();
        let session_id = format!("ansi-{}-{}", std::process::id(), unix_timestamp_millis());
        Self {
            credentials: CredentialStore::new(config.auth_path.clone()),
            config,
            agent: ureq::Agent::new_with_config(http_config),
            session_id,
        }
    }

    /// Returns the immutable request configuration.
    #[must_use]
    pub const fn config(&self) -> &ChatGptCodexConfig {
        &self.config
    }

    fn request(
        &self,
        system_prompt: &str,
        conversation: &Conversation,
        tools: &[ModelToolDefinition],
    ) -> Result<serde_json::Value, ModelError> {
        if !conversation.is_ready_for_model() {
            return Err(ModelError::InvalidResponse {
                message: String::from(
                    "conversation has unresolved tool calls and cannot be sent to the model",
                ),
            });
        }
        let input = responses_input(conversation);
        let tools = responses_tools(tools);
        let mut request = serde_json::json!({
            "model": self.config.model,
            "stream": true,
            "store": false,
            "input": input,
            "include": ["reasoning.encrypted_content"],
            "parallel_tool_calls": true,
            "prompt_cache_key": self.session_id,
            "tools": tools,
            "tool_choice": "auto",
        });
        let root = request
            .as_object_mut()
            .expect("the Responses request root must remain an object");
        if !system_prompt.is_empty() {
            root.insert(
                String::from("instructions"),
                serde_json::Value::String(system_prompt.to_owned()),
            );
        }
        let mut reasoning = serde_json::Map::new();
        reasoning.insert(
            String::from("summary"),
            serde_json::Value::String(String::from("auto")),
        );
        if let Some(effort) = self.config.reasoning_effort {
            reasoning.insert(
                String::from("effort"),
                serde_json::Value::String(effort.as_str().to_owned()),
            );
        }
        root.insert(
            String::from("reasoning"),
            serde_json::Value::Object(reasoning),
        );
        Ok(request)
    }

    fn send_streaming(
        &self,
        request: &ModelRequest,
        sink: &mut dyn ModelEventSink,
        cancellation: &CancellationToken,
    ) -> Result<ModelOutput, ModelError> {
        let credentials = self
            .credentials
            .load()
            .map_err(|error| ModelError::Transport {
                message: error.to_string(),
            })?;
        let started = Instant::now();
        let mut response = self
            .agent
            .post(&self.config.endpoint)
            .header(
                "authorization",
                format!("Bearer {}", credentials.access_token.as_str()),
            )
            .header("chatgpt-account-id", &credentials.account_id)
            .header("originator", "ansi")
            .header("openai-beta", "responses=experimental")
            .header("session-id", &self.session_id)
            .header("accept", "text/event-stream")
            .send_json(request.payload())
            .map_err(|error| ModelError::Transport {
                message: error.to_string(),
            })?;
        let status = response.status().as_u16();
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if !(200..300).contains(&status) {
            let response_body = response
                .body_mut()
                .with_config()
                .limit(self.config.response_body_limit)
                .read_to_string()
                .map_err(response_read_error)?;
            return Err(ModelError::HttpStatus {
                status,
                request_id,
                message: response_error_message(&response_body),
            });
        }
        let reader = response
            .body_mut()
            .with_config()
            .limit(self.config.response_body_limit)
            .reader();
        let mut output = read_responses_stream(BufReader::new(reader), sink, cancellation)?;
        if let Some(artifact) = &mut output.provider_response {
            artifact.set_request_id(request_id);
        }
        output.timing = Some(ModelTiming {
            wall_time_millis: elapsed_millis(started),
        });
        Ok(output)
    }
}

impl fmt::Debug for ChatGptCodexModel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChatGptCodexModel")
            .field("config", &self.config)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl ConversationModel for ChatGptCodexModel {
    fn prepare_request(
        &self,
        prompt: Arc<Prompt>,
        _preferred_mode: ModelRequestMode,
    ) -> Result<ModelRequest, ModelError> {
        let metadata = ModelRequestMetadata::new(
            "openai-codex-responses",
            &self.config.model,
            serde_json::json!({
                "include": ["reasoning.encrypted_content"],
                "parallel_tool_calls": true,
                "prompt_cache_key": self.session_id,
                "reasoning": {
                    "effort": self.config.reasoning_effort,
                    "summary": "auto",
                },
                "store": false,
                "stream": true,
                "tool_choice": "auto",
            }),
        );
        let payload = self.request(
            prompt.system_prompt(),
            prompt.conversation(),
            prompt.tools(),
        )?;
        Ok(ModelRequest::new(
            metadata,
            ModelRequestMode::Streaming,
            prompt,
            payload,
        ))
    }

    fn generate<'a>(
        &'a mut self,
        request: &'a ModelRequest,
        events: &'a mut dyn ModelEventSink,
        cancellation: CancellationToken,
    ) -> ModelGeneration<'a> {
        Box::pin(async move {
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            self.send_streaming(request, events, &cancellation)
        })
    }
}

#[derive(Default)]
struct ResponsesAccumulator {
    output_items: Vec<serde_json::Value>,
    completed_output: Option<Vec<serde_json::Value>>,
    usage: Option<ModelUsage>,
    documents: Vec<serde_json::Value>,
    completed: bool,
}

fn read_responses_stream(
    mut reader: impl BufRead,
    sink: &mut dyn ModelEventSink,
    cancellation: &CancellationToken,
) -> Result<ModelOutput, ModelError> {
    let mut accumulator = ResponsesAccumulator::default();
    let mut data = String::new();
    let mut line = String::new();
    loop {
        if cancellation.is_cancelled() {
            return Err(ModelError::Cancelled);
        }
        line.clear();
        let count = reader.read_line(&mut line).map_err(stream_read_error)?;
        if count == 0 {
            if !data.is_empty() {
                apply_responses_event(&data, &mut accumulator, sink)?;
            }
            break;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data.is_empty() {
                apply_responses_event(&data, &mut accumulator, sink)?;
                data.clear();
            }
            continue;
        }
        let Some(value) = line.strip_prefix("data:") else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        if !data.is_empty() {
            data.push('\n');
        }
        data.push_str(value);
    }
    finish_responses_stream(accumulator)
}

fn apply_responses_event(
    data: &str,
    accumulator: &mut ResponsesAccumulator,
    sink: &mut dyn ModelEventSink,
) -> Result<(), ModelError> {
    if data == "[DONE]" {
        return Ok(());
    }
    let event: serde_json::Value =
        serde_json::from_str(data).map_err(|error| ModelError::MalformedResponse {
            message: error.to_string(),
        })?;
    accumulator.documents.push(event.clone());
    let kind = event
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    match kind {
        "response.output_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(serde_json::Value::as_str)
                && !delta.is_empty()
            {
                sink.emit(ModelEvent::AssistantTextDelta(delta.to_owned()));
            }
        }
        "response.output_item.done" => {
            let Some(item) = event.get("item") else {
                return Err(ModelError::MalformedResponse {
                    message: String::from("response.output_item.done is missing its item"),
                });
            };
            accumulator.output_items.push(item.clone());
        }
        "response.completed" | "response.done" => {
            let response = event.get("response").unwrap_or(&event);
            if let Some(output) = response.get("output").and_then(serde_json::Value::as_array) {
                accumulator.completed_output = Some(output.clone());
            }
            accumulator.usage = response.get("usage").and_then(responses_usage);
            accumulator.completed = true;
        }
        "response.failed" | "response.incomplete" | "error" => {
            return Err(ModelError::InvalidResponse {
                message: response_event_error(&event),
            });
        }
        _other => {}
    }
    Ok(())
}

fn finish_responses_stream(accumulator: ResponsesAccumulator) -> Result<ModelOutput, ModelError> {
    if !accumulator.completed {
        return Err(ModelError::InvalidResponse {
            message: String::from("Codex Responses stream ended before response.completed"),
        });
    }
    let items = if accumulator.output_items.is_empty() {
        accumulator.completed_output.unwrap_or_default()
    } else {
        accumulator.output_items
    };
    let message = assistant_from_response_items(&items)?;
    Ok(ModelOutput {
        message,
        usage: accumulator.usage,
        timing: None,
        provider_response: Some(ProviderResponseArtifact::new(
            "openai-codex-responses",
            serde_json::Value::Array(accumulator.documents),
            None,
        )),
    })
}

fn assistant_from_response_items(
    items: &[serde_json::Value],
) -> Result<AssistantMessage, ModelError> {
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut call_ids = BTreeSet::new();
    for item in items {
        let kind = item
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        match kind {
            "message" => append_output_text(item, &mut text)?,
            "function_call" => {
                let call_id = required_string(item, "call_id", "function call")?;
                let name = required_string(item, "name", "function call")?;
                let arguments = required_string(item, "arguments", "function call")?;
                if !call_ids.insert(call_id) {
                    return Err(ModelError::InvalidResponse {
                        message: format!("assistant repeated tool call id {call_id}"),
                    });
                }
                calls.push(ToolCall::new(call_id, name, arguments));
            }
            "reasoning" => {}
            _other => {}
        }
    }
    if text.trim().is_empty() && calls.is_empty() {
        return Err(ModelError::InvalidResponse {
            message: String::from("Codex response contained neither assistant text nor tool calls"),
        });
    }
    let state = ProviderState::new(PROVIDER_STATE_ID, items.to_vec());
    Ok(AssistantMessage::new(text, calls).with_provider_state(state))
}

fn append_output_text(item: &serde_json::Value, text: &mut String) -> Result<(), ModelError> {
    let role = item
        .get("role")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("assistant");
    if role != "assistant" {
        return Err(ModelError::InvalidResponse {
            message: format!("expected assistant response item, received role {role}"),
        });
    }
    let Some(content) = item.get("content").and_then(serde_json::Value::as_array) else {
        return Ok(());
    };
    for part in content {
        let kind = part
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        match kind {
            "output_text" | "refusal" => {
                if let Some(value) = part.get("text").and_then(serde_json::Value::as_str) {
                    text.push_str(value);
                }
            }
            _other => {}
        }
    }
    Ok(())
}

fn responses_input(conversation: &Conversation) -> Vec<serde_json::Value> {
    let mut input = Vec::new();
    for message in conversation.messages() {
        match message {
            ConversationMessage::User(message) => input.push(serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": message.content()}],
            })),
            ConversationMessage::Assistant(message) => {
                let state = message
                    .provider_state()
                    .filter(|state| state.provider() == PROVIDER_STATE_ID);
                if let Some(state) = state {
                    input.extend(state.items().iter().cloned());
                } else {
                    if !message.content().is_empty() {
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{
                                "type": "output_text",
                                "text": message.content(),
                            }],
                        }));
                    }
                    for call in message.tool_calls() {
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": call.id(),
                            "name": call.name(),
                            "arguments": call.arguments_json(),
                        }));
                    }
                }
            }
            ConversationMessage::ToolResult(message) => {
                let output =
                    if message.is_error() && !message.content().trim_start().starts_with("Error") {
                        format!("Error: {}", message.content())
                    } else {
                        message.content().to_owned()
                    };
                input.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id(),
                    "output": output,
                }));
            }
        }
    }
    input
}

fn responses_tools(tools: &[ModelToolDefinition]) -> Vec<serde_json::Value> {
    let mut values = Vec::with_capacity(tools.len());
    for tool in tools {
        values.push(serde_json::json!({
            "type": "function",
            "name": tool.name(),
            "description": tool.description(),
            "parameters": tool.parameters(),
            "strict": false,
        }));
    }
    values
}

fn responses_usage(value: &serde_json::Value) -> Option<ModelUsage> {
    Some(ModelUsage {
        input_tokens: value.get("input_tokens")?.as_u64()?,
        output_tokens: value.get("output_tokens")?.as_u64()?,
    })
}

fn required_string<'a>(
    value: &'a serde_json::Value,
    field: &str,
    context: &str,
) -> Result<&'a str, ModelError> {
    let Some(value) = value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Err(ModelError::InvalidResponse {
            message: format!("{context} is missing a nonempty {field}"),
        });
    };
    Ok(value)
}

fn response_event_error(event: &serde_json::Value) -> String {
    let message = event
        .pointer("/response/error/message")
        .or_else(|| event.pointer("/error/message"))
        .or_else(|| event.get("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Codex Responses request failed");
    bounded(message)
}

fn response_error_message(body: &str) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|value| value.pointer("/error/message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_else(|| body.trim());
    bounded(message)
}

fn response_read_error(error: ureq::Error) -> ModelError {
    match error {
        ureq::Error::BodyExceedsLimit(limit) => ModelError::ResponseTooLarge { limit },
        other => ModelError::Transport {
            message: other.to_string(),
        },
    }
}

fn stream_read_error(error: io::Error) -> ModelError {
    if let Some(source) = error
        .get_ref()
        .and_then(|source| source.downcast_ref::<ureq::Error>())
        && let ureq::Error::BodyExceedsLimit(limit) = source
    {
        return ModelError::ResponseTooLarge { limit: *limit };
    }
    ModelError::Transport {
        message: error.to_string(),
    }
}

fn read_auth_document(path: &Path) -> Result<serde_json::Value, CodexAuthError> {
    let body = fs::read_to_string(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => CodexAuthError::MissingLogin {
            path: path.to_path_buf(),
        },
        _other => invalid_login(path, error),
    })?;
    serde_json::from_str(&body).map_err(|error| invalid_login(path, error))
}

fn read_tokens(path: &Path, document: &serde_json::Value) -> Result<AuthTokens, CodexAuthError> {
    let Some(tokens) = document
        .get("tokens")
        .and_then(serde_json::Value::as_object)
    else {
        return Err(CodexAuthError::InvalidLogin {
            path: path.to_path_buf(),
            message: String::from("missing tokens object; run `codex login` with ChatGPT"),
        });
    };
    let access_token =
        token_field(tokens, "access_token").ok_or_else(|| CodexAuthError::InvalidLogin {
            path: path.to_path_buf(),
            message: String::from("missing access token; run `codex login` with ChatGPT"),
        })?;
    Ok(AuthTokens {
        access_token,
        refresh_token: token_field(tokens, "refresh_token").unwrap_or_default(),
        id_token: token_field(tokens, "id_token"),
        account_id: token_field(tokens, "account_id"),
    })
}

fn token_field(tokens: &serde_json::Map<String, serde_json::Value>, name: &str) -> Option<String> {
    tokens
        .get(name)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn update_auth_document(
    document: &mut serde_json::Value,
    previous: &AuthTokens,
    refreshed: &AuthTokens,
) -> Result<(), CodexAuthError> {
    let Some(tokens) = document
        .get_mut("tokens")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Err(CodexAuthError::Refresh {
            message: String::from("login tokens disappeared during refresh"),
        });
    };
    tokens.insert(
        String::from("access_token"),
        serde_json::Value::String(refreshed.access_token.clone()),
    );
    tokens.insert(
        String::from("refresh_token"),
        serde_json::Value::String(refreshed.refresh_token.clone()),
    );
    let id_token = refreshed.id_token.as_ref().or(previous.id_token.as_ref());
    if let Some(id_token) = id_token {
        tokens.insert(
            String::from("id_token"),
            serde_json::Value::String(id_token.clone()),
        );
    }
    let account_id = account_id(refreshed).or_else(|| account_id(previous));
    if let Some(account_id) = account_id {
        tokens.insert(
            String::from("account_id"),
            serde_json::Value::String(account_id),
        );
    }
    let refreshed_at = chrono::Utc::now().to_rfc3339();
    let Some(document) = document.as_object_mut() else {
        return Err(CodexAuthError::Refresh {
            message: String::from("login document root changed during refresh"),
        });
    };
    document.insert(
        String::from("last_refresh"),
        serde_json::Value::String(refreshed_at),
    );
    Ok(())
}

fn write_auth_document(path: &Path, document: &serde_json::Value) -> Result<(), CodexAuthError> {
    let parent = path.parent().ok_or_else(|| CodexAuthError::InvalidLogin {
        path: path.to_path_buf(),
        message: String::from("credential path has no parent directory"),
    })?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| invalid_login(path, error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|error| invalid_login(path, error))?;
    }
    serde_json::to_writer_pretty(&mut temporary, document)
        .map_err(|error| invalid_login(path, error))?;
    temporary
        .write_all(b"\n")
        .map_err(|error| invalid_login(path, error))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| invalid_login(path, error))?;
    temporary
        .persist(path)
        .map_err(|error| invalid_login(path, error.error))?;
    Ok(())
}

fn open_lock(path: &Path) -> Result<File, CodexAuthError> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| invalid_login(path, error))
}

fn invalid_login(path: &Path, error: impl fmt::Display) -> CodexAuthError {
    CodexAuthError::InvalidLogin {
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

fn account_id(tokens: &AuthTokens) -> Option<String> {
    tokens
        .account_id
        .clone()
        .or_else(|| tokens.id_token.as_deref().and_then(jwt_account_id))
        .or_else(|| jwt_account_id(&tokens.access_token))
}

fn jwt_account_id(token: &str) -> Option<String> {
    let payload = jwt_payload(token)?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|claim| claim.get("chatgpt_account_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

fn token_expiry(token: &str) -> Option<u64> {
    jwt_payload(token)?.get("exp")?.as_u64()
}

fn jwt_payload(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn default_auth_path() -> Result<PathBuf, CodexAuthError> {
    if let Some(home) = env::var_os("CODEX_HOME") {
        return Ok(PathBuf::from(home).join("auth.json"));
    }
    let Some(home) = env::var_os("HOME") else {
        return Err(CodexAuthError::MissingHome);
    };
    Ok(PathBuf::from(home).join(".codex").join("auth.json"))
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unix_timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn elapsed_millis(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn bounded(value: &str) -> String {
    value.chars().take(1_024).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::conversation::{ToolResultMessage, UserMessage};
    use std::io::Read as _;
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    #[derive(Default)]
    struct RecordingEvents(Vec<ModelEvent>);

    impl ModelEventSink for RecordingEvents {
        fn emit(&mut self, event: ModelEvent) {
            self.0.push(event);
        }
    }

    #[test]
    fn response_items_are_decoded_and_replayed_verbatim() {
        let raw_items = vec![
            serde_json::json!({
                "id": "rs_1",
                "type": "reasoning",
                "encrypted_content": "opaque",
                "summary": [],
            }),
            serde_json::json!({
                "id": "fc_1",
                "type": "function_call",
                "call_id": "call_1",
                "name": "read",
                "arguments": "{\"path\":\"src/lib.rs\"}",
                "status": "completed",
            }),
        ];
        let assistant = assistant_from_response_items(&raw_items).unwrap();
        let mut conversation = Conversation::new("inspect").unwrap();
        conversation.push_assistant(assistant).unwrap();
        conversation
            .push_tool_result(ToolResultMessage::success("call_1", "read", "contents"))
            .unwrap();
        conversation
            .push_user(UserMessage::new("continue"))
            .unwrap();

        let input = responses_input(&conversation);

        assert_eq!(&input[1..3], raw_items.as_slice());
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
    }

    #[test]
    fn completed_stream_emits_text_and_preserves_usage() {
        let reasoning = serde_json::json!({
            "id": "rs_1",
            "type": "reasoning",
            "encrypted_content": "opaque",
            "summary": [],
        });
        let item = serde_json::json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "Hello."}],
        });
        let delta = serde_json::json!({
            "type": "response.output_text.delta",
            "delta": "Hello."
        });
        let reasoning_done = serde_json::json!({
            "type": "response.output_item.done",
            "item": reasoning,
        });
        let message_done = serde_json::json!({
            "type": "response.output_item.done",
            "item": item.clone(),
        });
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {
                "output": [item.clone()],
                "usage": {"input_tokens": 12, "output_tokens": 3}
            }
        });
        let stream = format!(
            "data: {delta}\n\ndata: {reasoning_done}\n\ndata: {message_done}\n\ndata: {completed}\n\ndata: [DONE]\n\n"
        );
        let mut events = RecordingEvents::default();

        let output =
            read_responses_stream(stream.as_bytes(), &mut events, &CancellationToken::new())
                .unwrap();

        assert_eq!(output.message.content(), "Hello.");
        assert_eq!(output.usage.unwrap().input_tokens, 12);
        let artifact = output
            .provider_response
            .as_ref()
            .expect("response events should be retained");
        assert_eq!(artifact.provider(), "openai-codex-responses");
        assert_eq!(artifact.request_id(), None);
        let events_document = artifact.document().as_array().unwrap();
        assert_eq!(events_document.len(), 4);
        assert_eq!(events_document[3], completed);
        assert_eq!(
            events.0,
            vec![ModelEvent::AssistantTextDelta(String::from("Hello."))]
        );
        let state = output.message.provider_state().unwrap();
        assert_eq!(state.items().len(), 2);
        assert_eq!(state.items()[0]["encrypted_content"], "opaque");
        assert_eq!(state.items()[1], item);
    }

    #[test]
    fn auth_document_reads_account_claim_without_exposing_token() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "exp": unix_timestamp() + 3_600,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": "account-123"
                }
            })
            .to_string(),
        );
        let tokens = AuthTokens {
            access_token: format!("header.{payload}.signature"),
            refresh_token: String::from("refresh-secret"),
            id_token: None,
            account_id: None,
        };

        assert_eq!(account_id(&tokens).as_deref(), Some("account-123"));
        assert!(format!("{:?}", AccessToken(tokens.access_token)).contains("[REDACTED]"));
    }

    #[test]
    fn model_uses_codex_auth_headers_and_responses_shape() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "exp": unix_timestamp() + 3_600,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": "account-123"
                }
            })
            .to_string(),
        );
        let access_token = format!("header.{payload}.signature");
        fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": "refresh-secret"
                }
            })
            .to_string(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            let item = serde_json::json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Ready."}],
            });
            let completed = serde_json::json!({
                "type": "response.completed",
                "response": {"output": [item]}
            });
            let body = format!("data: {completed}\n\ndata: [DONE]\n\n");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Request-Id: request-codex-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });
        let config = ChatGptCodexConfig::new(base_url, "test-model", auth_path).unwrap();
        let mut model = ChatGptCodexModel::new(config);
        let conversation = Conversation::new("hello").unwrap();
        let tool =
            ModelToolDefinition::new("read", "Read a file", serde_json::json!({"type": "object"}));
        let prompt = Arc::new(Prompt::new("system", conversation, vec![tool]));

        let mut events = RecordingEvents::default();
        let request = model
            .prepare_request(prompt, ModelRequestMode::Complete)
            .unwrap();
        assert_eq!(request.mode(), ModelRequestMode::Streaming);
        let output = model
            .generate_blocking(&request, &mut events, CancellationToken::new())
            .unwrap();
        let sent_request = server.join().unwrap();
        let (headers, body) = sent_request.split_once("\r\n\r\n").unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();

        assert_eq!(output.message.content(), "Ready.");
        let artifact = output
            .provider_response
            .as_ref()
            .expect("provider response should be retained");
        assert_eq!(artifact.request_id(), Some("request-codex-1"));
        assert!(headers.starts_with("POST /codex/responses HTTP/1.1"));
        assert!(headers.to_ascii_lowercase().contains("originator: ansi"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("chatgpt-account-id: account-123")
        );
        assert_eq!(body["store"], false);
        assert_eq!(body["include"][0], "reasoning.encrypted_content");
        assert_eq!(body["input"][0]["content"][0]["text"], "hello");
        assert_eq!(body["tools"][0]["name"], "read");
    }

    #[test]
    fn expired_login_is_refreshed_and_rewritten_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let auth_path = directory.path().join("auth.json");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({"exp": 1}).to_string());
        fs::write(
            &auth_path,
            serde_json::json!({
                "tokens": {
                    "access_token": format!("header.{payload}.signature"),
                    "refresh_token": "old-refresh",
                    "account_id": "account-123"
                },
                "unrelated": "preserved"
            })
            .to_string(),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let token_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _address) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            let body = serde_json::json!({
                "access_token": "new-access",
                "refresh_token": "new-refresh"
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });
        let mut store = CredentialStore::new(auth_path.clone());
        store.token_url = token_url;

        let credentials = store.load().unwrap();
        let request = server.join().unwrap();
        let request_body = request.split_once("\r\n\r\n").unwrap().1;
        let request_body: serde_json::Value = serde_json::from_str(request_body).unwrap();
        let rewritten: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(auth_path).unwrap()).unwrap();

        assert_eq!(credentials.access_token.as_str(), "new-access");
        assert_eq!(credentials.account_id, "account-123");
        assert_eq!(request_body["refresh_token"], "old-refresh");
        assert_eq!(rewritten["tokens"]["access_token"], "new-access");
        assert_eq!(rewritten["tokens"]["refresh_token"], "new-refresh");
        assert_eq!(rewritten["unrelated"], "preserved");
        assert!(rewritten["last_refresh"].is_string());
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut chunk = [0_u8; 4_096];
            let count = stream.read(&mut chunk).unwrap();
            assert!(count > 0);
            bytes.extend_from_slice(&chunk[..count]);
            let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
            let content_length = headers
                .split("\r\n")
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    if !name.eq_ignore_ascii_case("content-length") {
                        return None;
                    }
                    value.trim().parse::<usize>().ok()
                })
                .unwrap();
            if bytes.len() >= header_end + 4 + content_length {
                bytes.truncate(header_end + 4 + content_length);
                return String::from_utf8(bytes).unwrap();
            }
        }
    }
}
