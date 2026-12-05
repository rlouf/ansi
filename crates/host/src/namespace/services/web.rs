//! Adapts ANSI's authenticated Codex web search client to a mounted operation.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ansi_agent::bounded_output;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Operation, Outcome, poison};

const SEARCH_TIMEOUT: Duration = Duration::from_secs(60);
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_OUTPUT_CHARS: usize = 24_000;
const MAX_SOURCE_CHARS: usize = 4_000;
const DEFAULT_SOURCE_LIMIT: usize = 10;
const MAX_SOURCE_LIMIT: usize = 20;
const MAX_OUTPUT_TOKENS: u64 = 4_096;

/// Configures one Codex standalone web search service mount.
#[derive(Clone)]
pub struct WebSearchConfig {
    endpoint: String,
    model: String,
    session_id: String,
    headers: BTreeMap<String, String>,
}

impl std::fmt::Debug for WebSearchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|key| (key.as_str(), "<redacted>"))
            .collect();
        f.debug_struct("WebSearchConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("session_id", &self.session_id)
            .field("headers", &redacted_headers)
            .finish()
    }
}

impl WebSearchConfig {
    /// Creates a search configuration from a Codex Responses endpoint.
    ///
    /// # Errors
    ///
    /// Returns an error when the endpoint has no `/responses` suffix.
    pub fn from_responses_endpoint(
        responses_endpoint: &str,
        model: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Result<Self, String> {
        let endpoint = responses_endpoint.trim_end_matches('/');
        let Some(endpoint) = endpoint.strip_suffix("/responses") else {
            return Err(
                "web search needs a Codex Responses endpoint that ends with /responses".to_owned(),
            );
        };
        Ok(Self {
            endpoint: format!("{endpoint}/alpha/search"),
            model: model.into(),
            session_id: session_id.into(),
            headers: BTreeMap::new(),
        })
    }

    /// Adds the caller-resolved request headers.
    #[must_use]
    pub fn with_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }
}

pub(crate) struct WebSearch {
    config: WebSearchConfig,
    client: OnceLock<reqwest::Client>,
}

impl WebSearch {
    pub(crate) fn new(config: WebSearchConfig) -> Self {
        Self {
            config,
            client: OnceLock::new(),
        }
    }

    fn http_client(&self) -> io::Result<&reqwest::Client> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let client = reqwest::Client::builder()
            .connect_timeout(SEARCH_TIMEOUT)
            .build()
            .map_err(|error| poison(format!("web search client failed: {error}")))?;
        Ok(self.client.get_or_init(|| client))
    }
}

impl Operation for WebSearch {
    fn help(&self) -> String {
        "Search the web using ANSI's authenticated web client.\n".into()
    }

    fn schema(&self) -> Value {
        json!({"type":"object","required":["query"],"additionalProperties":false,"properties":{
            "query":{"type":"string","minLength":1,"maxLength":16000},
            "domains":{"type":"array","items":{"type":"string"}},
            "recency":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":1,"maximum":20}
        }})
    }

    fn validate(&self, input: &Value) -> io::Result<()> {
        let _ = parse_input(input)?;
        Ok(())
    }

    fn execute(&self, input: Value, cancellation: Arc<AtomicBool>) -> io::Result<Outcome> {
        let runtime = crate::io_runtime::io_runtime()?;
        let client = self.http_client()?;
        let request = match parse_input(&input) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Ok(Outcome::Failed(error_result(
                    "invalid-web-search-input",
                    error.to_string(),
                )));
            }
        };
        let result =
            runtime.block_on(execute_search(client, &self.config, request, &cancellation))?;
        if result.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(Outcome::Succeeded(result));
        }
        if cancellation.load(Ordering::SeqCst) {
            return Ok(Outcome::Cancelled(result));
        }
        Ok(Outcome::Failed(result))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchInput {
    query: String,
    domains: Option<Vec<String>>,
    recency: Option<u64>,
    limit: Option<u8>,
}

