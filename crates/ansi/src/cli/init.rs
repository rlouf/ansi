//! Scripted profile creation and guided setup shared by init and first launch.
//! Menu order is independent of the registry's automatic selection priority.

mod project;

use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::path::Path;

use crate::cli::args::SharedArgs;
use crate::cli::{CliError, block_on, io_error, session_backend_error, usage_error};
use crate::ui::terminal::{
    PromptOutcome, SelectItem, prompt_confirm, prompt_secret, prompt_text, select_filterable,
    select_option,
};
use ansi_frontend::model::providers::{
    DetectedEndpoint, ModelFetchError, ModelProvider, ProviderAuthKind, ProviderCredentials,
    ProviderDetection, all as all_providers, by_id as provider_by_id,
};
use ansi_frontend::model::{save_local_profile, setup_profiles, verify_draft};

const EXIT_CANCELLED: u8 = 130;
const SUBSCRIPTION: &str = "Uses ChatGPT subscription limits. OpenAI API billing is separate.";

pub(super) use ansi_cli::cli::init::*;
pub(super) fn run_init(args: InitArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    if args.project {
        return project::run_project_init(&workspace, args.force, args.yes);
    }
    if let Some(provider_id) = args.provider.clone() {
        return block_on(run_scripted_init(provider_id, args));
    }
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(usage_error(format!(
            "ansi init requires an interactive terminal (or pass --provider <{}>, or --project --yes)",
            available_provider_ids()
        )));
    }
    block_on(run_interactive_init(
        &workspace,
        false,
        args.no_verify,
        args.no_default,
    ))
}

