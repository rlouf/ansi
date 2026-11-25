//! Resolves the host-owned model selection for native agent runs.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ansi_agent::{
    AbortSignal, AgentObserver, HttpModelGateway, HttpModelGatewayConfig, ModelGateway,
    ModelHttpEndpoint, ModelInput, ModelRequest, ModelRetryPolicy, ModelTransportTimeouts,
    Observation,
};
use ansi_manifest::ModelSpec;
use serde_json::{Map, Value, json};

use crate::host::ProjectRevision;

#[cfg(test)]
mod tests;

const CODEX_API: &str = "codex-responses";
const CHAT_API: &str = "chat-completions";
const ANTHROPIC_API: &str = "anthropic-messages";
const DEFAULT_CODEX_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const DEFAULT_ANTHROPIC_URL: &str = "https://api.anthropic.com/v1/messages";
const DEFAULT_CHAT_URL: &str = "http://127.0.0.1:8080/v1/chat/completions";
const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
const PROJECT_CONFIG_FILE: &str = "ansi.toml";
const VERIFY_FIRST_OUTPUT_TIMEOUT: Duration = Duration::from_secs(10);
const VERIFY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const VERIFY_TOTAL_TIMEOUT: Duration = Duration::from_secs(15);

/// Carries one host-resolved model request selection.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ModelSelection {
    pub name: String,
    pub url: String,
    pub api: String,
    pub thinking: Option<String>,
    pub bearer_token: Option<String>,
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
}

#[derive(Clone, Debug)]
struct ResolvedProfile {
    profile: ModelProfile,
    source: ProfileSource,
}

/// Carries a selected model and the profile source that supplied it.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedModel {
    pub selection: ModelSelection,
    source: ProfileSource,
}

/// Resolves an agent model profile or the host default profile, applying any
/// per-agent `thinking` override declared on [`ModelSpec`].
pub(crate) fn resolve(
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
pub(crate) fn selection(
    agent: Option<&ModelSpec>,
    project_root: &Path,
) -> Result<ModelSelection, String> {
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
pub(crate) fn validate_profile(profile: &ModelSpec, project_root: &Path) -> Result<(), String> {
    let Some(name) = profile.profile() else {
        return Ok(());
    };
    let resolved = named_profile(name, project_root)?;
    let _selection = selection_from_profile(&resolved.profile)?;
    Ok(())
}

/// Validates every enabled agent model before the runtime starts.
pub(crate) async fn check_project(revision: &ProjectRevision) -> Result<Vec<String>, String> {
    let mut warnings = BTreeSet::new();
    let mut selections = BTreeMap::new();
    for agent in revision.agents().filter(|agent| agent.enabled) {
        let resolved = resolve(agent.model.as_ref(), revision.project_root(), "ansi-check")
            .map_err(|error| {
                format!("cannot resolve a model for agent {:?}: {error}", agent.slug)
            })?;
        let selection = resolved.selection;
        selections
            .entry(selection_key(&selection))
            .or_insert(selection);
        if let Some(profile_name) = agent.model.as_ref().and_then(ModelSpec::profile)
            && resolved.source == ProfileSource::Local
        {
            warnings.insert(format!(
                "agent {:?} uses local model profile {:?}; add it to {}",
                agent.slug,
                profile_name,
                project_config_path(revision.project_root()).display(),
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
    Err("no default model profile is configured; model setup is not available yet".to_owned())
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
        None => Err(
            "no default model profile is configured; model setup is not available yet".to_owned(),
        ),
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

pub(crate) fn codex_headers(session: &str) -> Result<BTreeMap<String, String>, String> {
    let credentials = crate::host::codex_credentials().map_err(|error| error.to_string())?;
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
