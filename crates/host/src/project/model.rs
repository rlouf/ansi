//! Resolves the host-owned model selection for native agent runs.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ansi_agent::{
    AbortSignal, AgentObserver, HttpModelGateway, HttpModelGatewayConfig, ModelGateway,
    ModelHttpEndpoint, ModelInput, ModelRequest, ModelRetryPolicy, ModelTransportTimeouts,
    Observation,
};
use ansi_manifest::ModelSpec;
use serde::Serialize;
use serde_json::{Map, Value, json};

pub mod codex_auth;
mod config_store;
pub mod providers;
#[cfg(test)]
mod tests;

pub use config_store::{save_local_profile, save_profile};

pub(crate) const CODEX_API: &str = "codex-responses";
pub(crate) const CHAT_API: &str = "chat-completions";
pub(crate) const ANTHROPIC_API: &str = "anthropic-messages";
pub(crate) const DEFAULT_CODEX_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub(crate) const DEFAULT_ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
pub(crate) const DEFAULT_OPENAI_URL: &str = "https://api.openai.com/v1/chat/completions";
pub(crate) const DEFAULT_GEMINI_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";
pub(crate) const DEFAULT_OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const DEFAULT_CHAT_URL: &str = "http://127.0.0.1:8080/v1/chat/completions";
pub(crate) const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
pub(crate) const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub(crate) const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
pub(crate) const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";
pub(crate) const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";
const PROJECT_CONFIG_FILE: &str = "ansi.toml";
const VERIFY_FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);
const VERIFY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const VERIFY_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Carries one host-resolved model request selection.
#[derive(Clone, Eq, PartialEq)]
pub struct ModelSelection {
    /// Model identifier sent to the provider endpoint.
    pub name: String,
    /// Endpoint URL for model requests.
    pub url: String,
    /// Wire protocol name (`anthropic-messages`, `chat-completions`, `codex-responses`).
    pub api: String,
    /// Optional reasoning/thinking effort override.
    pub thinking: Option<String>,
    /// Resolved bearer token when configured.
    pub bearer_token: Option<String>,
    /// Additional HTTP headers sent with each request.
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for ModelSelection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelSelection")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("api", &self.api)
            .field("thinking", &self.thinking)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("headers", &RedactedHeaders(&self.headers))
            .finish()
    }
}

#[derive(Clone, Default, Eq, PartialEq)]
struct ModelProfile {
    name: Option<String>,
    model: Option<String>,
    url: Option<String>,
    thinking: Option<String>,
    api: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    headers: BTreeMap<String, String>,
    default: bool,
}

impl fmt::Debug for ModelProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModelProfile")
            .field("name", &self.name)
            .field("model", &self.model)
            .field("url", &self.url)
            .field("thinking", &self.thinking)
            .field("api", &self.api)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_env", &self.api_key_env)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("default", &self.default)
            .finish()
    }
}

struct RedactedHeaders<'a>(&'a BTreeMap<String, String>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = formatter.debug_map();
        for (name, value) in self.0 {
            if is_sensitive_header(name) {
                map.entry(name, &"[REDACTED]");
            } else {
                map.entry(name, value);
            }
        }
        map.finish()
    }
}

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("api-key")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProfileSource {
    Project,
    Local,
    AutoDetected,
}

impl ProfileSource {
    const fn label(self) -> &'static str {
        match self {
            Self::Project => "ansi.toml",
            Self::Local => "~/.ansi/models.toml",
            Self::AutoDetected => "auto-detected",
        }
    }
}

/// Offline credential readiness summary for one model profile.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ModelAuthStatus {
    /// Whether credentials required by the profile are present locally.
    pub ready: bool,
    /// Human-readable description of the credential source or requirement.
    pub detail: String,
}

/// Summary of one configured or auto-detected model profile for inspection and REPL display.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ModelProfileSummary {
    /// Profile name used with `--model` or `/model`.
    pub name: String,
    /// Underlying model identifier.
    pub model: String,
    /// Wire protocol name.
    pub api: String,
    /// Endpoint URL for model requests.
    pub url: String,
    /// Optional reasoning/thinking effort override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Whether this profile is the effective default selection.
    pub default: bool,
    /// Where the profile was loaded from (`ansi.toml`, `~/.ansi/models.toml`, or `auto-detected`).
    pub source: &'static str,
    /// Offline credential readiness for this profile.
    pub auth: ModelAuthStatus,
}

