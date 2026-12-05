//! Provider-agnostic setup command (`ansi init`) and inline first-launch
//! onboarding.
//!
//! All provider-specific URLs, auth protocols, OAuth handshakes, environment
//! variables, and `/models` parsers live inside
//! `ansi_frontend::model::providers`; this module discovers available
//! integrations dynamically through [`ModelProvider`].

mod project;

use std::io::{self, Read as _, Write as _};
use std::path::Path;

use clap::Args;

use crate::cli::args::SharedArgs;
use crate::cli::{CliError, block_on, io_error, session_backend_error, usage_error};
use crate::ui::terminal::{
    PromptOutcome, SelectItem, is_interactive_tty, prompt_confirm, prompt_secret, prompt_text,
    select_filterable, select_option,
};
use ansi_frontend::model::providers::{
    DetectedEndpoint, ModelFetchError, ModelProvider, ProviderAuthKind, ProviderCredentials,
    ProviderDetection, all as all_providers, by_id as provider_by_id,
};
use ansi_frontend::model::{list_profiles, save_local_profile, verify_draft};

const EXIT_CANCELLED: u8 = 130;

/// Arguments for `ansi init`.
#[derive(Debug, Args)]
pub(super) struct InitArgs {
    #[arg(
        long,
        help = "Initialize ./ansi.toml in the current workspace instead of ~/.ansi/models.toml"
    )]
    pub(super) project: bool,
    #[arg(
        long,
        value_name = "PROVIDER",
        help = "Configure a named model provider non-interactively"
    )]
    pub(super) provider: Option<String>,
    #[arg(
        long,
        value_name = "URL",
        help = "Endpoint URL for endpoint-driven providers (e.g. OpenRouter or Ollama)"
    )]
    pub(super) url: Option<String>,
    #[arg(
        long,
        value_name = "MODEL",
        help = "Model identifier (discovers newest available model when omitted)"
    )]
    pub(super) model: Option<String>,
    #[arg(
        long,
        value_name = "ENV_VAR",
        conflicts_with = "api_key_stdin",
        help = "Environment variable holding the provider API key"
    )]
    pub(super) api_key_env: Option<String>,
    #[arg(
        long,
        conflicts_with = "api_key_env",
        help = "Read the provider API key from stdin (saved to ~/.ansi/models.toml with mode 0600)"
    )]
    pub(super) api_key_stdin: bool,
    #[arg(
        long,
        value_name = "NAME",
        help = "Profile name to save in ~/.ansi/models.toml"
    )]
    pub(super) name: Option<String>,
    #[arg(long, help = "Do not mark the saved profile as default")]
    pub(super) no_default: bool,
    #[arg(long, help = "Skip live endpoint verification before saving")]
    pub(super) no_verify: bool,
    #[arg(
        long,
        help = "Overwrite an existing ./ansi.toml when used with --project"
    )]
    pub(super) force: bool,
    #[arg(
        short = 'y',
        long,
        help = "Accept detected defaults without interactive prompts (used with --project)"
    )]
    pub(super) yes: bool,
}

pub(super) fn run_init(args: InitArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    if args.project {
        return project::run_project_init(&workspace, args.force, args.yes);
    }
    if let Some(provider_id) = args.provider.clone() {
        return block_on(run_scripted_init(provider_id, args));
    }
    if !is_interactive_tty() {
        return Err(usage_error(format!(
            "ansi init requires an interactive terminal (or pass --provider <{}>, or --project --yes)",
            available_provider_ids()
        )));
    }
    block_on(run_interactive_init(&workspace, false, args.no_verify))
}

/// Runs streamlined inline setup when a user launches bare `ansi` or
/// `ansi '<prompt>'` in an interactive terminal before any model is configured.
///
/// Returns `Ok(None)` when setup succeeded and the caller should continue into
/// the session, or `Ok(Some(130))` when the user cancelled cleanly.
pub(super) fn run_inline_onboarding(workspace: &Path) -> Result<Option<u8>, CliError> {
    let exit = block_on(run_interactive_init(workspace, true, false))?;
    if exit == 0 { Ok(None) } else { Ok(Some(exit)) }
}

