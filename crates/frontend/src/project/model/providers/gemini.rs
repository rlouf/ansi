//! Google Gemini API integration via Google's OpenAI-compatible endpoint.

use super::{
    ModelFetchError, ModelProvider, ProfileDraft, ProviderAuthKind, ProviderCredentials,
    ProviderDetection, RemoteModel, env_var_present, fetch_bearer_models, resolve_secret,
};
use crate::project::model::{DEFAULT_GEMINI_URL, GEMINI_API_KEY_ENV, ModelApi};

const GEMINI_MODELS_URL: &str = "https://generativelanguage.googleapis.com/v1beta/openai/models";
const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-pro";

pub(super) struct GeminiProvider;

#[async_trait::async_trait(?Send)]
impl ModelProvider for GeminiProvider {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn label(&self) -> &'static str {
        "Google Gemini"
    }

    fn summary(&self) -> &'static str {
        "Gemini API via API key"
    }

    fn api(&self) -> ModelApi {
        ModelApi::ChatCompletions
    }

    fn fallback_model(&self) -> Option<&'static str> {
        Some(DEFAULT_GEMINI_MODEL)
    }

    fn auth_kind(&self) -> ProviderAuthKind {
        ProviderAuthKind::ApiKey {
            default_env: Some(GEMINI_API_KEY_ENV),
            required: true,
            keys_url: Some("https://aistudio.google.com/apikey"),
        }
    }

    async fn detect(&self) -> ProviderDetection {
        if env_var_present(GEMINI_API_KEY_ENV) {
            ProviderDetection {
                badge: Some(format!("detected: ${GEMINI_API_KEY_ENV}")),
                detected_env: Some(GEMINI_API_KEY_ENV.to_owned()),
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
                "Gemini API key is required".to_owned(),
            ));
        };
        let mut models =
            fetch_bearer_models(GEMINI_MODELS_URL, Some(&secret), is_gemini_chat_model, true)
                .await?;
        // Google's OpenAI-compatible /models endpoint does not include `created`
        // timestamps and lists older releases first; sort descending by version
        // prefix so newer Gemini generations appear at the top.
        models.sort_by_key(|model| std::cmp::Reverse(gemini_recency_key(&model.id)));
        Ok(models)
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
            url: Some(DEFAULT_GEMINI_URL.to_owned()),
            api_key: creds.api_key.clone(),
            api_key_env: creds.api_key_env.clone(),
            default,
        }
    }

    fn auto_detect_profile(&self) -> Option<ProfileDraft> {
        if !env_var_present(GEMINI_API_KEY_ENV) {
            return None;
        }
        Some(ProfileDraft {
            name: "gemini".to_owned(),
            model: DEFAULT_GEMINI_MODEL.to_owned(),
            api: ModelApi::ChatCompletions,
            url: Some(DEFAULT_GEMINI_URL.to_owned()),
            api_key: None,
            api_key_env: Some(GEMINI_API_KEY_ENV.to_owned()),
            default: true,
        })
    }

    fn auto_detect_priority(&self) -> u8 {
        30
    }
}

pub(crate) fn is_gemini_chat_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    if !lower.starts_with("gemini-") {
        return false;
    }
    const EXCLUDED: &[&str] = &[
        "embedding",
        "imagen",
        "veo",
        "aqa",
        "tts",
        "audio",
        "robotics",
        "image-generation",
    ];
    !EXCLUDED.iter().any(|token| lower.contains(token))
}

fn gemini_recency_key(id: &str) -> (u32, u32, String) {
    let rest = id.strip_prefix("gemini-").unwrap_or(id);
    let version_part = rest.split('-').next().unwrap_or("");
    let mut nums = version_part.split('.');
    let major = nums.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let minor = nums.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (major, minor, id.to_owned())
}
