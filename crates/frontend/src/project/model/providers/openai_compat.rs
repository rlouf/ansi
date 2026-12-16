//! Generic OpenAI-compatible integration covering OpenRouter, local servers
//! (Ollama, LM Studio, llama.cpp, vLLM), and custom endpoints.

use std::time::Duration;

use super::{
    DetectedEndpoint, ModelFetchError, ModelProvider, ProfileDraft, ProviderAuthKind,
    ProviderCredentials, ProviderDetection, RemoteModel, env_var_present, fetch_bearer_models,
    resolve_secret,
};
use crate::project::model::{DEFAULT_OPENROUTER_URL, ModelApi, OPENROUTER_API_KEY_ENV};

const DEFAULT_OPENROUTER_MODEL: &str = "anthropic/claude-sonnet-4.5";
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(200);

const LOCAL_CANDIDATES: &[(&str, &str, &str, u16)] = &[
    (
        "Ollama",
        "ollama",
        "http://127.0.0.1:11434/v1/chat/completions",
        11434,
    ),
    (
        "LM Studio",
        "lmstudio",
        "http://127.0.0.1:1234/v1/chat/completions",
        1234,
    ),
    (
        "Local server",
        "local",
        "http://127.0.0.1:8080/v1/chat/completions",
        8080,
    ),
];

pub(super) struct OpenAiCompatProvider;

#[async_trait::async_trait(?Send)]
impl ModelProvider for OpenAiCompatProvider {
    fn id(&self) -> &'static str {
        "openai-compatible"
    }

    fn label(&self) -> &'static str {
        "OpenAI-compatible"
    }

    fn summary(&self) -> &'static str {
        "OpenRouter, Ollama, LM Studio, vLLM, custom URL"
    }

    fn api(&self) -> ModelApi {
        ModelApi::ChatCompletions
    }

    fn needs_endpoint(&self) -> bool {
        true
    }

    fn normalize_url(&self, raw: &str) -> Result<String, String> {
        normalize_compat_url(raw)
    }

    fn default_profile_name(&self, url: Option<&str>) -> String {
        url.and_then(profile_slug_from_url)
            .unwrap_or_else(|| "local".to_owned())
    }

    fn default_env_for_url(&self, url: Option<&str>) -> Option<&'static str> {
        let host = url
            .and_then(|raw| reqwest::Url::parse(raw).ok())
            .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))?;
        if host == "openrouter.ai" || host.ends_with(".openrouter.ai") {
            Some(OPENROUTER_API_KEY_ENV)
        } else {
            None
        }
    }

    fn fallback_model(&self) -> Option<&'static str> {
        None
    }

    fn auth_kind(&self) -> ProviderAuthKind {
        ProviderAuthKind::ApiKey {
            default_env: None,
            required: false,
            keys_url: None,
        }
    }

    async fn detect(&self) -> ProviderDetection {
        let mut endpoints = Vec::new();
        let mut badge_parts = Vec::new();

        if env_var_present(OPENROUTER_API_KEY_ENV) {
            badge_parts.push(format!("${OPENROUTER_API_KEY_ENV}"));
            endpoints.push(DetectedEndpoint {
                label: format!("OpenRouter (${OPENROUTER_API_KEY_ENV})"),
                url: DEFAULT_OPENROUTER_URL.to_owned(),
                profile_name: "openrouter".to_owned(),
                detected_env: Some(OPENROUTER_API_KEY_ENV.to_owned()),
            });
        }

        let probe = |port: u16| async move {
            let addr = format!("127.0.0.1:{port}");
            tokio::time::timeout(LOCAL_PROBE_TIMEOUT, tokio::net::TcpStream::connect(&addr))
                .await
                .is_ok_and(|res| res.is_ok())
        };
        let (p0, p1, p2) = tokio::join!(
            probe(LOCAL_CANDIDATES[0].3),
            probe(LOCAL_CANDIDATES[1].3),
            probe(LOCAL_CANDIDATES[2].3),
        );
        for (&(name, slug, url, port), reachable) in LOCAL_CANDIDATES.iter().zip([p0, p1, p2]) {
            if reachable {
                badge_parts.push(format!("{name} :{port}"));
                endpoints.push(DetectedEndpoint {
                    label: format!("{name} (http://127.0.0.1:{port})"),
                    url: url.to_owned(),
                    profile_name: slug.to_owned(),
                    detected_env: None,
                });
            }
        }

        let badge = if badge_parts.is_empty() {
            None
        } else {
            Some(format!("detected: {}", badge_parts.join(", ")))
        };

        ProviderDetection {
            badge,
            detected_env: None,
            endpoints,
        }
    }

    async fn fetch_models(
        &self,
        creds: &ProviderCredentials,
    ) -> Result<Vec<RemoteModel>, ModelFetchError> {
        let Some(url) = creds.url.as_deref() else {
            return Err(ModelFetchError::Unavailable(
                "endpoint URL is required for OpenAI-compatible provider".to_owned(),
            ));
        };
        let models_url = models_url_from_chat_url(url);
        let secret = resolve_secret(creds)?;
        fetch_bearer_models(&models_url, secret.as_deref(), |_| true, false).await
    }

    fn build_profile(
        &self,
        creds: &ProviderCredentials,
        model: String,
        profile_name: String,
        default: bool,
    ) -> ProfileDraft {
        ProfileDraft {
            name: profile_name,
            model,
            api: ModelApi::ChatCompletions,
            url: creds.url.clone(),
            api_key: creds.api_key.clone(),
            api_key_env: creds.api_key_env.clone(),
            default,
        }
    }

    fn auto_detect_profile(&self) -> Option<ProfileDraft> {
        if !env_var_present(OPENROUTER_API_KEY_ENV) {
            return None;
        }
        Some(ProfileDraft {
            name: "openrouter".to_owned(),
            model: DEFAULT_OPENROUTER_MODEL.to_owned(),
            api: ModelApi::ChatCompletions,
            url: Some(DEFAULT_OPENROUTER_URL.to_owned()),
            api_key: None,
            api_key_env: Some(OPENROUTER_API_KEY_ENV.to_owned()),
            default: true,
        })
    }

    fn auto_detect_priority(&self) -> u8 {
        40
    }
}

