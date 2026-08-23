//! Provides session-aware web search and extraction through Parallel.

use std::env;
use std::time::Duration;

use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};

use crate::capability::{
    CapabilityErrorCode, CapabilityExecutor, CapabilityId, CapabilityInvocation, CapabilityOutcome,
    CapabilityProvider, ProviderSetupError, SessionContext, ToolContract,
};

/// Identifies the canonical web-search tool contract.
pub const WEB_SEARCH: &str = "web.search";
/// Identifies the canonical web-fetch tool contract.
pub const WEB_FETCH: &str = "web.fetch";

const DEFAULT_BASE_URL: &str = "https://api.parallel.ai";
const DEFAULT_API_KEY_ENV: &str = "PARALLEL_API_KEY";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_RESPONSE_LIMIT: u64 = 4_194_304;

/// Configures the Parallel-backed web capability provider.
pub struct ParallelProvider {
    api_key: ApiKeySource,
    base_url: String,
    timeout: Duration,
    response_body_limit: u64,
}

impl ParallelProvider {
    /// Creates a provider that reads its API key from `PARALLEL_API_KEY`.
    #[must_use]
    pub fn from_environment() -> Self {
        Self::from_api_key_environment(DEFAULT_API_KEY_ENV)
    }

    /// Creates a provider that reads its API key from the named environment variable.
    #[must_use]
    pub fn from_api_key_environment(name: impl Into<String>) -> Self {
        Self {
            api_key: ApiKeySource::Environment(name.into()),
            base_url: DEFAULT_BASE_URL.to_owned(),
            timeout: DEFAULT_TIMEOUT,
            response_body_limit: DEFAULT_RESPONSE_LIMIT,
        }
    }

    /// Creates a provider with an explicit API key.
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: ApiKeySource::Explicit(ApiKey(api_key.into())),
            base_url: DEFAULT_BASE_URL.to_owned(),
            timeout: DEFAULT_TIMEOUT,
            response_body_limit: DEFAULT_RESPONSE_LIMIT,
        }
    }

    /// Replaces the Parallel API base URL.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Replaces the complete request deadline.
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
}

impl Default for ParallelProvider {
    fn default() -> Self {
        Self::from_environment()
    }
}

impl CapabilityProvider for ParallelProvider {
    fn contracts(&self) -> Vec<ToolContract> {
        contracts()
    }

    fn start(
        &self,
        _context: &SessionContext,
    ) -> Result<Box<dyn CapabilityExecutor>, ProviderSetupError> {
        let base_url = validate_base_url(&self.base_url)?;
        let config = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(self.timeout))
            .build();
        Ok(Box::new(ParallelExecutor {
            api_key: self.api_key.resolve(),
            search_endpoint: format!("{base_url}/v1/search"),
            extract_endpoint: format!("{base_url}/v1/extract"),
            response_body_limit: self.response_body_limit,
            session_id: None,
            agent: ureq::Agent::new_with_config(config),
        }))
    }
}

/// Returns the canonical contracts implemented by [`ParallelProvider`].
#[must_use]
pub fn contracts() -> Vec<ToolContract> {
    vec![search_contract(), fetch_contract()]
}

/// Returns the canonical Parallel web-search contract.
#[must_use]
pub fn search_contract() -> ToolContract {
    contract::<SearchArguments>(WEB_SEARCH)
}

/// Returns the canonical Parallel web-fetch contract.
#[must_use]
pub fn fetch_contract() -> ToolContract {
    contract::<FetchArguments>(WEB_FETCH)
}

fn contract<T: JsonSchema>(id: &str) -> ToolContract {
    let parameters = serde_json::to_value(schema_for!(T))
        .expect("a generated JSON Schema is always serializable");
    ToolContract::new(CapabilityId::new(id), parameters)
}

enum ApiKeySource {
    Environment(String),
    Explicit(ApiKey),
}

impl ApiKeySource {
    fn resolve(&self) -> Result<ApiKey, String> {
        match self {
            Self::Environment(name) => {
                let value = env::var(name)
                    .map_err(|_error| format!("Parallel web tools require ${name}"))?;
                if value.trim().is_empty() {
                    return Err(format!("Parallel web tools require a non-empty ${name}"));
                }
                Ok(ApiKey(value))
            }
            Self::Explicit(api_key) if api_key.0.trim().is_empty() => {
                Err("Parallel web tools require a non-empty API key".to_owned())
            }
            Self::Explicit(api_key) => Ok(api_key.clone()),
        }
    }
}

#[derive(Clone)]
struct ApiKey(String);

struct ParallelExecutor {
    api_key: Result<ApiKey, String>,
    search_endpoint: String,
    extract_endpoint: String,
    response_body_limit: u64,
    session_id: Option<String>,
    agent: ureq::Agent,
}

impl CapabilityExecutor for ParallelExecutor {
    fn execute(&mut self, invocation: CapabilityInvocation) -> CapabilityOutcome {
        match invocation.capability_id().as_str() {
            WEB_SEARCH => self.search(invocation.arguments().clone()),
            WEB_FETCH => self.fetch(invocation.arguments().clone()),
            _ => CapabilityOutcome::error(
                CapabilityErrorCode::UnknownCapability,
                format!(
                    "Parallel provider does not own {}",
                    invocation.capability_id().as_str()
                ),
            ),
        }
    }
}