/// Result of diagnosing and live-probing one configured or auto-detected model profile.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ModelDoctorResult {
    /// Profile name used with `--model` or `/model`.
    pub name: String,
    /// Underlying model identifier.
    pub model: String,
    /// Wire protocol name.
    pub api: String,
    /// Endpoint URL probed.
    pub url: String,
    /// Optional reasoning/thinking effort override.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    /// Whether this profile is the effective default selection.
    pub default: bool,
    /// Where the profile was loaded from (`ansi.toml`, `~/.ansi/models.toml`, or `auto-detected`).
    pub source: &'static str,
    /// Whether credential resolution and the live endpoint probe succeeded.
    pub ok: bool,
    /// Round-trip duration in milliseconds when the live probe ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// Status detail (`ready` on success, or the credential/transport failure message).
    pub detail: String,
}

struct ListedProfile {
    name: String,
    profile: ModelProfile,
    selection: ModelSelection,
    default: bool,
    source: ProfileSource,
}

fn collect_profiles(project_root: &Path) -> Result<Vec<ListedProfile>, String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut has_default = false;
    let project_path = project_config_path(project_root);
    for profile in configured_profiles(&project_path)? {
        let sel = selection_from_profile(&profile)
            .map_err(|error| format!("{}: {error}", project_path.display()))?;
        let name = required_profile_field(profile.name.as_deref(), "name")
            .map_err(|error| format!("{}: {error}", project_path.display()))?
            .to_owned();
        if seen.insert(name.clone()) {
            let is_default = profile.default && !has_default;
            has_default |= is_default;
            out.push(ListedProfile {
                name,
                profile,
                selection: sel,
                default: is_default,
                source: ProfileSource::Project,
            });
        }
    }
    if let Ok(local_path) = model_config_path() {
        for profile in configured_profiles(&local_path)? {
            let sel = selection_from_profile(&profile)
                .map_err(|error| format!("{}: {error}", local_path.display()))?;
            let name = required_profile_field(profile.name.as_deref(), "name")
                .map_err(|error| format!("{}: {error}", local_path.display()))?
                .to_owned();
            if seen.insert(name.clone()) {
                let is_default = profile.default && !has_default;
                has_default |= is_default;
                out.push(ListedProfile {
                    name,
                    profile,
                    selection: sel,
                    default: is_default,
                    source: ProfileSource::Local,
                });
            }
        }
    }
    if !has_default
        && let Some(auto) = auto_detected_profile()
        && let Ok(sel) = selection_from_profile(&auto)
        && let Some(name) = auto.name.clone()
    {
        out.push(ListedProfile {
            name,
            profile: auto,
            selection: sel,
            default: true,
            source: ProfileSource::AutoDetected,
        });
    }
    Ok(out)
}

fn inspect_auth_status(
    profile: &ModelProfile,
    api: &str,
    env_present: impl Fn(&str) -> bool,
    codex_present: impl Fn() -> bool,
) -> ModelAuthStatus {
    match api {
        CODEX_API => {
            if codex_present() {
                ModelAuthStatus {
                    ready: true,
                    detail: "~/.codex/auth.json".to_owned(),
                }
            } else {
                ModelAuthStatus {
                    ready: false,
                    detail: "~/.codex/auth.json (run `codex login`)".to_owned(),
                }
            }
        }
        ANTHROPIC_API => {
            if let Some(var) = profile.api_key_env.as_deref() {
                ModelAuthStatus {
                    ready: env_present(var),
                    detail: format!("env {var}"),
                }
            } else if profile.api_key.is_some() {
                ModelAuthStatus {
                    ready: true,
                    detail: "inline api_key".to_owned(),
                }
            } else if has_header_ignore_ascii_case(&profile.headers, "x-api-key") {
                ModelAuthStatus {
                    ready: true,
                    detail: "header x-api-key".to_owned(),
                }
            } else {
                ModelAuthStatus {
                    ready: env_present(ANTHROPIC_API_KEY_ENV),
                    detail: format!("env {ANTHROPIC_API_KEY_ENV}"),
                }
            }
        }
        _ => {
            if let Some(var) = profile.api_key_env.as_deref() {
                ModelAuthStatus {
                    ready: env_present(var),
                    detail: format!("env {var}"),
                }
            } else if profile.api_key.is_some() {
                ModelAuthStatus {
                    ready: true,
                    detail: "inline api_key".to_owned(),
                }
            } else if has_header_ignore_ascii_case(&profile.headers, "authorization")
                || has_header_ignore_ascii_case(&profile.headers, "api-key")
                || has_header_ignore_ascii_case(&profile.headers, "x-api-key")
            {
                ModelAuthStatus {
                    ready: true,
                    detail: "custom header".to_owned(),
                }
            } else {
                ModelAuthStatus {
                    ready: true,
                    detail: "none".to_owned(),
                }
            }
        }
    }
}

