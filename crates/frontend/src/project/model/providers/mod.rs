//! Isolated, dynamically discovered model provider integrations.
//!
//! Each provider owns its endpoint defaults, authentication mode, environment
//! detection, live `/models` discovery (ordered newest to oldest), and profile
//! construction. The CLI owns the menu order and uses
//! [`ModelProvider`] for detection, catalog access and profile creation.

mod anthropic;
mod codex;
pub(super) use codex::login_label;
mod gemini;
mod openai;
mod openai_compat;
pub use openai_compat::is_loopback_url;

use std::cmp::Reverse;
use std::env;
use std::fmt;
use std::io::Write;
use std::time::Duration;

use serde_json::Value;

use super::{ModelApi, ModelProfile};

/// Timeout used for live `/models` catalog discovery during interactive setup.
pub const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(6);

/// How a provider authenticates during setup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProviderAuthKind {
    /// Browser OAuth flow backed by a local credential store.
    BrowserOAuth {
        /// Whether a valid credential file already exists on disk.
        logged_in: bool,
        /// Human-readable description of the credential location.
        store_label: &'static str,
    },
    /// API key via environment variable or masked inline entry.
    ApiKey {
        /// Conventional environment variable name, if this provider has one.
        default_env: Option<&'static str>,
        /// Whether an API key is required (false for local unauthenticated servers).
        required: bool,
        /// Optional URL where the user can create or manage API keys.
        keys_url: Option<&'static str>,
    },
}

/// One pre-detected endpoint suggestion for an endpoint-driven provider.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DetectedEndpoint {
    /// Human-readable label shown in the picker.
    pub label: String,
    /// Normalized completion endpoint URL.
    pub url: String,
    /// Suggested profile name slug (e.g. `"openrouter"`, `"ollama"`).
    pub profile_name: String,
    /// Environment variable name if a matching API key was detected.
    pub detected_env: Option<String>,
}

/// Fast local/environment discovery summary produced before prompting the user.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProviderDetection {
    /// Short badge displayed beside the provider in the selector.
    pub badge: Option<String>,
    /// Pre-detected environment variable name when present and non-empty.
    pub detected_env: Option<String>,
    /// Pre-detected endpoints (used by endpoint-driven providers).
    pub endpoints: Vec<DetectedEndpoint>,
}

/// One model advertised by a provider's live catalog, ordered newest to oldest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteModel {
    /// Exact model identifier sent in API requests.
    pub id: String,
    /// Optional human-readable display name.
    pub display_name: Option<String>,
}

/// Credentials collected generically by setup for one provider.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProviderCredentials {
    /// Custom endpoint URL for endpoint-driven providers.
    pub url: Option<String>,
    /// Environment variable holding the API key (`api_key_env`).
    pub api_key_env: Option<String>,
    /// Inline API key (`api_key`, only ever persisted to `~/.ansi/models.toml`).
    pub api_key: Option<String>,
}

/// Concrete profile ready to live-verify and persist to `~/.ansi/models.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileDraft {
    /// Profile name used with `--model` or `/model`.
    pub name: String,
    /// Model identifier sent to the provider.
    pub model: String,
    /// ANSI wire protocol (`codex-responses`, `anthropic-messages`, `chat-completions`).
    pub api: ModelApi,
    /// Optional endpoint URL (omitted when the protocol default applies).
    pub url: Option<String>,
    /// Optional inline API key.
    pub api_key: Option<String>,
    /// Optional environment variable holding the API key.
    pub api_key_env: Option<String>,
    /// Whether this profile should become `default = true`.
    pub default: bool,
}

impl ProfileDraft {
    /// Resolve the same destination used for verification without loading secrets.
    pub fn destination(&self) -> Result<String, String> {
        super::selection_from_profile(&self.to_model_profile()).map(|selection| selection.url)
    }

    pub(super) fn to_model_profile(&self) -> ModelProfile {
        ModelProfile {
            name: Some(self.name.clone()),
            model: Some(self.model.clone()),
            url: self.url.clone(),
            thinking: None,
            api: Some(self.api.as_str().to_owned()),
            api_key: self.api_key.clone(),
            api_key_env: self.api_key_env.clone(),
            headers: std::collections::BTreeMap::new(),
            default: self.default,
        }
    }
}