impl ParallelExecutor {
    fn search(&mut self, arguments: serde_json::Value) -> CapabilityOutcome {
        let Ok(arguments) = serde_json::from_value::<SearchArguments>(arguments) else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::InvalidArguments,
                "search_web arguments do not match its contract",
            );
        };
        let mut request = serde_json::to_value(arguments)
            .expect("validated Parallel search arguments are always serializable");
        insert_session_id(&mut request, self.session_id.as_deref());
        self.send(self.search_endpoint.clone(), request)
    }

    fn fetch(&mut self, arguments: serde_json::Value) -> CapabilityOutcome {
        let Ok(arguments) = serde_json::from_value::<FetchArguments>(arguments) else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::InvalidArguments,
                "fetch_url arguments do not match its contract",
            );
        };
        let full_content = arguments.full_content;
        let mut request = serde_json::to_value(arguments)
            .expect("validated Parallel fetch arguments are always serializable");
        request
            .as_object_mut()
            .expect("validated Parallel fetch arguments form an object")
            .remove("full_content");
        if full_content {
            request
                .as_object_mut()
                .expect("validated Parallel fetch arguments form an object")
                .insert(
                    "advanced_settings".to_owned(),
                    serde_json::json!({"full_content": true}),
                );
        }
        insert_session_id(&mut request, self.session_id.as_deref());
        self.send(self.extract_endpoint.clone(), request)
    }

    fn send(&mut self, endpoint: String, request: serde_json::Value) -> CapabilityOutcome {
        let api_key = match &self.api_key {
            Ok(api_key) => api_key,
            Err(message) => {
                return CapabilityOutcome::error(CapabilityErrorCode::Io, message.clone());
            }
        };
        let response = self
            .agent
            .post(&endpoint)
            .header("accept", "application/json")
            .header("x-api-key", &api_key.0)
            .send_json(&request);
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                return CapabilityOutcome::error(
                    CapabilityErrorCode::Io,
                    format!("Parallel request failed: {error}"),
                );
            }
        };
        let status = response.status().as_u16();
        let response = response
            .body_mut()
            .with_config()
            .limit(self.response_body_limit)
            .read_to_string();
        let response = match response {
            Ok(response) => response,
            Err(ureq::Error::BodyExceedsLimit(_limit)) => {
                return CapabilityOutcome::error(
                    CapabilityErrorCode::Io,
                    format!(
                        "Parallel response exceeded the {} byte limit",
                        self.response_body_limit
                    ),
                );
            }
            Err(error) => {
                return CapabilityOutcome::error(
                    CapabilityErrorCode::Io,
                    format!("could not read Parallel response: {error}"),
                );
            }
        };
        let response_value = serde_json::from_str::<serde_json::Value>(&response);
        if !(200..300).contains(&status) {
            return CapabilityOutcome::error(
                CapabilityErrorCode::Io,
                parallel_error_message(status, response_value.as_ref().ok()),
            );
        }
        let Ok(response_value) = response_value else {
            return CapabilityOutcome::error(
                CapabilityErrorCode::Io,
                "Parallel returned a malformed JSON response",
            );
        };
        if let Some(session_id) = response_value
            .get("session_id")
            .and_then(serde_json::Value::as_str)
        {
            self.session_id = Some(session_id.to_owned());
        }
        CapabilityOutcome::success(response)
    }
}

fn validate_base_url(base_url: &str) -> Result<String, ProviderSetupError> {
    let base_url = base_url.trim_end_matches('/');
    let uri = base_url
        .parse::<ureq::http::Uri>()
        .map_err(|_error| ProviderSetupError::new("invalid Parallel API base URL"))?;
    let valid_scheme = match uri.scheme_str() {
        Some("http") | Some("https") => true,
        Some(_scheme) => false,
        None => false,
    };
    if !valid_scheme || uri.authority().is_none() || base_url.contains(['?', '#']) {
        return Err(ProviderSetupError::new("invalid Parallel API base URL"));
    }
    Ok(base_url.to_owned())
}

fn insert_session_id(request: &mut serde_json::Value, session_id: Option<&str>) {
    let Some(session_id) = session_id else {
        return;
    };
    request
        .as_object_mut()
        .expect("validated Parallel arguments form an object")
        .insert(
            "session_id".to_owned(),
            serde_json::Value::String(session_id.to_owned()),
        );
}

