//! Anthropic Claude integration (`anthropic-messages` via Console API key).

use serde_json::Value;

use super::{
    ModelFetchError, ModelProvider, ProfileDraft, ProviderAuthKind, ProviderCredentials,
    ProviderDetection, RemoteModel, discovery_client, env_var_present, parse_openai_model_list,
    resolve_secret,
};
use crate::project::model::{
    ANTHROPIC_API_KEY_ENV, DEFAULT_ANTHROPIC_URL, DEFAULT_ANTHROPIC_VERSION, ModelApi,
};

const ANTHROPIC_MODELS_URL: &str = "https://api.anthropic.com/v1/models?limit=100";
const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-6";

pub(super) struct AnthropicProvider;

#[async_trait::async_trait(?Send)]
impl ModelProvider for AnthropicProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn label(&self) -> &'static str {
        "Anthropic"
    }

    fn summary(&self) -> &'static str {
        "Claude models via API key"
    }

    fn api(&self) -> ModelApi {
        ModelApi::AnthropicMessages
    }

    fn default_profile_name(&self, _url: Option<&str>) -> String {
        "claude".to_owned()
    }

    fn fallback_model(&self) -> Option<&'static str> {
        Some(DEFAULT_ANTHROPIC_MODEL)
    }

    fn auth_kind(&self) -> ProviderAuthKind {
        ProviderAuthKind::ApiKey {
            default_env: Some(ANTHROPIC_API_KEY_ENV),
            required: true,
            keys_url: Some("https://console.anthropic.com/settings/keys"),
        }
    }

    async fn detect(&self) -> ProviderDetection {
        if env_var_present(ANTHROPIC_API_KEY_ENV) {
            ProviderDetection {
                badge: Some(format!("detected: ${ANTHROPIC_API_KEY_ENV}")),
                detected_env: Some(ANTHROPIC_API_KEY_ENV.to_owned()),
                endpoints: Vec::new(),
            }
        } else {
            ProviderDetection::default()
        }
    }

    async fn fetch_models(
        &self,
        creds: &ProviderCredentials,
    ) -> Result<Vec<RemoteModel>, ModelFetchError> {
        let Some(secret) = resolve_secret(creds)? else {
            return Err(ModelFetchError::Unauthorized(
                "Anthropic API key is required".to_owned(),
            ));
        };
        let client = discovery_client()?;
        let response = client
            .get(ANTHROPIC_MODELS_URL)
            .header("x-api-key", secret)
            .header("anthropic-version", DEFAULT_ANTHROPIC_VERSION)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| {
                ModelFetchError::Unavailable(format!("cannot reach Anthropic models API: {error}"))
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| ModelFetchError::Unavailable(error.to_string()))?;
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ModelFetchError::Unauthorized(format!(
                "Anthropic API key rejected (HTTP {})",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(ModelFetchError::Unavailable(format!(
                "Anthropic models API returned HTTP {}",
                status.as_u16()
            )));
        }
        let document: Value = serde_json::from_str(&body).map_err(|error| {
            ModelFetchError::Unavailable(format!("invalid Anthropic models JSON: {error}"))
        })?;
        Ok(parse_openai_model_list(&document, |_| true, false))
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
            api: ModelApi::AnthropicMessages,
            url: None,
            api_key: creds.api_key.clone(),
            api_key_env: creds.api_key_env.clone(),
            default,
        }
    }

    fn auto_detect_profile(&self) -> Option<ProfileDraft> {
        if !env_var_present(ANTHROPIC_API_KEY_ENV) {
            return None;
        }
        Some(ProfileDraft {
            name: "anthropic".to_owned(),
            model: DEFAULT_ANTHROPIC_MODEL.to_owned(),
            api: ModelApi::AnthropicMessages,
            url: Some(DEFAULT_ANTHROPIC_URL.to_owned()),
            api_key: None,
            api_key_env: Some(ANTHROPIC_API_KEY_ENV.to_owned()),
            default: true,
        })
    }

    fn auto_detect_priority(&self) -> u8 {
        10
    }
}