fn available_provider_ids() -> String {
    all_providers()
        .into_iter()
        .map(|provider| provider.id())
        .collect::<Vec<_>>()
        .join("|")
}

async fn run_scripted_init(provider_id: String, args: InitArgs) -> Result<u8, CliError> {
    let Some(provider) = provider_by_id(&provider_id) else {
        return Err(usage_error(format!(
            "unknown provider {provider_id:?}; available providers: {}",
            available_provider_ids()
        )));
    };

    let url = if provider.needs_endpoint() {
        let raw = args.url.as_deref().ok_or_else(|| {
            usage_error(format!(
                "--url is required for provider {:?}",
                provider.id()
            ))
        })?;
        Some(provider.normalize_url(raw).map_err(usage_error)?)
    } else {
        match args.url.as_deref() {
            Some(raw) => Some(provider.normalize_url(raw).map_err(usage_error)?),
            None => None,
        }
    };

    let api_key = if args.api_key_stdin {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf).map_err(io_error)?;
        let trimmed = buf.trim().to_owned();
        if trimmed.is_empty() {
            return Err(usage_error("--api-key-stdin received an empty key"));
        }
        Some(trimmed)
    } else {
        None
    };

    let mut api_key_env = args.api_key_env;
    match provider.auth_kind() {
        ProviderAuthKind::BrowserOAuth { logged_in, .. } => {
            if !logged_in {
                let mut stderr = io::stderr();
                provider
                    .login(&mut stderr)
                    .await
                    .map_err(session_backend_error)?;
            }
        }
        ProviderAuthKind::ApiKey {
            default_env,
            required,
            ..
        } => {
            if api_key.is_none() && api_key_env.is_none() {
                let candidate_env =
                    default_env.or_else(|| provider.default_env_for_url(url.as_deref()));
                if let Some(env_name) = candidate_env
                    && std::env::var(env_name).is_ok_and(|value| !value.trim().is_empty())
                {
                    api_key_env = Some(env_name.to_owned());
                } else if required {
                    let hint = candidate_env
                        .map(|var| format!(" (e.g. --api-key-env {var} or --api-key-stdin)"))
                        .unwrap_or_else(|| {
                            " (pass --api-key-env VAR or --api-key-stdin)".to_owned()
                        });
                    return Err(usage_error(format!(
                        "provider {:?} requires credentials{hint}",
                        provider.id()
                    )));
                }
            }
        }
    }

    let creds = ProviderCredentials {
        url: url.clone(),
        api_key_env,
        api_key,
    };

    let model = match args.model {
        Some(explicit) if !explicit.trim().is_empty() => explicit.trim().to_owned(),
        _ => match provider.fetch_models(&creds).await {
            Ok(models) if !models.is_empty() => models[0].id.clone(),
            Ok(_) | Err(ModelFetchError::Unavailable(_)) => provider
                .fallback_model()
                .map(str::to_owned)
                .ok_or_else(|| {
                    usage_error(format!(
                        "--model is required when {:?} does not list models",
                        provider.id()
                    ))
                })?,
            Err(ModelFetchError::Unauthorized(error)) => {
                return Err(session_backend_error(error));
            }
        },
    };

    let profile_name = args
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| provider.default_profile_name(url.as_deref()));
    let draft = provider.build_profile(&creds, model, profile_name, !args.no_default);

    let latency_ms = if args.no_verify {
        None
    } else {
        Some(verify_draft(&draft).await.map_err(session_backend_error)?)
    };

    let saved_path = save_local_profile(&draft).map_err(session_backend_error)?;
    let mut stdout = io::stdout().lock();
    let default_tag = if draft.default { " (default)" } else { "" };
    match latency_ms {
        Some(ms) => writeln!(
            stdout,
            "Saved profile {:?}{} ({}, {}) to {} — verified in {ms}ms",
            draft.name,
            default_tag,
            draft.model,
            draft.api,
            saved_path.display()
        )?,
        None => writeln!(
            stdout,
            "Saved profile {:?}{} ({}, {}) to {}",
            draft.name,
            default_tag,
            draft.model,
            draft.api,
            saved_path.display()
        )?,
    }
    Ok(0)
}