struct ParsedSearch {
    query: String,
    domains: Option<Vec<String>>,
    recency: Option<u64>,
    limit: usize,
}

fn parse_input(value: &Value) -> io::Result<ParsedSearch> {
    let SearchInput {
        query,
        domains,
        recency,
        limit,
    } = serde_json::from_value(value.clone())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let trimmed = query.trim();
    if trimmed.is_empty()
        || query.chars().count() > 16000
        || limit.is_some_and(|limit| !(1..=MAX_SOURCE_LIMIT as u8).contains(&limit))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid query or source limit",
        ));
    }
    let domains = match domains {
        Some(domains) => {
            let mut cleaned = Vec::with_capacity(domains.len());
            for domain in domains {
                let trimmed = domain.trim();
                if trimmed.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "web search domains must be non-empty strings",
                    ));
                }
                cleaned.push(trimmed.to_owned());
            }
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        }
        None => None,
    };
    Ok(ParsedSearch {
        query: trimmed.to_owned(),
        domains,
        recency,
        limit: limit.map(usize::from).unwrap_or(DEFAULT_SOURCE_LIMIT),
    })
}

#[derive(Deserialize)]
struct SearchResponse {
    output: String,
    #[serde(default)]
    results: Option<Vec<Value>>,
}

async fn execute_search(
    client: &reqwest::Client,
    config: &WebSearchConfig,
    search: ParsedSearch,
    cancellation: &AtomicBool,
) -> io::Result<Value> {
    check_cancelled(cancellation)?;
    let body = request_body(config, &search);
    let headers = request_headers(&config.headers)?;
    let response = wait_for(
        client
            .post(&config.endpoint)
            .headers(headers)
            .json(&body)
            .send(),
        cancellation,
    )
    .await?
    .map_err(|error| poison(format!("web search request failed: {error}")))?;
    let status = response.status();
    let bytes = wait_for(response.bytes(), cancellation)
        .await?
        .map_err(|error| poison(format!("web search response failed: {error}")))?;
    if !status.is_success() {
        return Ok(error_result(
            "web-search-failed",
            format!(
                "Codex web search returned HTTP {}: {}",
                status.as_u16(),
                response_error_detail(&bytes)
            ),
        ));
    }
    let response: SearchResponse = match serde_json::from_slice(&bytes) {
        Ok(response) => response,
        Err(error) => {
            return Ok(error_result(
                "web-search-bad-response",
                format!("Codex web search returned invalid JSON: {error}"),
            ));
        }
    };
    let (text, text_truncated) = bounded_output(&response.output, MAX_OUTPUT_CHARS);
    let (sources, sources_truncated, result_count) =
        bounded_sources(response.results, search.limit);
    Ok(json!({
        "ok": true,
        "content": [{"type": "text", "text": text}],
        "metadata": {
            "provider": "codex",
            "action": "search",
            "request_id": config.session_id,
            "model": config.model,
            "result_count": result_count,
            "truncated": text_truncated || sources_truncated,
            "sources": sources,
        },
    }))
}

