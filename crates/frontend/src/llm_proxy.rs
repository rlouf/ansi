//! Selects a proxy route without forwarding provider credentials to a guest.
use std::path::PathBuf;
pub fn codex_login_exists() -> bool {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".codex"))
        });
    codex_home.is_some_and(|dir| dir.join("auth.json").is_file())
}

/// Selects the host LLM proxy prefix (`/openai` or `/codex`) that matches
/// the host's configured OpenAI / Codex credentials.
#[must_use]
pub fn preferred_codex_proxy_prefix() -> &'static str {
    if std::env::var("OPENAI_API_KEY")
        .ok()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return "/openai";
    }
    if codex_login_exists() {
        return "/codex";
    }
    "/openai"
}