fn parallel_error_message(status: u16, response: Option<&serde_json::Value>) -> String {
    let message = response
        .and_then(|response| response.get("error"))
        .and_then(|error| error.get("message"))
        .and_then(serde_json::Value::as_str);
    match message {
        Some(message) => format!("Parallel returned HTTP {status}: {message}"),
        None => format!("Parallel returned HTTP {status}"),
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SearchArguments {
    #[schemars(length(min = 1, max = 5000))]
    objective: Option<String>,
    #[schemars(length(min = 1, max = 5))]
    search_queries: Vec<String>,
    mode: Option<SearchMode>,
    #[schemars(range(min = 1))]
    max_chars_total: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SearchMode {
    Turbo,
    Fast,
    Basic,
    Advanced,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct FetchArguments {
    #[schemars(length(min = 1, max = 20))]
    urls: Vec<String>,
    #[schemars(length(min = 1, max = 5000))]
    objective: Option<String>,
    #[schemars(length(min = 1, max = 5))]
    search_queries: Option<Vec<String>>,
    #[serde(default)]
    full_content: bool,
    #[schemars(range(min = 1))]
    max_chars_total: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use tempfile::TempDir;

    fn start(provider: &ParallelProvider) -> Box<dyn CapabilityExecutor> {
        let workspace = TempDir::new().unwrap();
        let context = SessionContext::new(workspace.path()).unwrap();
        provider.start(&context).unwrap()
    }

    #[test]
    fn contracts_reject_unknown_fields_and_bound_collections() {
        let search = search_contract();
        assert_eq!(search.canonical_parameters()["additionalProperties"], false);
        assert_eq!(
            search.canonical_parameters()["properties"]["search_queries"]["maxItems"],
            5
        );
        let fetch = fetch_contract();
        assert_eq!(
            fetch.canonical_parameters()["properties"]["urls"]["maxItems"],
            20
        );
    }

    #[test]
    fn unavailable_environment_key_is_a_recoverable_tool_error() {
        let provider = ParallelProvider::from_api_key_environment(
            "ANSI_TEST_PARALLEL_API_KEY_THAT_DOES_NOT_EXIST",
        );
        let mut executor = start(&provider);
        let outcome = executor.execute(CapabilityInvocation::new(
            CapabilityId::new(WEB_SEARCH),
            serde_json::json!({"search_queries": ["ansi rust agent"]}),
        ));

        assert!(outcome.is_error());
        assert_eq!(outcome.error_code(), Some(CapabilityErrorCode::Io));
        assert!(outcome.content().contains("ANSI_TEST_PARALLEL_API_KEY"));
    }

    #[test]
    fn malformed_arguments_do_not_attempt_a_request() {
        let provider = ParallelProvider::new("test-key");
        let mut executor = start(&provider);
        let outcome = executor.execute(CapabilityInvocation::new(
            CapabilityId::new(WEB_FETCH),
            serde_json::json!({"urls": [], "unknown": true}),
        ));

        assert!(outcome.is_error());
        assert_eq!(
            outcome.error_code(),
            Some(CapabilityErrorCode::InvalidArguments)
        );
    }

    #[test]
    fn search_session_is_reused_by_following_extract() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _address) = listener.accept().unwrap();
            let (stream, request_line, headers, body) = read_request(stream);
            assert_eq!(request_line, "POST /v1/search HTTP/1.1");
            assert!(headers.contains("x-api-key: test-key"));
            assert_eq!(body["search_queries"], serde_json::json!(["rust agents"]));
            assert!(body.get("session_id").is_none());
            write_response(
                stream,
                serde_json::json!({
                    "search_id": "search_1",
                    "results": [],
                    "session_id": "session_1"
                }),
            );

            let (stream, _address) = listener.accept().unwrap();
            let (stream, request_line, headers, body) = read_request(stream);
            assert_eq!(request_line, "POST /v1/extract HTTP/1.1");
            assert!(headers.contains("x-api-key: test-key"));
            assert_eq!(body["session_id"], "session_1");
            assert_eq!(body["advanced_settings"]["full_content"], true);
            write_response(
                stream,
                serde_json::json!({
                    "extract_id": "extract_1",
                    "results": [],
                    "errors": [],
                    "session_id": "session_1"
                }),
            );
        });

        let provider = ParallelProvider::new("test-key").with_base_url(base_url);
        let mut executor = start(&provider);
        let search = executor.execute(CapabilityInvocation::new(
            CapabilityId::new(WEB_SEARCH),
            serde_json::json!({"search_queries": ["rust agents"]}),
        ));
        assert!(!search.is_error(), "{}", search.content());

        let fetch = executor.execute(CapabilityInvocation::new(
            CapabilityId::new(WEB_FETCH),
            serde_json::json!({
                "urls": ["https://example.com"],
                "full_content": true
            }),
        ));
        assert!(!fetch.is_error(), "{}", fetch.content());
        server.join().unwrap();
    }

    fn read_request(stream: TcpStream) -> (TcpStream, String, String, serde_json::Value) {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut headers = String::new();
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            let lowercase = line.to_ascii_lowercase();
            if let Some(value) = lowercase.strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap();
            }
            headers.push_str(&lowercase);
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).unwrap();
        let stream = reader.into_inner();
        (
            stream,
            request_line.trim_end().to_owned(),
            headers,
            serde_json::from_slice(&body).unwrap(),
        )
    }

    fn write_response(mut stream: TcpStream, body: serde_json::Value) {
        let body = serde_json::to_string(&body).unwrap();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }
}
