//! ChatGPT / Codex integration (`codex-responses` via browser OAuth / `~/.codex/auth.json`).

use std::io::Write;

use serde_json::Value;

use super::{
    ModelFetchError, ModelProvider, ProfileDraft, ProviderAuthKind, ProviderCredentials,
    ProviderDetection, RemoteModel, discovery_client,
};
use crate::project::model::{
    DEFAULT_CODEX_URL, ModelApi, codex_auth, codex_auth_file_present, codex_headers,
};

const CODEX_MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models?client_version=0.1.0";
const DEFAULT_CODEX_MODEL: &str = "gpt-5.3-codex";

pub(super) struct CodexProvider;

#[async_trait::async_trait(?Send)]
impl ModelProvider for CodexProvider {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn label(&self) -> &'static str {
        "ChatGPT / Codex"
    }

    fn summary(&self) -> &'static str {
        "Browser login (ChatGPT Plus / Pro / Team)"
    }

    fn api(&self) -> ModelApi {
        ModelApi::CodexResponses
    }

    fn fallback_model(&self) -> Option<&'static str> {
        Some(DEFAULT_CODEX_MODEL)
    }

    fn auth_kind(&self) -> ProviderAuthKind {
        ProviderAuthKind::BrowserOAuth {
            logged_in: codex_auth_file_present(),
            store_label: login_label(),
        }
    }

    async fn detect(&self) -> ProviderDetection {
        if codex_auth_file_present() {
            ProviderDetection {
                badge: Some(format!("ChatGPT in {}", login_label())),
                ..ProviderDetection::default()
            }
        } else {
            ProviderDetection::default()
        }
    }

    async fn login(&self, output: &mut (dyn Write + Send)) -> Result<(), String> {
        let path = codex_auth::login_via_browser(output)
            .await
            .map_err(|error| error.to_string())?;
        let _ = writeln!(output, "Saved ChatGPT / Codex login to {}", path.display());
        Ok(())
    }

    async fn fetch_models(
        &self,
        _creds: &ProviderCredentials,
    ) -> Result<Vec<RemoteModel>, ModelFetchError> {
        let headers = codex_headers("ansi-init").map_err(ModelFetchError::Unauthorized)?;
        let client = discovery_client()?;
        let mut request = client
            .get(CODEX_MODELS_URL)
            .header("Accept", "application/json");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|error| {
            ModelFetchError::Unavailable(format!("cannot reach Codex models endpoint: {error}"))
        })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| ModelFetchError::Unavailable(error.to_string()))?;
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ModelFetchError::Unauthorized(format!(
                "ChatGPT / Codex login was rejected (HTTP {})",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(ModelFetchError::Unavailable(format!(
                "Codex models endpoint returned HTTP {}",
                status.as_u16()
            )));
        }
        let document: Value = serde_json::from_str(&body).map_err(|error| {
            ModelFetchError::Unavailable(format!("invalid Codex models JSON: {error}"))
        })?;
        Ok(parse_codex_models(&document))
    }

    fn build_profile(
        &self,
        _creds: &ProviderCredentials,
        model: String,
        profile_name: String,
        default: bool,
    ) -> ProfileDraft {
        ProfileDraft {
            name: profile_name,
            model,
            api: ModelApi::CodexResponses,
            url: None,
            api_key: None,
            api_key_env: None,
            default,
        }
    }

    fn auto_detect_profile(&self) -> Option<ProfileDraft> {
        if !codex_auth_file_present() {
            return None;
        }
        Some(ProfileDraft {
            name: "codex".to_owned(),
            model: DEFAULT_CODEX_MODEL.to_owned(),
            api: ModelApi::CodexResponses,
            url: Some(DEFAULT_CODEX_URL.to_owned()),
            api_key: None,
            api_key_env: None,
            default: true,
        })
    }

    fn auto_detect_priority(&self) -> u8 {
        50
    }
}

pub(crate) fn parse_codex_models(document: &Value) -> Vec<RemoteModel> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let items = document
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| document.get("data").and_then(Value::as_array));
    let Some(items) = items else {
        return out;
    };
    for item in items {
        let Some(id) = item
            .get("slug")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_owned()) {
            continue;
        }
        let display_name = item
            .get("display_name")
            .or_else(|| item.get("title"))
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty() && *name != id)
            .map(str::to_owned);
        out.push(RemoteModel {
            id: id.to_owned(),
            display_name,
        });
    }
    out
}

pub(crate) fn login_label() -> &'static str {
    if std::env::var_os("CODEX_HOME").is_some() {
        "$CODEX_HOME/auth.json"
    } else {
        "~/.codex/auth.json"
    }
}