/// Lists all configured model profiles (project `ansi.toml` before `~/.ansi/models.toml`),
/// appending an auto-detected default profile if neither file defines a default.
pub fn list_profiles(project_root: &Path) -> Result<Vec<ModelProfileSummary>, String> {
    let listed = collect_profiles(project_root)?;
    Ok(listed
        .into_iter()
        .map(|entry| {
            let auth = inspect_auth_status(
                &entry.profile,
                &entry.selection.api,
                env_var_present,
                codex_auth_file_present,
            );
            ModelProfileSummary {
                name: entry.name,
                model: entry.selection.name,
                api: entry.selection.api,
                url: entry.selection.url,
                thinking: entry.selection.thinking,
                default: entry.default,
                source: entry.source.label(),
                auth,
            }
        })
        .collect())
}

/// Returns actionable guidance for configuring a model profile when none are present.
#[must_use]
pub fn missing_model_hint(project_root: &Path) -> String {
    let project_path = project_config_path(project_root);
    let local_path = model_config_path().unwrap_or_else(|_| PathBuf::from("~/.ansi/models.toml"));
    missing_model_message(&project_path, &local_path)
}

/// Diagnoses configured model profiles by checking credentials and issuing a
/// lightweight live verification probe against each targeted endpoint concurrently.
///
/// When `requested_profile` is `Some`, only that profile is checked (returning an
/// error if no profile with that name exists). When `None`, every resolved profile
/// returned by [`list_profiles`] is checked.
pub async fn doctor_models(
    project_root: &Path,
    requested_profile: Option<&str>,
) -> Result<Vec<ModelDoctorResult>, String> {
    let listed = collect_profiles(project_root)?;
    let targets: Vec<ListedProfile> = match requested_profile {
        Some(name) => {
            if let Some(found) = listed.into_iter().find(|entry| entry.name == name) {
                vec![found]
            } else {
                let project_path = project_config_path(project_root);
                let local_path =
                    model_config_path().unwrap_or_else(|_| PathBuf::from("~/.ansi/models.toml"));
                return Err(format!(
                    "model profile {name:?} is not configured in {} or {}",
                    project_path.display(),
                    local_path.display(),
                ));
            }
        }
        None => listed,
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let mut handles = Vec::with_capacity(targets.len());
            for entry in targets {
                handles.push(tokio::task::spawn_local(probe_listed_profile(entry)));
            }
            let mut results = Vec::with_capacity(handles.len());
            for handle in handles {
                let result = handle
                    .await
                    .map_err(|error| format!("model verification task failed: {error}"))?;
                results.push(result);
            }
            Ok(results)
        })
        .await
}

async fn probe_listed_profile(entry: ListedProfile) -> ModelDoctorResult {
    let base_name = entry.name;
    let base_model = entry.selection.name;
    let base_api = entry.selection.api;
    let base_url = entry.selection.url;
    let base_thinking = entry.selection.thinking;
    let base_default = entry.default;
    let base_source = entry.source.label();

    let selection =
        match resolve_profile_selection(&entry.profile, "ansi-models-doctor", |k| env::var(k)) {
            Ok(selection) => selection,
            Err(error) => {
                return ModelDoctorResult {
                    name: base_name,
                    model: base_model,
                    api: base_api,
                    url: base_url,
                    thinking: base_thinking,
                    default: base_default,
                    source: base_source,
                    ok: false,
                    latency_ms: None,
                    detail: error,
                };
            }
        };

    let started = Instant::now();
    match verify(&selection).await {
        Ok(()) => ModelDoctorResult {
            name: base_name,
            model: base_model,
            api: base_api,
            url: base_url,
            thinking: base_thinking,
            default: base_default,
            source: base_source,
            ok: true,
            latency_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            detail: "ready".to_owned(),
        },
        Err(error) => ModelDoctorResult {
            name: base_name,
            model: base_model,
            api: base_api,
            url: base_url,
            thinking: base_thinking,
            default: base_default,
            source: base_source,
            ok: false,
            latency_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
            detail: error,
        },
    }
}