async fn run_interactive_init(
    workspace: &Path,
    inline: bool,
    no_verify: bool,
) -> Result<u8, CliError> {
    let providers = all_providers();
    let detections = detect_all(&providers).await;

    {
        let mut stderr = io::stderr().lock();
        if inline {
            writeln!(
                stderr,
                "ansi · no model configured yet — quick setup (~/.ansi/models.toml)\n"
            )?;
        } else {
            writeln!(stderr, "ansi · setup (~/.ansi/models.toml)\n")?;
        }
    }

    let provider_items: Vec<SelectItem> = providers
        .iter()
        .zip(&detections)
        .map(|(provider, detection)| {
            let detail = match &detection.badge {
                Some(badge) => format!("{}  [{badge}]", provider.summary()),
                None => provider.summary().to_owned(),
            };
            SelectItem::new(provider.label(), Some(detail))
        })
        .collect();

    let chosen_index = match select_option("Provider", &provider_items, 0).map_err(io_error)? {
        PromptOutcome::Value(idx) => idx,
        PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
    };
    let provider = &providers[chosen_index];
    let detection = &detections[chosen_index];

    let endpoint = if provider.needs_endpoint() {
        match prompt_endpoint(provider.as_ref(), &detection.endpoints)? {
            PromptOutcome::Value(selection) => selection,
            PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
        }
    } else {
        EndpointChoice::default()
    };

    let effective_detected_env = endpoint
        .detected_env
        .or_else(|| detection.detected_env.clone());

    let (creds, model) = loop {
        let creds = match collect_credentials(
            provider.as_ref(),
            endpoint.url.clone(),
            effective_detected_env.as_deref(),
        )
        .await?
        {
            PromptOutcome::Value(creds) => creds,
            PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
        };

        let _ = writeln!(io::stderr(), "Fetching available models...");
        match provider.fetch_models(&creds).await {
            Ok(models) if !models.is_empty() => {
                match pick_remote_model(&models, provider.fallback_model())? {
                    PromptOutcome::Value(model) => break (creds, model),
                    PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
                }
            }
            Ok(_) => {
                let _ = writeln!(
                    io::stderr(),
                    "Provider returned no selectable models; enter a model ID manually."
                );
                match prompt_manual_model(provider.fallback_model())? {
                    PromptOutcome::Value(model) => break (creds, model),
                    PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
                }
            }
            Err(ModelFetchError::Unauthorized(error)) => {
                let _ = writeln!(io::stderr(), "error: {error}");
                let retry_items = vec![
                    SelectItem::new("Re-enter credentials", None),
                    SelectItem::new("Continue with manual model ID", None),
                    SelectItem::new("Cancel", None),
                ];
                match select_option("Authentication failed", &retry_items, 0).map_err(io_error)? {
                    PromptOutcome::Value(0) => continue,
                    PromptOutcome::Value(1) => {
                        match prompt_manual_model(provider.fallback_model())? {
                            PromptOutcome::Value(model) => break (creds, model),
                            PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
                        }
                    }
                    PromptOutcome::Value(_) | PromptOutcome::Cancelled => {
                        return Ok(EXIT_CANCELLED);
                    }
                }
            }
            Err(ModelFetchError::Unavailable(error)) => {
                let _ = writeln!(
                    io::stderr(),
                    "Could not fetch model list ({error}); enter a model ID manually."
                );
                match prompt_manual_model(provider.fallback_model())? {
                    PromptOutcome::Value(model) => break (creds, model),
                    PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
                }
            }
        }
    };

    let existing_profiles = list_profiles(workspace).unwrap_or_default();
    let default_name = endpoint
        .profile_name
        .unwrap_or_else(|| provider.default_profile_name(creds.url.as_deref()));

    let (profile_name, is_default) = if inline || existing_profiles.is_empty() {
        (default_name, true)
    } else {
        let name = match prompt_text("Profile name", Some(&default_name)).map_err(io_error)? {
            PromptOutcome::Value(name) if !name.trim().is_empty() => name,
            PromptOutcome::Value(_) => default_name,
            PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
        };
        let make_default =
            match prompt_confirm("Set as default profile?", true).map_err(io_error)? {
                PromptOutcome::Value(flag) => flag,
                PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
            };
        (name, make_default)
    };

    let draft = provider.build_profile(&creds, model, profile_name, is_default);

    if !no_verify {
        loop {
            let _ = write!(io::stderr(), "Verifying {}... ", draft.model);
            let _ = io::stderr().flush();
            match verify_draft(&draft).await {
                Ok(ms) => {
                    let _ = writeln!(io::stderr(), "ok ({ms}ms)");
                    break;
                }
                Err(error) => {
                    let _ = writeln!(io::stderr(), "failed\n  {error}");
                    let choices = vec![
                        SelectItem::new("Retry verification", None),
                        SelectItem::new("Save profile anyway", None),
                        SelectItem::new("Cancel without saving", None),
                    ];
                    match select_option("Verification failed", &choices, 0).map_err(io_error)? {
                        PromptOutcome::Value(0) => continue,
                        PromptOutcome::Value(1) => break,
                        PromptOutcome::Value(_) | PromptOutcome::Cancelled => {
                            return Ok(EXIT_CANCELLED);
                        }
                    }
                }
            }
        }
    }

    let saved_path = save_local_profile(&draft).map_err(session_backend_error)?;
    let default_tag = if draft.default { " (default)" } else { "" };
    let mut stderr = io::stderr().lock();
    writeln!(
        stderr,
        "✓ Saved profile {:?}{} to {}",
        draft.name,
        default_tag,
        saved_path.display()
    )?;
    if !inline {
        report_vm_readiness(&mut stderr)?;
        writeln!(
            stderr,
            "\nReady. Run `ansi` to start a session, `ansi models` to inspect profiles, or `ansi init --project` to configure a workspace."
        )?;
    } else {
        writeln!(stderr)?;
    }
    Ok(0)
}