/// Runs streamlined inline setup when a user launches bare `ansi` or
/// `ansi '<prompt>'` in an interactive terminal before any model is configured.
///
/// Returns `Ok(None)` when setup succeeded and the caller should continue into
/// the session, or an exit code for cancellation or a blocked host.
pub(super) fn run_inline_onboarding(workspace: &Path) -> Result<Option<u8>, CliError> {
    let exit = block_on(run_interactive_init(workspace, true, false, false))?;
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
                return Err(usage_error(
                    "No file-backed ChatGPT login. Run `ansi init` or `codex login --device-auth` first.",
                ));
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

    if provider.needs_endpoint() && api_key_env.as_deref().map(str::trim) == Some("OPENAI_API_KEY")
    {
        return Err(usage_error(
            "Use a dedicated endpoint key such as OPENAI_COMPATIBLE_API_KEY",
        ));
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

// Every cancelled prompt unwinds the wizard before the single write below.
macro_rules! answer {
    ($prompt:expr) => {
        match $prompt? {
            PromptOutcome::Value(value) => value,
            PromptOutcome::Cancelled => return Ok(EXIT_CANCELLED),
        }
    };
}

fn choose(title: &str, labels: &[&str]) -> io::Result<PromptOutcome<usize>> {
    let items = labels
        .iter()
        .map(|label| SelectItem::new(*label, None))
        .collect::<Vec<_>>();
    select_option(title, &items, 0)
}

fn finish(inline: bool, blocked: bool, default: bool) -> u8 {
    if blocked {
        eprintln!("Session blocked. Fix the VM issues above, then run `ansi doctor`.");
        return u8::from(inline);
    }
    if !inline {
        if default {
            eprintln!("Start a session with `ansi`.");
        } else {
            eprintln!("Inspect profiles with `ansi models`.");
        }
    }
    0
}

async fn run_interactive_init(
    workspace: &Path,
    inline: bool,
    no_verify: bool,
    no_default: bool,
) -> Result<u8, CliError> {
    eprintln!(
        "ansi {} · {} {}\n\nChecking host...\nThe VM isolates tool execution from your host.",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let blocked = loop {
        let host = super::host_check::check();
        for issue in &host.issues {
            eprintln!("{issue}");
        }
        eprintln!("{}", host.cache);
        if host.issues.is_empty() {
            break false;
        }
        match answer!(choose(
            "Session blocked",
            &["Continue with model setup", "Recheck host", "Cancel"]
        )) {
            0 => break true,
            1 => continue,
            _ => return Ok(EXIT_CANCELLED),
        }
    };
    eprintln!("\nChecking local profiles, credentials and server ports...");
    let profiles = setup_profiles(workspace).map_err(session_backend_error)?;
    let local = ansi_frontend::model::local_profiles().map_err(session_backend_error)?;
    let active = profiles.iter().find(|p| p.default);
    if let Some(profile) = active {
        eprintln!(
            "Active profile {:?} · {} ({})",
            profile.name, profile.model, profile.source
        );
        eprintln!("Local check only · {}", profile.auth.detail);
        if profile.api == ansi_frontend::model::ModelApi::CodexResponses {
            eprintln!("{SUBSCRIPTION}");
        }
        if !profile.auth.ready {
            eprintln!("Required credentials are missing.");
        }
        if !inline
            && answer!(prompt_confirm(
                "Keep this selection and finish?",
                profile.auth.ready
            ))
        {
            return Ok(finish(false, blocked, profile.auth.ready));
        }
    }
    let project_default = active.is_some_and(|p| p.source == "ansi.toml");
    if project_default {
        eprintln!("The project default takes precedence over global profiles.");
    }
    'edit: loop {
        let Some((provider, detection)) = pick_provider().await? else {
            return Ok(EXIT_CANCELLED);
        };
        let provider = provider.as_ref();
        let mut endpoint = if provider.needs_endpoint() {
            answer!(prompt_endpoint(provider, &detection.endpoints))
        } else {
            EndpointChoice::default()
        };
        let (creds, model) = loop {
            if let Some(url) = &endpoint.url {
                eprintln!("\nChat Completions destination\n  {url}");
            }
            let detected = endpoint
                .detected_env
                .as_deref()
                .or(detection.detected_env.as_deref());
            let creds =
                answer!(collect_credentials(provider, endpoint.url.clone(), detected).await);
            if provider.id() == "codex"
                && !answer!(prompt_confirm("Look up the ChatGPT model catalog?", false))
            {
                break (
                    creds,
                    answer!(prompt_manual_model(provider.fallback_model())),
                );
            }
            eprintln!("Looking up the model catalog (no generation)...");
            let models = provider.fetch_models(&creds).await;
            if let Ok(items) = &models
                && !items.is_empty()
            {
                eprintln!("Catalog returned {} models.", items.len());
                break (
                    creds,
                    answer!(pick_remote_model(items, provider.fallback_model())),
                );
            }
            let rejected = matches!(models, Err(ModelFetchError::Unauthorized(_)));
            let title = if rejected {
                "Catalog rejected credentials"
            } else {
                "Catalog unavailable or empty"
            };
            let edit = if provider.needs_endpoint() {
                "Edit endpoint URL"
            } else {
                "Change provider"
            };
            let options = [
                "Enter model ID manually",
                "Retry credentials",
                edit,
                "Cancel",
            ]
            .map(|s| SelectItem::new(s, None));
            match answer!(select_option(title, &options, usize::from(rejected))) {
                0 => {
                    break (
                        creds,
                        answer!(prompt_manual_model(provider.fallback_model())),
                    );
                }
                1 => continue,
                2 if provider.needs_endpoint() => {
                    endpoint = answer!(prompt_endpoint(provider, &[]));
                }
                2 => continue 'edit,
                _ => return Ok(EXIT_CANCELLED),
            }
        };
        let suggested = endpoint
            .profile_name
            .unwrap_or_else(|| provider.default_profile_name(creds.url.as_deref()));
        let name = loop {
            let name = if profiles.is_empty() && local.is_empty() {
                suggested.clone()
            } else {
                answer!(prompt_text("Global profile name", Some(&suggested)))
            };
            if profiles
                .iter()
                .any(|p| p.source == "ansi.toml" && p.name == name)
            {
                eprintln!("That name belongs to the project. Choose another.");
                continue;
            }
            break name;
        };
        let replacing_default = local.get(&name) == Some(&true);
        let default = !no_default
            && (inline
                || replacing_default
                || (active.is_none() && local.is_empty())
                || answer!(prompt_confirm("Make this the global default?", false)));
        let draft = provider.build_profile(&creds, model, name, default);
        let source = match provider.auth_kind() {
            ProviderAuthKind::BrowserOAuth { store_label, .. } => store_label,
            _ if creds.api_key.is_some() => "hidden key in private profile",
            _ => creds.api_key_env.as_deref().unwrap_or("no key"),
        };
        let change = if default {
            "set as global default"
        } else if replacing_default {
            "remove global default"
        } else {
            "leave global default unchanged"
        };
        eprintln!(
            "\nReview\n  Profile  {:?} ({change})\n  Model    {}\n  Send to  {}\n  Auth     {source}",
            draft.name,
            draft.model,
            draft.destination().map_err(session_backend_error)?
        );
        if local.contains_key(&draft.name)
            && !answer!(prompt_confirm(
                "Replace the existing global profile?",
                false
            ))
        {
            return Ok(EXIT_CANCELLED);
        }
        let verified = match review(&draft, no_verify).await? {
            Review::Edit => continue,
            Review::Cancel => return Ok(EXIT_CANCELLED),
            Review::Save { verified } => verified,
        };
        // A catalog lookup or a live test can leave this prompt open for minutes.
        // Do not silently replace a new profile or change a newly chosen default.
        if ansi_frontend::model::local_profiles().map_err(session_backend_error)? != local {
            return Err(usage_error(
                "Profiles changed during setup. Run `ansi init` again to review them.",
            ));
        }
        save_local_profile(&draft).map_err(session_backend_error)?;
        let status = if verified {
            "verified"
        } else {
            "live access unverified"
        };
        eprintln!("Saved {:?} in ~/.ansi/models.toml · {status}.", draft.name);
        return Ok(finish(inline, blocked, default && !project_default));
    }
}

enum Review {
    Edit,
    Cancel,
    Save { verified: bool },
}

async fn review(
    draft: &ansi_frontend::model::providers::ProfileDraft,
    no_verify: bool,
) -> Result<Review, CliError> {
    let mut actions = vec!["Save unverified", "Edit", "Cancel without saving"];
    if !no_verify {
        actions.push("Test and save (may incur charges or use quota)");
    }
    match choose("Finish", &actions)? {
        PromptOutcome::Value(0) => return Ok(Review::Save { verified: false }),
        PromptOutcome::Value(1) => return Ok(Review::Edit),
        PromptOutcome::Value(3) => {}
        _ => return Ok(Review::Cancel),
    }
    loop {
        eprintln!("Waiting for a live model response...");
        if let Ok(ms) = verify_draft(draft).await {
            eprintln!("Live test passed in {ms} ms.");
            return Ok(Review::Save { verified: true });
        }
        match choose(
            "Live test failed",
            &["Edit", "Retry live test", "Save unverified", "Cancel"],
        )? {
            PromptOutcome::Value(0) => return Ok(Review::Edit),
            PromptOutcome::Value(1) => continue,
            PromptOutcome::Value(2) => return Ok(Review::Save { verified: false }),
            _ => return Ok(Review::Cancel),
        }
    }
}

async fn pick_provider() -> Result<Option<(Box<dyn ModelProvider>, ProviderDetection)>, CliError> {
    loop {
        let providers = [
            "anthropic",
            "openai",
            "codex",
            "openai-compatible",
            "gemini",
        ]
        .map(|id| provider_by_id(id).expect("registered provider"));
        let detections = detect_all(&providers).await;
        let signed_in = matches!(
            providers[2].auth_kind(),
            ProviderAuthKind::BrowserOAuth {
                logged_in: true,
                ..
            }
        );
        let labels = [
            "Anthropic (API Key)",
            "OpenAI (API Key)",
            if signed_in {
                "Codex Subscription"
            } else {
                "Codex unavailable (sign in or recheck)"
            },
            "OpenAI-compatible endpoint (API Key)",
            "Additional options",
        ];
        let mut items = labels
            .iter()
            .zip(&detections)
            .map(|(label, d)| SelectItem::new(*label, d.badge.clone()))
            .collect::<Vec<_>>();
        items[4].detail = Some(
            if detections[4].badge.is_some() {
                "Gemini key found · Codex sign-in"
            } else {
                "Gemini · Codex sign-in"
            }
            .into(),
        );
        let fallback = if detections[3].endpoints.is_empty() {
            0
        } else {
            3
        };
        let recommended = providers
            .iter()
            .enumerate()
            .filter(|(i, _)| {
                detections[*i].detected_env.is_some()
                    || (*i == 2 && signed_in)
                    || detections[*i]
                        .endpoints
                        .iter()
                        .any(|e| e.detected_env.is_some())
            })
            .min_by_key(|(_, p)| p.auto_detect_priority())
            .map_or(fallback, |(i, _)| i);
        let PromptOutcome::Value(mut index) = select_option(
            "Provider (Enter for default, 5 for help)",
            &items,
            recommended,
        )?
        else {
            return Ok(None);
        };
        if index == 4 || (index == 2 && !signed_in) {
            eprintln!(
                "API keys use provider billing. Option 4 also supports keyless local models."
            );
            eprintln!(
                "Codex needs file-backed ChatGPT auth. Keychain-only logins cannot be read.\nOver SSH, run in another shell:\n  codex login status\n  codex login --device-auth"
            );
            let additional = [
                "Google Gemini",
                "Recheck Codex login",
                "Sign in with a browser",
                "Back",
            ]
            .map(|label| SelectItem::new(label, None));
            let default = usize::from(index == 2);
            match select_option("Additional options", &additional, default)? {
                PromptOutcome::Value(0) => index = 4,
                PromptOutcome::Value(2) => {
                    eprintln!("Waiting for ChatGPT browser sign-in...");
                    if providers[2].login(&mut io::stderr()).await.is_err() {
                        eprintln!("Sign-in failed.");
                    }
                    continue;
                }
                PromptOutcome::Value(1) => {
                    if !matches!(
                        providers[2].auth_kind(),
                        ProviderAuthKind::BrowserOAuth {
                            logged_in: true,
                            ..
                        }
                    ) {
                        eprintln!("No file-backed ChatGPT login found yet.");
                    }
                    continue;
                }
                PromptOutcome::Value(_) => continue,
                PromptOutcome::Cancelled => return Ok(None),
            }
        }
        if index == 2 {
            eprintln!("{SUBSCRIPTION}");
        }
        return Ok(providers.into_iter().zip(detections).nth(index));
    }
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

    // A pasted URL may include a key. Only echo it after validation.
    eprintln!("Enter a base or full Chat Completions URL (e.g. https://openrouter.ai/api/v1).");
    loop {
        match prompt_secret("URL (hidden until validated)").map_err(io_error)? {
            PromptOutcome::Cancelled => return Ok(PromptOutcome::Cancelled),
            PromptOutcome::Value(raw) => match provider.normalize_url(&raw) {
                Ok(normalized) => {
                    return Ok(PromptOutcome::Value(EndpointChoice {
                        url: Some(normalized),
                        profile_name: None,
                        detected_env: None,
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
                if !matches!(
                    prompt_confirm("Start browser sign-in?", false)?,
                    PromptOutcome::Value(true)
                ) {
                    return Ok(PromptOutcome::Cancelled);
                }
                eprintln!("Waiting for browser sign-in...");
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
            let default_env = default_env
                .or_else(|| provider.default_env_for_url(url.as_deref()))
                .or_else(|| {
                    provider
                        .needs_endpoint()
                        .then_some("OPENAI_COMPATIBLE_API_KEY")
                });
            let detected_env = detected_env.or_else(|| {
                default_env.filter(|key| ansi_frontend::model::providers::env_var_present(key))
            });
            let required = required
                || url
                    .as_deref()
                    .is_some_and(|url| !ansi_frontend::model::providers::is_loopback_url(url));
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
                    None,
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
                        PromptOutcome::Value(var)
                            if provider.needs_endpoint() && var == "OPENAI_API_KEY" =>
                        {
                            eprintln!(
                                "Use a dedicated variable such as OPENAI_COMPATIBLE_API_KEY."
                            );
                        }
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