/// Why live model catalog discovery failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ModelFetchError {
    /// Credentials were rejected (`401` / `403`) so the user should re-authenticate.
    Unauthorized(String),
    /// Endpoint was unreachable, timed out, or does not expose a compatible `/models` route.
    Unavailable(String),
}

impl fmt::Display for ModelFetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized(message) | Self::Unavailable(message) => {
                formatter.write_str(message)
            }
        }
    }
}

/// Self-contained integration for one model provider.
#[async_trait::async_trait(?Send)]
pub trait ModelProvider: Send + Sync {
    /// Stable CLI identifier (used for `--provider <ID>` and lookup).
    fn id(&self) -> &'static str;

    /// Display name shown in interactive selectors.
    fn label(&self) -> &'static str;

    /// Brief description shown alongside [`Self::label`].
    fn summary(&self) -> &'static str;

    /// Underlying ANSI wire protocol (`codex-responses`, `anthropic-messages`, `chat-completions`).
    fn api(&self) -> ModelApi;

    /// Reports whether setup must collect an endpoint URL before authentication.
    fn needs_endpoint(&self) -> bool {
        false
    }

    /// Normalizes a user-supplied base or full endpoint URL.
    fn normalize_url(&self, raw: &str) -> Result<String, String> {
        Ok(raw.trim().to_owned())
    }

    /// Returns the default profile name slug, optionally derived from a custom URL.
    fn default_profile_name(&self, _url: Option<&str>) -> String {
        self.id().to_owned()
    }

    /// Returns a conventional API-key environment variable for a specific
    /// endpoint URL when the provider itself does not have a single fixed env var.
    fn default_env_for_url(&self, _url: Option<&str>) -> Option<&'static str> {
        None
    }

    /// Fallback model identifier when live discovery is unavailable or skipped.
    fn fallback_model(&self) -> Option<&'static str>;

    /// Describes how this provider authenticates.
    fn auth_kind(&self) -> ProviderAuthKind;

    /// Runs fast offline/localhost detection for setup badges and endpoint hints.
    async fn detect(&self) -> ProviderDetection;

    /// Runs interactive login when [`Self::auth_kind`] is [`ProviderAuthKind::BrowserOAuth`].
    async fn login(&self, output: &mut (dyn Write + Send)) -> Result<(), String> {
        let _ = output;
        Ok(())
    }

    /// Queries the provider's live `/models` endpoint, sorted newest to oldest.
    async fn fetch_models(
        &self,
        creds: &ProviderCredentials,
    ) -> Result<Vec<RemoteModel>, ModelFetchError>;

    /// Builds a [`ProfileDraft`] from collected credentials and user selections.
    fn build_profile(
        &self,
        creds: &ProviderCredentials,
        model: String,
        profile_name: String,
        default: bool,
    ) -> ProfileDraft;

    /// Returns a zero-config default [`ProfileDraft`] when this provider's
    /// credentials are already present in the environment.
    fn auto_detect_profile(&self) -> Option<ProfileDraft> {
        None
    }

    /// Priority when auto-detecting an implicit default model (lower wins).
    fn auto_detect_priority(&self) -> u8 {
        100
    }
}

/// Returns all available model provider integrations in registry order.
#[must_use]
pub fn all() -> Vec<Box<dyn ModelProvider>> {
    vec![
        Box::new(codex::CodexProvider),
        Box::new(anthropic::AnthropicProvider),
        Box::new(openai::OpenAiProvider),
        Box::new(gemini::GeminiProvider),
        Box::new(openai_compat::OpenAiCompatProvider),
    ]
}

/// Looks up one provider integration by CLI identifier (case-insensitive).
#[must_use]
pub fn by_id(id: &str) -> Option<Box<dyn ModelProvider>> {
    let needle = id.trim();
    all()
        .into_iter()
        .find(|provider| provider.id().eq_ignore_ascii_case(needle))
}

/// Auto-detects a fallback default profile across all registered providers in
/// deterministic priority order when neither `ansi.toml` nor `~/.ansi/models.toml`
/// defines one.
pub(super) fn auto_detect_default() -> Option<ModelProfile> {
    let mut providers = all();
    providers.sort_by_key(|provider| provider.auto_detect_priority());
    for provider in providers {
        if let Some(draft) = provider.auto_detect_profile() {
            return Some(draft.to_model_profile());
        }
    }
    None
}

