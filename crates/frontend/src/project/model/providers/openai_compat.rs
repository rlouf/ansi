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

/// Normalizes a user-supplied base URL into a chat-completions endpoint URL.
pub(crate) fn normalize_compat_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("endpoint URL must not be empty".to_owned());
    }
    let mut parsed = reqwest::Url::parse(trimmed).map_err(|_| "Enter a valid endpoint URL.")?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || trimmed.contains(['@', '\\'])
        || trimmed.chars().any(char::is_control)
    {
        return Err("Remove credentials, query strings and fragments from the URL.".into());
    }
    if !(parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback(&parsed))) {
        return Err("Use HTTPS, or HTTP on localhost or a loopback address.".into());
    }
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        parsed.set_path("/v1/chat/completions");
    } else if !path.ends_with("/chat/completions") {
        parsed.set_path(&format!("{path}/chat/completions"));
    }
    Ok(parsed.into())
}

/// Whether a compatible endpoint is local and can be used without a key.
pub fn is_loopback_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| loopback(&url))
}

fn loopback(url: &reqwest::Url) -> bool {
    url.host_str() == Some("localhost")
        || url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        })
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
    if host == "127.0.0.1" || host == "localhost" || host == "::1" {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_chat_and_catalog_without_exposing_credentials() {
        for base in [
            "https://example.org/proxy",
            "http://[::1]:8000/v1",
            "http://127.0.0.2/v1",
            "http://localhost/v1",
        ] {
            let chat = format!("{base}/chat/completions");
            assert_eq!(normalize_compat_url(base).unwrap(), chat);
            assert_eq!(normalize_compat_url(&chat).unwrap(), chat);
            assert_eq!(models_url_from_chat_url(&chat), format!("{base}/models"));
        }
        for invalid in [
            "https://secret@example.org",
            "https://user:secret@example.org",
            "https://example.org/?secret",
            "https://example.org/#secret",
            "http://localhost.example.org",
            "http://192.168.1.1",
            "file:///secret",
        ] {
            assert!(
                !normalize_compat_url(invalid)
                    .unwrap_err()
                    .contains("secret")
            );
        }
    }
}