/// Check a destination before the wizard offers any credentials. Scripted
/// profiles can still point at an unauthenticated server on a private network.
pub fn setup_endpoint(raw: &str) -> Result<String, &'static str> {
    let message =
        "Use an HTTPS URL without credentials, query or fragment. HTTP works on localhost.";
    let url = reqwest::Url::parse(raw).map_err(|_| message)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
        || raw.contains(['@', '\\'])
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback(&url)))
    {
        return Err(message);
    }
    normalize_compat_url(url.as_str()).map_err(|_| message)
}

fn loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Normalizes a user-supplied base URL into a chat-completions endpoint URL.
pub(crate) fn normalize_compat_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("endpoint URL must not be empty".to_owned());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|error| format!("invalid URL {trimmed:?}: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "endpoint URL must start with http:// or https:// (got {trimmed:?})"
        ));
    }
    let path = parsed.path().trim_end_matches('/');
    if path.ends_with("/chat/completions") {
        return Ok(trimmed.to_owned());
    }
    if path.is_empty() {
        return Ok(format!("{trimmed}/v1/chat/completions"));
    }
    Ok(format!("{trimmed}/chat/completions"))
}

/// Derives the `/models` catalog URL from a `/chat/completions` URL.
pub(crate) fn models_url_from_chat_url(chat_url: &str) -> String {
    let trimmed = chat_url.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/chat/completions") {
        format!("{prefix}/models")
    } else if trimmed.ends_with("/models") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/models")
    }
}

fn profile_slug_from_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    if loopback(&parsed) {
        return Some(match parsed.port() {
            Some(11434) => "ollama".to_owned(),
            Some(1234) => "lmstudio".to_owned(),
            _ => "local".to_owned(),
        });
    }
    let stripped = host
        .strip_prefix("api.")
        .or_else(|| host.strip_prefix("www."))
        .unwrap_or(host);
    let first = stripped.split('.').next()?;
    let slug: String = first
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if slug.is_empty() { None } else { Some(slug) }
}
