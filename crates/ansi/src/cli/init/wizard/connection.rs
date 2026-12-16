//! Select a provider and acquire credentials only for the chosen destination.

use std::io;

use crate::ui::terminal::{SelectItem, prompt_secret, prompt_text, select_option};
use ansi_frontend::model::{
    ModelProfileSummary,
    providers::{
        ModelProvider, ProfileDraft, ProviderAuthKind, ProviderCredentials, all, by_id,
        env_var_present, setup_endpoint,
    },
};

use super::{Answer, Stop, ask, menu};

const COMPATIBLE_KEY: &str = "OPENAI_COMPATIBLE_API_KEY";

pub(super) async fn choose_provider(
    active: Option<&ModelProfileSummary>,
) -> Answer<Option<Box<dyn ModelProvider>>> {
    if let Some(profile) = active {
        eprintln!(
            "\n  Current   {} / {} ({})",
            profile.name, profile.model, profile.source
        );
        if !profile.auth.ready {
            eprintln!("  Credentials are missing for this profile.");
        }
    }

    // Keep keyboard shortcuts independent of auto-detection priority.
    struct Choice {
        key: &'static str,
        label: &'static str,
        provider: Box<dyn ModelProvider>,
        badge: Option<String>,
    }
    let mut choices = Vec::new();
    for (key, id, label) in [
        ("1", "anthropic", "Anthropic (API Key)"),
        ("2", "openai", "OpenAI (API Key)"),
        ("3", "codex", "Codex Subscription"),
        (
            "4",
            "openai-compatible",
            "OpenAI-compatible endpoint (API Key)",
        ),
    ] {
        let Some(provider) = by_id(id) else { continue };
        let badge = provider.detect().await.badge;
        if id != "codex" || badge.is_some() {
            choices.push(Choice {
                key,
                label,
                provider,
                badge,
            });
        }
    }

    let keep = active.is_some_and(|p| p.auth.ready);
    let default = if keep {
        Some("k")
    } else {
        choices.iter().find(|c| c.badge.is_some()).map(|c| c.key)
    };
    loop {
        eprintln!();
        for choice in &choices {
            eprintln!("  {}  {}", choice.key, choice.label);
            if let Some(badge) = &choice.badge {
                eprintln!("     {badge}");
            }
        }
        eprintln!("  5  More options (Gemini, sign in to Codex)");
        if keep {
            eprintln!("  k  Keep the current profile");
        }
        eprintln!("  ?  Help me choose\n");
        let answer = ask(prompt_text("Provider", default))?;
        if let Some(index) = choices.iter().position(|choice| choice.key == answer) {
            return Ok(Some(choices.swap_remove(index).provider));
        }
        match answer.as_str() {
            "k" if keep => return Ok(None),
            "5" => {
                let extras = all()
                    .into_iter()
                    .filter(|p| {
                        p.id() == "codex" || !choices.iter().any(|c| c.provider.id() == p.id())
                    })
                    .collect::<Vec<_>>();
                if let Some(provider) = more_options(extras).await? {
                    return Ok(Some(provider));
                }
            }
            "?" => {
                eprintln!("\n  Anthropic and OpenAI use separately billed API keys.");
                eprintln!("  Codex uses a ChatGPT login and counts toward subscription limits.");
                eprintln!(
                    "  For a local server or OpenRouter choose 4. For Codex sign-in choose 5."
                );
            }
            _ => eprintln!("  Choose a listed number or ? for help."),
        }
    }
}

async fn more_options(
    extras: Vec<Box<dyn ModelProvider>>,
) -> Answer<Option<Box<dyn ModelProvider>>> {
    let mut items = extras
        .iter()
        .map(|p| {
            let label = if p.id() == "codex" {
                "Sign in to Codex"
            } else {
                p.label()
            };
            SelectItem::new(label, Some(p.summary().to_owned()))
        })
        .collect::<Vec<_>>();
    items.push(SelectItem::new("Back", None));
    let index = ask(select_option("More options", &items, 0))?;
    let Some(provider) = extras.into_iter().nth(index) else {
        return Ok(None);
    };
    if let ProviderAuthKind::BrowserOAuth { store_label, .. } = provider.auth_kind() {
        sign_in(provider.as_ref(), store_label).await?;
    }
    Ok(Some(provider))
}

fn endpoint(endpoints: &[ansi_frontend::model::providers::DetectedEndpoint]) -> Answer<String> {
    if !endpoints.is_empty() {
        let mut items: Vec<_> = endpoints
            .iter()
            .map(|ep| SelectItem::new(&ep.label, Some(ep.url.clone())))
            .collect();
        items.push(SelectItem::new("Enter a custom URL", None));
        if let Some(chosen) = endpoints.get(ask(select_option("Endpoint", &items, 0))?) {
            return Ok(chosen.url.clone());
        }
    }
    eprintln!("  Enter a base URL or the full Chat Completions URL without credentials.");
    eprintln!("  Examples  https://openrouter.ai/api/v1  or  http://127.0.0.1:8000/v1");
    loop {
        let raw = ask(prompt_text("Endpoint URL", None))?;
        match setup_endpoint(&raw) {
            Ok(url) => return Ok(url),
            Err(message) => eprintln!("  {message}"),
        }
    }
}