#[derive(Clone, Debug)]
struct ResolvedProfile {
    profile: ModelProfile,
    source: ProfileSource,
}

/// Carries a selected model and the profile source that supplied it.
#[derive(Clone, Debug)]
pub struct ResolvedModel {
    /// Host-resolved model selection ready for requests.
    pub selection: ModelSelection,
    source: ProfileSource,
}

impl ResolvedModel {
    /// Returns a human-readable label for where this model profile came from.
    #[must_use]
    pub const fn source_label(&self) -> &'static str {
        self.source.label()
    }
}

/// Resolves an agent model profile or the host default profile, applying any
/// per-agent `thinking` override declared on [`ModelSpec`].
pub fn resolve(
    agent: Option<&ModelSpec>,
    project_root: &Path,
    session: &str,
) -> Result<ResolvedModel, String> {
    let resolved = match agent.and_then(ModelSpec::profile) {
        Some(profile) => named_profile(profile, project_root)?,
        None => default_profile(project_root)?,
    };
    let mut selected =
        resolve_profile_selection(&resolved.profile, session, |name| env::var(name))?;
    if let Some(thinking) = agent.and_then(|spec| spec.thinking.as_deref()) {
        selected.thinking = Some(thinking.to_owned());
    }
    Ok(ResolvedModel {
        selection: selected,
        source: resolved.source,
    })
}

/// Resolves the model an agent uses without preparing credentials.
///
/// The REPL header names the model before any request is made, and a
/// missing Codex login or unset API key env var must not hide it.
pub fn selection(agent: Option<&ModelSpec>, project_root: &Path) -> Result<ModelSelection, String> {
    let resolved = match agent.and_then(ModelSpec::profile) {
        Some(profile) => named_profile(profile, project_root)?,
        None => default_profile(project_root)?,
    };
    let mut selected = selection_from_profile(&resolved.profile)?;
    if let Some(thinking) = agent.and_then(|spec| spec.thinking.as_deref()) {
        selected.thinking = Some(thinking.to_owned());
    }
    Ok(selected)
}

/// Validates one explicit native model profile without contacting its endpoint.
pub fn validate_profile(profile: &ModelSpec, project_root: &Path) -> Result<(), String> {
    let Some(name) = profile.profile() else {
        return Ok(());
    };
    let resolved = named_profile(name, project_root)?;
    let _selection = selection_from_profile(&resolved.profile)?;
    Ok(())
}

/// Validates every enabled agent model before the runtime starts.
pub async fn check_models<'a>(
    project_root: &Path,
    agents: impl IntoIterator<Item = (&'a str, Option<&'a ModelSpec>)>,
) -> Result<Vec<String>, String> {
    let mut warnings = BTreeSet::new();
    let mut selections = BTreeMap::new();
    for (slug, model) in agents {
        let resolved = resolve(model, project_root, "ansi-check")
            .map_err(|error| format!("cannot resolve a model for agent {slug:?}: {error}"))?;
        let selection = resolved.selection;
        selections
            .entry(selection_key(&selection))
            .or_insert(selection);
        if let Some(profile_name) = model.and_then(ModelSpec::profile)
            && resolved.source == ProfileSource::Local
        {
            warnings.insert(format!(
                "agent {slug:?} uses local model profile {profile_name:?}; add it to {}",
                project_config_path(project_root).display(),
            ));
        }
    }
    for selection in selections.values() {
        verify(selection).await?;
    }
    Ok(warnings.into_iter().collect())
}

fn selection_key(selection: &ModelSelection) -> String {
    format!(
        "{}\u{0}{}\u{0}{}\u{0}{}",
        selection.name,
        selection.url,
        selection.api,
        selection.thinking.as_deref().unwrap_or_default(),
    )
}