async fn detect_all(providers: &[Box<dyn ModelProvider>]) -> Vec<ProviderDetection> {
    let mut results = Vec::with_capacity(providers.len());
    for provider in providers {
        results.push(provider.detect().await);
    }
    results
}

#[derive(Default)]
struct EndpointChoice {
    url: Option<String>,
    profile_name: Option<String>,
    detected_env: Option<String>,
}

fn prompt_endpoint(
    provider: &dyn ModelProvider,
    detected: &[DetectedEndpoint],
) -> Result<PromptOutcome<EndpointChoice>, CliError> {
    if !detected.is_empty() {
        let mut items: Vec<SelectItem> = detected
            .iter()
            .map(|ep| SelectItem::new(&ep.label, Some(ep.url.clone())))
            .collect();
        items.push(
            SelectItem::new(
                "Custom URL...",
                Some("Enter any OpenAI-compatible base URL".to_owned()),
            )
            .pinned(),
        );
        match select_option("Endpoint", &items, 0).map_err(io_error)? {
            PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            PromptOutcome::Value(idx) if idx < detected.len() => {
                let chosen = &detected[idx];
                return Ok(PromptOutcome::Value(EndpointChoice {
                    url: Some(chosen.url.clone()),
                    profile_name: Some(chosen.profile_name.clone()),
                    detected_env: chosen.detected_env.clone(),
                }));
            }
            PromptOutcome::Value(_) => {}
        }
    }

    loop {
        match prompt_text(
            "Endpoint URL (e.g. https://openrouter.ai/api/v1 or http://127.0.0.1:11434)",
            None,
        )
        .map_err(io_error)?
        {
            PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            PromptOutcome::Value(raw) => match provider.normalize_url(&raw) {
                Ok(normalized) => {
                    let detected_env = provider
                        .default_env_for_url(Some(&normalized))
                        .filter(|var| {
                            std::env::var(var).is_ok_and(|value| !value.trim().is_empty())
                        })
                        .map(str::to_owned);
                    return Ok(PromptOutcome::Value(EndpointChoice {
                        url: Some(normalized),
                        profile_name: None,
                        detected_env,
                    }));
                }
                Err(error) => {
                    let _ = writeln!(io::stderr(), "error: {error}");
                }
            },
        }
    }
}