/// Resolves the raw secret string for live discovery from inline key or env var.
pub fn resolve_secret(creds: &ProviderCredentials) -> Result<Option<String>, ModelFetchError> {
    if let Some(key) = creds.api_key.as_deref().filter(|k| !k.trim().is_empty()) {
        return Ok(Some(key.trim().to_owned()));
    }
    if let Some(var) = creds
        .api_key_env
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    {
        return match env::var(var) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
            Ok(_) => Err(ModelFetchError::Unauthorized(format!(
                "environment variable {var} is set but empty"
            ))),
            Err(_) => Err(ModelFetchError::Unauthorized(format!(
                "environment variable {var} is not set"
            ))),
        };
    }
    Ok(None)
}

pub fn env_var_present(name: &str) -> bool {
    env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

pub fn discovery_client() -> Result<reqwest::Client, ModelFetchError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(MODEL_DISCOVERY_TIMEOUT)
        .timeout(MODEL_DISCOVERY_TIMEOUT)
        .build()
        .map_err(|error| ModelFetchError::Unavailable(error.to_string()))
}

/// Parses an OpenAI-style `{ "data": [{ "id", "name"|"display_name", "created"|"created_at" }] }`
/// payload, sorting newest to oldest when timestamps are present while preserving
/// server order otherwise.
pub fn parse_openai_model_list(
    document: &Value,
    filter: impl Fn(&str) -> bool,
    strip_models_prefix: bool,
) -> Vec<RemoteModel> {
    let Some(items) = document.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut entries: Vec<(usize, Option<i64>, Option<String>, RemoteModel)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(raw_id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let id = if strip_models_prefix {
            raw_id.strip_prefix("models/").unwrap_or(raw_id)
        } else {
            raw_id
        };
        if id.trim().is_empty() || !filter(id) {
            continue;
        }
        let display_name = item
            .get("display_name")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty() && *name != id)
            .map(str::to_owned);
        let created_epoch = item.get("created").and_then(Value::as_i64);
        let created_at = item
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_owned);
        entries.push((
            index,
            created_epoch,
            created_at,
            RemoteModel {
                id: id.to_owned(),
                display_name,
            },
        ));
    }

    let has_epoch = entries.iter().any(|(_, epoch, _, _)| epoch.is_some());
    let has_iso = entries.iter().any(|(_, _, iso, _)| iso.is_some());
    if has_iso {
        entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    } else if has_epoch {
        entries.sort_by_key(|(index, epoch, _, _)| (Reverse(epoch.unwrap_or(i64::MIN)), *index));
    }

    let mut seen = std::collections::BTreeSet::new();
    entries
        .into_iter()
        .filter_map(|(_, _, _, model)| {
            if seen.insert(model.id.clone()) {
                Some(model)
            } else {
                None
            }
        })
        .collect()
}

pub async fn fetch_bearer_models(
    models_url: &str,
    secret: Option<&str>,
    filter: impl Fn(&str) -> bool,
    strip_models_prefix: bool,
) -> Result<Vec<RemoteModel>, ModelFetchError> {
    let client = discovery_client()?;
    let mut request = client.get(models_url).header("Accept", "application/json");
    if let Some(token) = secret {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(|error| {
        ModelFetchError::Unavailable(format!("cannot reach {models_url}: {error}"))
    })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| ModelFetchError::Unavailable(error.to_string()))?;
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(ModelFetchError::Unauthorized(format!(
            "authentication rejected by {models_url} (HTTP {})",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(ModelFetchError::Unavailable(format!(
            "{models_url} returned HTTP {}",
            status.as_u16()
        )));
    }
    let document: Value = serde_json::from_str(&body).map_err(|error| {
        ModelFetchError::Unavailable(format!("invalid JSON from {models_url}: {error}"))
    })?;
    let mut models = parse_openai_model_list(&document, filter, strip_models_prefix);
    // Custom catalogs are untrusted terminal input. Avoid printing or saving
    // credentials reflected by a server in a model id or display name.
    let safe = |text: &str| {
        !text.chars().any(char::is_control)
            && !secret.is_some_and(|key| !key.is_empty() && text.contains(key))
    };
    models.retain(|model| safe(&model.id) && model.display_name.as_deref().is_none_or(safe));
    Ok(models)
}