async fn verify(selection: &ModelSelection) -> Result<(), String> {
    let mut endpoint = ModelHttpEndpoint::new(&selection.url);
    if let Some(token) = &selection.bearer_token {
        endpoint = endpoint.with_bearer_token(token.clone());
    }
    for (name, value) in &selection.headers {
        endpoint = endpoint.with_header(name.clone(), value.clone());
    }
    let config = match selection.api.as_str() {
        CHAT_API => HttpModelGatewayConfig::new(Some(endpoint), None),
        CODEX_API => HttpModelGatewayConfig::new(None, Some(endpoint)),
        ANTHROPIC_API => HttpModelGatewayConfig::new(None, None).with_anthropic(endpoint),
        _ => return Err(format!("model {:?} has an unsupported API", selection.name)),
    }
    .with_timeouts(ModelTransportTimeouts::new(
        VERIFY_FIRST_OUTPUT_TIMEOUT,
        VERIFY_IDLE_TIMEOUT,
        VERIFY_TOTAL_TIMEOUT,
    ))
    .with_retry_policy(ModelRetryPolicy::none());
    let mut gateway = HttpModelGateway::new(config)
        .map_err(|error| format!("cannot prepare model {:?}: {error}", selection.name))?;
    let input = ModelInput {
        messages: vec![model_message("Reply with ready.")],
        tools: Vec::new(),
        tool_choice: json!("none"),
        max_tokens: 16,
        selected_model: Some(selection.name.clone()),
        session_id: Some("ansi-check".to_owned()),
        thinking: selection.thinking.clone(),
        temperature: None,
    };
    let request = ModelRequest {
        api: Some(selection.api.clone()),
        model: Some(selection.name.clone()),
        url: Some(selection.url.clone()),
        thinking: selection.thinking.clone(),
        session_id: Some("ansi-check".to_owned()),
    };
    let mut observer = VerificationObserver;
    let abort = VerificationAbort;
    gateway
        .generate(&input, &request, &mut observer, &abort)
        .await
        .map_err(|error| format!("model {:?} verification failed: {error}", selection.name))?;
    Ok(())
}

fn model_message(content: &str) -> Map<String, Value> {
    json!({"role": "user", "content": content})
        .as_object()
        .expect("model verification message must be an object")
        .clone()
}

struct VerificationObserver;

impl AgentObserver for VerificationObserver {
    fn observe(&mut self, _observation: Observation) {}
}

struct VerificationAbort;

impl AbortSignal for VerificationAbort {
    fn reason(&self) -> Option<ansi_agent::AbortReason> {
        None
    }
}

fn named_profile(name: &str, project_root: &Path) -> Result<ResolvedProfile, String> {
    let project_path = project_config_path(project_root);
    let project = configured_profiles(&project_path)?;
    if let Some(profile) = find_profile(project, Some(name)) {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::Project,
        });
    }
    let local_path = model_config_path()?;
    let local = configured_profiles(&local_path)?;
    if let Some(profile) = find_profile(local, Some(name)) {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::Local,
        });
    }
    Err(format!(
        "model profile {name:?} is not configured in {} or {}",
        project_path.display(),
        local_path.display(),
    ))
}

fn default_profile(project_root: &Path) -> Result<ResolvedProfile, String> {
    let project_path = project_config_path(project_root);
    let project = configured_profiles(&project_path)?;
    if let Some(profile) = find_profile(project, None) {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::Project,
        });
    }
    let local_path = model_config_path()?;
    let local = configured_profiles(&local_path)?;
    if let Some(profile) = find_profile(local, None) {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::Local,
        });
    }
    if let Some(profile) = auto_detected_profile() {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::AutoDetected,
        });
    }
    Err(missing_model_message(&project_path, &local_path))
}

/// Reports whether `project_root` has no configured or auto-detected default
/// model profile while existing config files remain syntactically valid.
///
/// Returns `false` when a default exists or when an existing config file is
/// malformed (so callers surface the syntax error rather than starting setup).
#[must_use]
pub fn is_missing_default_profile(project_root: &Path) -> bool {
    let project_path = project_config_path(project_root);
    let Ok(project) = configured_profiles(&project_path) else {
        return false;
    };
    if find_profile(project, None).is_some() {
        return false;
    }
    let Ok(local_path) = model_config_path() else {
        return false;
    };
    let Ok(local) = configured_profiles(&local_path) else {
        return false;
    };
    if find_profile(local, None).is_some() {
        return false;
    }
    auto_detected_profile().is_none()
}