async fn collect_credentials(
    provider: &dyn ModelProvider,
    url: Option<String>,
    detected_env: Option<&str>,
) -> Result<PromptOutcome<ProviderCredentials>, CliError> {
    match provider.auth_kind() {
        ProviderAuthKind::BrowserOAuth {
            logged_in,
            store_label,
        } => {
            let need_login = if logged_in {
                match prompt_confirm(&format!("Use existing login ({store_label})?"), true)
                    .map_err(io_error)?
                {
                    PromptOutcome::Value(use_existing) => !use_existing,
                    PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
                }
            } else {
                true
            };
            if need_login {
                let mut stderr = io::stderr();
                provider
                    .login(&mut stderr)
                    .await
                    .map_err(session_backend_error)?;
            }
            Ok(PromptOutcome::Value(ProviderCredentials {
                url,
                api_key_env: None,
                api_key: None,
            }))
        }
        ProviderAuthKind::ApiKey {
            default_env,
            required,
            keys_url,
        } => {
            if let Some(keys_url) = keys_url
                && detected_env.is_none()
            {
                let _ = writeln!(io::stderr(), "Create or manage keys at: {keys_url}");
            }

            let mut choices = Vec::new();
            let mut actions: Vec<ApiKeyAction> = Vec::new();

            if let Some(env_name) = detected_env {
                choices.push(SelectItem::new(
                    format!("Use ${env_name} from environment"),
                    Some("Recommended — keeps secret out of config files".to_owned()),
                ));
                actions.push(ApiKeyAction::UseEnv(env_name.to_owned()));
            }
            if !required && detected_env.is_none() {
                choices.push(SelectItem::new(
                    "No API key",
                    Some("Local or unauthenticated endpoint".to_owned()),
                ));
                actions.push(ApiKeyAction::NoKey);
            }
            choices.push(SelectItem::new(
                "Paste API key",
                Some("Saved in ~/.ansi/models.toml (0600)".to_owned()),
            ));
            actions.push(ApiKeyAction::PasteKey);
            choices.push(SelectItem::new(
                "Reference an environment variable",
                default_env.map(|var| format!("e.g. {var}")),
            ));
            actions.push(ApiKeyAction::ChooseEnv);
            if !required && detected_env.is_some() {
                choices.push(SelectItem::new(
                    "No API key",
                    Some("Local or unauthenticated endpoint".to_owned()),
                ));
                actions.push(ApiKeyAction::NoKey);
            }

            let picked = match select_option("Authentication", &choices, 0).map_err(io_error)? {
                PromptOutcome::Value(idx) => idx,
                PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            };
            match &actions[picked] {
                ApiKeyAction::UseEnv(var) => Ok(PromptOutcome::Value(ProviderCredentials {
                    url,
                    api_key_env: Some(var.clone()),
                    api_key: None,
                })),
                ApiKeyAction::NoKey => Ok(PromptOutcome::Value(ProviderCredentials {
                    url,
                    api_key_env: None,
                    api_key: None,
                })),
                ApiKeyAction::PasteKey => loop {
                    match prompt_secret("API key").map_err(io_error)? {
                        PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
                        PromptOutcome::Value(key) if key.is_empty() && required => {
                            let _ = writeln!(io::stderr(), "API key cannot be empty.");
                        }
                        PromptOutcome::Value(key) => {
                            let api_key = if key.is_empty() { None } else { Some(key) };
                            return Ok(PromptOutcome::Value(ProviderCredentials {
                                url,
                                api_key_env: None,
                                api_key,
                            }));
                        }
                    }
                },
                ApiKeyAction::ChooseEnv => loop {
                    match prompt_text("Environment variable name", default_env).map_err(io_error)? {
                        PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
                        PromptOutcome::Value(var) if var.trim().is_empty() => {
                            let _ = writeln!(
                                io::stderr(),
                                "Environment variable name cannot be empty."
                            );
                        }
                        PromptOutcome::Value(var) => {
                            return Ok(PromptOutcome::Value(ProviderCredentials {
                                url,
                                api_key_env: Some(var),
                                api_key: None,
                            }));
                        }
                    }
                },
            }
        }
    }
}

