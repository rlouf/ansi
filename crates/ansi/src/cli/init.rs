//! Dispatch project, scripted and guided model setup. First launch shares
//! the interactive wizard. Protocols and model discovery belong to the providers.

mod project;
mod wizard;

use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::path::Path;

use crate::cli::args::SharedArgs;
use crate::cli::{CliError, block_on, io_error, session_backend_error, usage_error};
use ansi_frontend::model::providers::{
    ModelFetchError, ProviderAuthKind, ProviderCredentials, all as all_providers,
    by_id as provider_by_id,
};
use ansi_frontend::model::{save_local_profile, verify_draft};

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
    block_on(wizard::run(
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
/// the session. A returned exit code stops launch on cancellation or a blocked host.
pub(super) fn run_inline_onboarding(workspace: &Path) -> Result<Option<u8>, CliError> {
    let exit = block_on(wizard::run(workspace, true, false, false))?;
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
                if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                    return Err(usage_error("Sign in with ChatGPT first using codex login --device-auth or interactive ansi init.".to_owned()));
                }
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