/// Resolves credentials and runs the live verification probe against one draft
/// profile before saving it, returning elapsed round-trip milliseconds on success.
pub async fn verify_draft(draft: &providers::ProfileDraft) -> Result<u64, String> {
    let profile = draft.to_model_profile();
    let selection = resolve_profile_selection(&profile, "ansi-init", |k| env::var(k))?;
    let started = Instant::now();
    verify(&selection).await?;
    Ok(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
}

fn auto_detected_profile() -> Option<ModelProfile> {
    providers::auto_detect_default()
}

fn env_var_present(name: &str) -> bool {
    env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

pub(crate) fn codex_auth_file_present() -> bool {
    codex_auth::default_auth_path().is_ok_and(|path| path.is_file())
}

fn missing_model_message(project_path: &Path, local_path: &Path) -> String {
    format!(
        "no default model profile is configured in {} or {}.\n\
Run `ansi init` for guided setup, set ANTHROPIC_API_KEY, OPENAI_API_KEY, GEMINI_API_KEY, or OPENROUTER_API_KEY (or sign in with Codex), \
or add a default profile to {}:\n\n\
[[models]]\n\
name = \"claude\"\n\
api = \"anthropic-messages\"\n\
model = \"claude-sonnet-4-5\"\n\
api_key_env = \"ANTHROPIC_API_KEY\"\n\
default = true",
        project_path.display(),
        local_path.display(),
        local_path.display(),
    )
}

fn find_profile(profiles: Vec<ModelProfile>, requested: Option<&str>) -> Option<ModelProfile> {
    profiles.into_iter().find(|profile| match requested {
        Some(name) => profile.name.as_deref() == Some(name),
        None => profile.default,
    })
}

#[cfg(test)]
fn select_profile(
    requested: Option<&str>,
    project: Vec<ModelProfile>,
    local: Vec<ModelProfile>,
    project_path: &Path,
    local_path: &Path,
) -> Result<ResolvedProfile, String> {
    if let Some(profile) = find_profile(project, requested) {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::Project,
        });
    }
    if let Some(profile) = find_profile(local, requested) {
        return Ok(ResolvedProfile {
            profile,
            source: ProfileSource::Local,
        });
    }
    match requested {
        Some(name) => Err(format!(
            "model profile {name:?} is not configured in {} or {}",
            project_path.display(),
            local_path.display(),
        )),
        None => Err(missing_model_message(project_path, local_path)),
    }
}

fn configured_profiles(path: &Path) -> Result<Vec<ModelProfile>, String> {
    let profiles = match fs::read_to_string(path) {
        Ok(source) => parse_profiles(&source)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    Ok(profiles)
}

fn project_config_path(project_root: &Path) -> PathBuf {
    project_root.join(PROJECT_CONFIG_FILE)
}

fn model_config_path() -> Result<PathBuf, String> {
    let Some(home) = env::var_os("HOME") else {
        return Err("HOME is not set".to_owned());
    };
    Ok(Path::new(&home).join(".ansi/models.toml"))
}

fn resolve_profile_selection(
    profile: &ModelProfile,
    session: &str,
    env_lookup: impl Fn(&str) -> Result<String, env::VarError>,
) -> Result<ModelSelection, String> {
    let profile_name = required_profile_field(profile.name.as_deref(), "name")?;
    let mut selected = selection_from_profile(profile)?;
    match selected.api.as_str() {
        CODEX_API => {
            let mut headers = codex_headers(session)?;
            for (name, value) in &profile.headers {
                headers.insert(name.clone(), value.clone());
            }
            selected.headers = headers;
        }
        CHAT_API => {
            selected.bearer_token = resolve_explicit_api_key(profile, profile_name, &env_lookup)?;
        }
        ANTHROPIC_API => {
            if !has_header_ignore_ascii_case(&selected.headers, "anthropic-version") {
                selected.headers.insert(
                    "anthropic-version".to_owned(),
                    DEFAULT_ANTHROPIC_VERSION.to_owned(),
                );
            }
            let api_key = match resolve_explicit_api_key(profile, profile_name, &env_lookup)? {
                Some(key) => Some(key),
                None if has_header_ignore_ascii_case(&selected.headers, "x-api-key") => None,
                None => match env_lookup(ANTHROPIC_API_KEY_ENV) {
                    Ok(value) if !value.trim().is_empty() => Some(value),
                    Ok(_) => {
                        return Err(format!(
                            "model profile {profile_name:?} requires environment variable {ANTHROPIC_API_KEY_ENV}, which is empty"
                        ));
                    }
                    Err(_) => {
                        return Err(format!(
                            "model profile {profile_name:?} requires environment variable {ANTHROPIC_API_KEY_ENV}, which is not set"
                        ));
                    }
                },
            };
            if let Some(key) = api_key {
                remove_header_ignore_ascii_case(&mut selected.headers, "x-api-key");
                selected.headers.insert("x-api-key".to_owned(), key);
            }
            selected.bearer_token = None;
        }
        _ => {}
    }
    Ok(selected)
}

fn resolve_explicit_api_key(
    profile: &ModelProfile,
    profile_name: &str,
    env_lookup: &impl Fn(&str) -> Result<String, env::VarError>,
) -> Result<Option<String>, String> {
    if let Some(env_name) = profile.api_key_env.as_deref() {
        return match env_lookup(env_name) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
            Ok(_) => Err(format!(
                "model profile {profile_name:?} requires environment variable {env_name}, which is empty"
            )),
            Err(_) => Err(format!(
                "model profile {profile_name:?} requires environment variable {env_name}, which is not set"
            )),
        };
    }
    if let Some(key) = profile.api_key.as_deref() {
        return Ok(Some(key.to_owned()));
    }
    Ok(None)
}