enum ApiKeyAction {
    UseEnv(String),
    NoKey,
    PasteKey,
    ChooseEnv,
}

fn pick_remote_model(
    models: &[ansi_frontend::model::providers::RemoteModel],
    fallback: Option<&str>,
) -> Result<PromptOutcome<String>, CliError> {
    let mut items: Vec<SelectItem> = models
        .iter()
        .map(|model| SelectItem::new(&model.id, model.display_name.clone()))
        .collect();
    items.push(
        SelectItem::new(
            "Custom model ID...",
            Some("Enter a model ID manually".to_owned()),
        )
        .pinned(),
    );
    match select_filterable("Model (newest first)", &items).map_err(io_error)? {
        PromptOutcome::Cancelled => Ok(PromptOutcome::Cancelled),
        PromptOutcome::Value(idx) if idx < models.len() => {
            Ok(PromptOutcome::Value(models[idx].id.clone()))
        }
        PromptOutcome::Value(_) => prompt_manual_model(fallback),
    }
}

fn prompt_manual_model(fallback: Option<&str>) -> Result<PromptOutcome<String>, CliError> {
    loop {
        match prompt_text("Model ID", fallback).map_err(io_error)? {
            PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            PromptOutcome::Value(value) if value.trim().is_empty() => {
                let _ = writeln!(io::stderr(), "Model ID cannot be empty.");
            }
            PromptOutcome::Value(value) => return Ok(PromptOutcome::Value(value)),
        }
    }
}

fn report_vm_readiness(stderr: &mut impl io::Write) -> io::Result<()> {
    if cfg!(target_os = "macos") {
        let vfkit = std::env::var_os("ANSI_VFKIT")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| {
                ["/opt/homebrew/bin/vfkit", "/usr/local/bin/vfkit"]
                    .iter()
                    .map(std::path::PathBuf::from)
                    .find(|path| path.is_file())
            })
            .or_else(|| {
                std::env::var_os("PATH").and_then(|paths| {
                    std::env::split_paths(&paths)
                        .map(|dir| dir.join("vfkit"))
                        .find(|path| path.is_file())
                })
            });
        match vfkit {
            Some(path) => writeln!(stderr, "✓ VM backend ready ({})", path.display()),
            None => writeln!(
                stderr,
                "! VM backend (vfkit) not found — install with: brew install vfkit"
            ),
        }
    } else if cfg!(target_os = "linux") {
        if Path::new("/dev/kvm").exists() {
            writeln!(stderr, "✓ VM backend ready (/dev/kvm)")
        } else {
            writeln!(
                stderr,
                "! /dev/kvm not found — VM execution requires KVM (use --ephemeral on non-KVM hosts)"
            )
        }
    } else {
        Ok(())
    }
}
