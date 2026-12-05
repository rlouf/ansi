//! OpenAI platform API integration (`chat-completions` via `OPENAI_API_KEY`).

use super::{
    ModelFetchError, ModelProvider, ProfileDraft, ProviderAuthKind, ProviderCredentials,
    ProviderDetection, RemoteModel, env_var_present, fetch_bearer_models, resolve_secret,
};
use crate::project::model::{DEFAULT_OPENAI_URL, ModelApi, OPENAI_API_KEY_ENV};

const OPENAI_MODELS_URL: &str = "https://api.openai.com/v1/models";
const DEFAULT_OPENAI_MODEL: &str = "gpt-4.1";

pub(super) struct OpenAiProvider;

#[async_trait::async_trait(?Send)]
impl ModelProvider for OpenAiProvider {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn label(&self) -> &'static str {
        "OpenAI"
    }

    fn summary(&self) -> &'static str {
        "OpenAI API via API key"
    }

    fn api(&self) -> ModelApi {
        ModelApi::ChatCompletions
    }

    fn fallback_model(&self) -> Option<&'static str> {
        Some(DEFAULT_OPENAI_MODEL)
    }

    fn auth_kind(&self) -> ProviderAuthKind {
        ProviderAuthKind::ApiKey {
            default_env: Some(OPENAI_API_KEY_ENV),
            required: true,
            keys_url: Some("https://platform.openai.com/api-keys"),
        }
    }

    async fn detect(&self) -> ProviderDetection {
        if env_var_present(OPENAI_API_KEY_ENV) {
            ProviderDetection {
                badge: Some(format!("detected: ${OPENAI_API_KEY_ENV}")),
                detected_env: Some(OPENAI_API_KEY_ENV.to_owned()),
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
                "OpenAI API key is required".to_owned(),
            ));
        };
        fetch_bearer_models(
            OPENAI_MODELS_URL,
            Some(&secret),
            is_openai_chat_model,
            false,
        )
        .await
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
            url: Some(DEFAULT_OPENAI_URL.to_owned()),
            api_key: creds.api_key.clone(),
            api_key_env: creds.api_key_env.clone(),
            default,
        }
    }

    fn auto_detect_profile(&self) -> Option<ProfileDraft> {
        if !env_var_present(OPENAI_API_KEY_ENV) {
            return None;
        }
        Some(ProfileDraft {
            name: "openai".to_owned(),
            model: DEFAULT_OPENAI_MODEL.to_owned(),
            api: ModelApi::ChatCompletions,
            url: Some(DEFAULT_OPENAI_URL.to_owned()),
            api_key: None,
            api_key_env: Some(OPENAI_API_KEY_ENV.to_owned()),
            default: true,
        })
    }

    fn auto_detect_priority(&self) -> u8 {
        20
    }
}

pub(crate) fn is_openai_chat_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    const EXCLUDED: &[&str] = &[
        "embedding",
        "whisper",
        "tts-",
        "dall-e",
        "moderation",
        "sora",
        "realtime",
        "transcribe",
        "image-",
        "babbage",
        "davinci",
        "audio",
        "search-preview",
    ];
    !EXCLUDED.iter().any(|token| lower.contains(token))
}