fn request_body(config: &WebSearchConfig, search: &ParsedSearch) -> Value {
    let mut query = Map::new();
    query.insert("q".to_owned(), Value::String(search.query.clone()));
    if let Some(domains) = &search.domains {
        query.insert(
            "domains".to_owned(),
            Value::Array(domains.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(recency) = search.recency {
        query.insert("recency".to_owned(), json!(recency));
    }
    json!({
        "id": config.session_id,
        "model": config.model,
        "input": search.query,
        "commands": {"search_query": [Value::Object(query)]},
        "settings": {"allowed_callers": ["direct"]},
        "max_output_tokens": MAX_OUTPUT_TOKENS,
    })
}

fn request_headers(headers: &BTreeMap<String, String>) -> io::Result<HeaderMap> {
    let mut resolved = HeaderMap::new();
    resolved.insert(ACCEPT, HeaderValue::from_static("application/json"));
    resolved.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| poison(format!("web search has an invalid header name {name}")))?;
        if name == ACCEPT || name == CONTENT_TYPE {
            continue;
        }
        let value = HeaderValue::from_str(value)
            .map_err(|_| poison(format!("web search has an invalid value for header {name}")))?;
        resolved.insert(name, value);
    }
    Ok(resolved)
}

fn check_cancelled(cancellation: &AtomicBool) -> io::Result<()> {
    if cancellation.load(Ordering::SeqCst) {
        return Err(poison("tool execution aborted: cancelled"));
    }
    Ok(())
}

async fn wait_for<F, T>(future: F, cancellation: &AtomicBool) -> io::Result<T>
where
    F: Future<Output = T>,
{
    let mut future = Box::pin(future);
    let deadline = tokio::time::sleep(SEARCH_TIMEOUT);
    let mut deadline = Pin::from(Box::new(deadline));
    loop {
        check_cancelled(cancellation)?;
        tokio::select! {
            output = &mut future => return Ok(output),
            () = &mut deadline => return Err(poison("web search request timed out")),
            () = tokio::time::sleep(ABORT_POLL_INTERVAL) => {}
        }
    }
}

fn bounded_sources(results: Option<Vec<Value>>, limit: usize) -> (Vec<Value>, bool, usize) {
    let results = results.unwrap_or_default();
    let result_count = results.len();
    let mut truncated = result_count > limit;
    let sources = results
        .into_iter()
        .take(limit)
        .map(|result| {
            let Ok(encoded) = serde_json::to_string(&result) else {
                truncated = true;
                return json!({"truncated": true, "preview": "source could not be encoded"});
            };
            let (preview, result_truncated) = bounded_output(&encoded, MAX_SOURCE_CHARS);
            if result_truncated {
                truncated = true;
                json!({"truncated": true, "preview": preview})
            } else {
                result
            }
        })
        .collect();
    (sources, truncated, result_count)
}

fn response_error_detail(body: &[u8]) -> String {
    let body = if body.len() > 2_048 {
        &body[..2_048]
    } else {
        body
    };
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        if let Some(message) = value
            .get("error")
            .and_then(Value::as_object)
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
        {
            return message.to_owned();
        }
        if let Some(message) = value.get("message").and_then(Value::as_str) {
            return message.to_owned();
        }
        return value.to_string();
    }
    String::from_utf8_lossy(body).trim().to_owned()
}

fn error_result(code: &str, message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "error": {"code": code, "message": message.into()},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> WebSearchConfig {
        WebSearchConfig::from_responses_endpoint(
            "https://chatgpt.com/backend-api/codex/responses",
            "gpt-test",
            "session-test",
        )
        .unwrap()
    }

    #[test]
    fn search_request_uses_a_standalone_search_command() {
        let cfg = config();
        assert_eq!(
            cfg.endpoint,
            "https://chatgpt.com/backend-api/codex/alpha/search"
        );
        let parsed = parse_input(&json!({
            "query": "OpenAI news",
            "domains": ["openai.com"],
            "recency": 7
        }))
        .unwrap();
        assert_eq!(
            request_body(&cfg, &parsed),
            json!({
                "id": "session-test",
                "model": "gpt-test",
                "input": "OpenAI news",
                "commands": {"search_query": [{
                    "q": "OpenAI news",
                    "domains": ["openai.com"],
                    "recency": 7,
                }]},
                "settings": {"allowed_callers": ["direct"]},
                "max_output_tokens": 4096,
            })
        );
    }

    #[test]
    fn source_records_keep_their_shape_until_the_bound() {
        let (sources, truncated, count) = bounded_sources(
            Some(vec![
                json!({"ref_id": "turn0search0", "url": "https://example.com"}),
            ]),
            10,
        );
        assert_eq!(count, 1);
        assert!(!truncated);
        assert_eq!(
            sources,
            vec![json!({"ref_id": "turn0search0", "url": "https://example.com"})]
        );
    }
}