async fn sign_in(provider: &dyn ModelProvider, store_label: &str) -> Answer<()> {
    eprintln!("\n  ansi needs a ChatGPT login in {store_label}.");
    eprintln!("  A keychain-only login or an API key cannot be used for a subscription.");
    eprintln!("  Over SSH, run these as the same user in a second terminal on this host.\n");
    eprintln!("    codex login status\n    codex login --device-auth\n");
    loop {
        match menu(
            "ChatGPT login",
            &[
                (1, "Recheck the login on this host"),
                (2, "Sign in with a browser on this host"),
                (3, "Cancel"),
            ],
        )? {
            1 => {}
            2 => {
                if provider.login(&mut io::stderr()).await.is_err() {
                    eprintln!("  Sign-in failed. Try again or use the SSH instructions.");
                    continue;
                }
            }
            _ => return Err(Stop::Cancelled),
        }
        if ansi_frontend::model::codex_auth::recheck_login() {
            return Ok(());
        }
        eprintln!("  No usable login yet. Check the user and CODEX_HOME, then retry.");
    }
}

pub(super) async fn change_credentials(
    provider: &dyn ModelProvider,
    creds: &mut ProviderCredentials,
) -> Answer<()> {
    if let ProviderAuthKind::BrowserOAuth { store_label, .. } = provider.auth_kind() {
        sign_in(provider, store_label).await
    } else {
        *creds = credentials(provider, creds.url.take()).await?;
        Ok(())
    }
}

pub(super) async fn credentials(
    provider: &dyn ModelProvider,
    previous_url: Option<String>,
) -> Answer<ProviderCredentials> {
    eprintln!();
    let (default_env, required, keys_url) = match provider.auth_kind() {
        ProviderAuthKind::BrowserOAuth {
            logged_in,
            store_label,
        } => {
            if !logged_in {
                sign_in(provider, store_label).await?;
            }
            eprintln!("  Using your ChatGPT login in {store_label}. Subscription limits apply.");
            return Ok(ProviderCredentials::default());
        }
        ProviderAuthKind::ApiKey {
            default_env,
            required,
            keys_url,
        } => (default_env, required, keys_url),
    };
    let url = if provider.needs_endpoint() {
        let url = match previous_url {
            Some(url) => url,
            None => endpoint(&provider.detect().await.endpoints)?,
        };
        eprintln!("\n  Requests will go to\n  {url}\n");
        Some(url)
    } else {
        None
    };
    let suggested = if url.is_some() {
        provider
            .default_env_for_url(url.as_deref())
            .or(Some(COMPATIBLE_KEY))
    } else {
        default_env
    };
    let detected = suggested.filter(|name| env_var_present(name));
    if let Some(site) = keys_url
        && detected.is_none()
    {
        eprintln!("  Get an API key at {site}");
    }

    #[derive(Clone, Copy)]
    enum Key {
        Existing,
        Paste,
        Variable,
        None,
    }
    let mut choices = Vec::new();
    let existing;
    if let Some(name) = detected {
        existing = format!("Use {name} from the environment");
        choices.push((Key::Existing, existing.as_str()));
    }
    if !required && url.as_deref().is_some_and(|u| u.starts_with("http://")) {
        choices.push((Key::None, "No key (local server)"));
    }
    choices.push((
        Key::Paste,
        "Paste a hidden key and save privately in ~/.ansi/models.toml",
    ));
    let variable = format!(
        "Reference a variable such as {}",
        suggested.unwrap_or("API_KEY")
    );
    choices.push((Key::Variable, variable.as_str()));
    if !required && !choices.iter().any(|(k, _)| matches!(k, Key::None)) {
        choices.push((Key::None, "No key (public endpoint)"));
    }

    let mut creds = ProviderCredentials {
        url,
        ..Default::default()
    };
    match menu("Authentication", &choices)? {
        Key::Existing => creds.api_key_env = detected.map(str::to_owned),
        Key::None => {}
        Key::Paste => loop {
            let key = ask(prompt_secret("API key (hidden)"))?;
            if !key.is_empty() && !key.chars().any(char::is_control) {
                creds.api_key = Some(key);
                break;
            }
            eprintln!("  Supply a nonempty key.");
        },
        Key::Variable => loop {
            let name = ask(prompt_text("Environment variable name", suggested))?;
            if name.is_empty()
                || name.starts_with(|c: char| c.is_ascii_digit())
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                eprintln!("  Enter a variable name such as MODEL_API_KEY.");
            } else if provider.needs_endpoint() && name == "OPENAI_API_KEY" {
                eprintln!("  Use a separate key such as {COMPATIBLE_KEY} for this server.");
            } else {
                if !env_var_present(&name) {
                    eprintln!("  Set {name} before using this model.");
                }
                creds.api_key_env = Some(name);
                break;
            }
        },
    }
    Ok(creds)
}

pub(super) fn source(provider: &dyn ModelProvider, draft: &ProfileDraft) -> String {
    if let ProviderAuthKind::BrowserOAuth { store_label, .. } = provider.auth_kind() {
        format!("ChatGPT login in {store_label}")
    } else if let Some(key) = &draft.api_key_env {
        format!("environment variable {key}")
    } else if draft.api_key.is_some() {
        "API key in ~/.ansi/models.toml (0600)".into()
    } else {
        "none".into()
    }
}