fn has_header_ignore_ascii_case(headers: &BTreeMap<String, String>, target: &str) -> bool {
    headers
        .keys()
        .any(|existing| existing.eq_ignore_ascii_case(target))
}

fn remove_header_ignore_ascii_case(headers: &mut BTreeMap<String, String>, target: &str) {
    let keys: Vec<String> = headers
        .keys()
        .filter(|existing| existing.eq_ignore_ascii_case(target))
        .cloned()
        .collect();
    for key in keys {
        headers.remove(&key);
    }
}

fn selection_from_profile(profile: &ModelProfile) -> Result<ModelSelection, String> {
    let name = required_profile_field(profile.name.as_deref(), "name")?;
    let model = required_profile_field(profile.model.as_deref(), "model")?;
    validate_auth_fields(profile, name)?;
    let api = profile.api.as_deref().unwrap_or(CHAT_API);
    if api != CHAT_API && api != CODEX_API && api != ANTHROPIC_API {
        return Err(format!(
            "model profile {name:?} has unsupported API {api:?}"
        ));
    }
    let url = match profile.url.as_deref() {
        Some(url) if !url.trim().is_empty() => url.to_owned(),
        Some(_) => return Err(format!("model profile {name:?} has an empty URL")),
        None if api == CODEX_API => DEFAULT_CODEX_URL.to_owned(),
        None if api == ANTHROPIC_API => DEFAULT_ANTHROPIC_URL.to_owned(),
        None => DEFAULT_CHAT_URL.to_owned(),
    };
    Ok(ModelSelection {
        name: model.to_owned(),
        url,
        api: api.to_owned(),
        thinking: profile.thinking.clone(),
        bearer_token: None,
        headers: profile.headers.clone(),
    })
}

fn validate_auth_fields(profile: &ModelProfile, name: &str) -> Result<(), String> {
    if profile.api_key.is_some() && profile.api_key_env.is_some() {
        return Err(format!(
            "model profile {name:?} cannot set both api_key and api_key_env"
        ));
    }
    if let Some(key) = profile.api_key.as_deref()
        && key.trim().is_empty()
    {
        return Err(format!("model profile {name:?} has an empty api_key"));
    }
    if let Some(env_name) = profile.api_key_env.as_deref()
        && env_name.trim().is_empty()
    {
        return Err(format!("model profile {name:?} has an empty api_key_env"));
    }
    Ok(())
}

fn required_profile_field<'a>(value: Option<&'a str>, field: &str) -> Result<&'a str, String> {
    value
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("model profile has no {field}"))
}

/// Builds HTTP headers (including bearer token and account ID) for a Codex Responses request.
pub fn codex_headers(session: &str) -> Result<BTreeMap<String, String>, String> {
    let credentials = codex_auth::codex_credentials().map_err(|error| error.to_string())?;
    Ok(ansi_agent::codex_request_headers(&credentials, session))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Section {
    Other,
    Model,
    ModelHeaders,
}

fn parse_profiles(source: &str) -> Result<Vec<ModelProfile>, String> {
    let mut profiles = Vec::new();
    let mut current: Option<ModelProfile> = None;
    let mut section = Section::Other;
    for (index, source_line) in source.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(source_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = parse_section_header(line) {
            match header {
                SectionHeader::Models => {
                    if let Some(profile) = current.take() {
                        profiles.push(profile);
                    }
                    current = Some(ModelProfile::default());
                    section = Section::Model;
                }
                SectionHeader::ModelHeaders => {
                    if !matches!(section, Section::Model | Section::ModelHeaders)
                        || current.is_none()
                    {
                        return Err(format!(
                            "line {line_number}: [models.headers] must appear inside a [[models]] section"
                        ));
                    }
                    section = Section::ModelHeaders;
                }
                SectionHeader::Other => {
                    if let Some(profile) = current.take() {
                        profiles.push(profile);
                    }
                    section = Section::Other;
                }
            }
            continue;
        }
        match section {
            Section::Other => {}
            Section::Model => {
                let Some(profile) = current.as_mut() else {
                    continue;
                };
                let (key, raw_value) = split_key_value(line, line_number)?;
                let value = parse_value(raw_value)
                    .map_err(|error| format!("line {line_number}: {error}"))?;
                match key {
                    "name" => profile.name = Some(value),
                    "model" => profile.model = Some(value),
                    "url" => profile.url = Some(value),
                    "thinking" => profile.thinking = Some(value),
                    "api" => profile.api = Some(value),
                    "api_key" => profile.api_key = Some(value),
                    "api_key_env" => profile.api_key_env = Some(value),
                    "default" => {
                        profile.default = match value.as_str() {
                            "true" => true,
                            "false" => false,
                            _ => {
                                return Err(format!(
                                    "line {line_number}: models.default must be true or false"
                                ));
                            }
                        }
                    }
                    unknown => {
                        return Err(format!(
                            "line {line_number}: unknown key {unknown:?} in [[models]]"
                        ));
                    }
                }
            }
            Section::ModelHeaders => {
                let Some(profile) = current.as_mut() else {
                    continue;
                };
                let (raw_key, raw_value) = split_key_value(line, line_number)?;
                let key = parse_header_key(raw_key, line_number)?;
                let value = parse_value(raw_value)
                    .map_err(|error| format!("line {line_number}: {error}"))?;
                profile.headers.insert(key, value);
            }
        }
    }
    if let Some(profile) = current {
        profiles.push(profile);
    }
    for (idx, profile) in profiles.iter().enumerate() {
        let label = profile.name.as_deref().unwrap_or("");
        if label.is_empty() {
            validate_auth_fields(profile, &format!("models[{}]", idx + 1))?;
        } else {
            validate_auth_fields(profile, label)?;
        }
    }
    let defaults = profiles.iter().filter(|profile| profile.default).count();
    if defaults > 1 {
        return Err("only one model profile may set default = true".to_owned());
    }
    Ok(profiles)
}

enum SectionHeader {
    Models,
    ModelHeaders,
    Other,
}

fn parse_section_header(line: &str) -> Option<SectionHeader> {
    if let Some(inner) = line.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
        return Some(if inner.trim() == "models" {
            SectionHeader::Models
        } else {
            SectionHeader::Other
        });
    }
    if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(if inner.trim() == "models.headers" {
            SectionHeader::ModelHeaders
        } else {
            SectionHeader::Other
        });
    }
    None
}

fn split_key_value(line: &str, line_number: usize) -> Result<(&str, &str), String> {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            (Some(current), character) if current == character => quote = None,
            (None, '=') => return Ok((line[..index].trim(), line[index + 1..].trim())),
            _ => {}
        }
    }
    Err(format!("line {line_number}: invalid field in [[models]]"))
}

fn parse_header_key(key: &str, line_number: usize) -> Result<String, String> {
    if key.is_empty() {
        return Err(format!(
            "line {line_number}: empty header name in [models.headers]"
        ));
    }
    if (key.starts_with('"') && key.ends_with('"'))
        || (key.starts_with('\'') && key.ends_with('\''))
    {
        let parsed = parse_value(key).map_err(|error| format!("line {line_number}: {error}"))?;
        if parsed.trim().is_empty() {
            return Err(format!(
                "line {line_number}: empty header name in [models.headers]"
            ));
        }
        return Ok(parsed);
    }
    Ok(key.to_owned())
}

fn strip_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('"'), '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            (Some(current), character) if current == character => quote = None,
            (None, '#') => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_value(value: &str) -> Result<String, String> {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        return serde_json::from_str(value)
            .map_err(|error| format!("invalid quoted value: {error}"));
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return Ok(value[1..value.len() - 1].to_owned());
    }
    if value.is_empty() {
        return Err("a model profile value is empty".to_owned());
    }
    Ok(value.to_owned())
}
