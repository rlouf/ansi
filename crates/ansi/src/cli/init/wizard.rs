//! The same interview serves explicit setup and the first interactive prompt.
//! A draft stays in memory until the user chooses to save it.

mod connection;

use std::io;
use std::path::Path;

use ansi_frontend::model::{
    ModelProfileSummary, list_profiles,
    providers::{ModelFetchError, ModelProvider, ProfileDraft, ProviderCredentials, RemoteModel},
    save_local_profile, verify_draft,
};

use crate::cli::{CliError, host_check::Host, io_error, session_backend_error};
use crate::ui::terminal::{
    PromptOutcome, SelectItem, prompt_confirm, prompt_text, select_filterable, select_option,
};

enum Stop {
    Cancelled,
    Failed(CliError),
}

type Answer<T> = Result<T, Stop>;

fn ask<T>(prompt: io::Result<PromptOutcome<T>>) -> Answer<T> {
    match prompt {
        Ok(PromptOutcome::Value(value)) => Ok(value),
        Ok(PromptOutcome::Cancelled) => Err(Stop::Cancelled),
        Err(error) => Err(Stop::Failed(io_error(error))),
    }
}

fn menu<T: Copy>(title: &str, choices: &[(T, &str)]) -> Answer<T> {
    let items = choices
        .iter()
        .map(|(_, label)| SelectItem::new(*label, None))
        .collect::<Vec<_>>();
    let index = ask(select_option(title, &items, 0))?;
    Ok(choices[index].0)
}

pub(super) async fn run(
    workspace: &Path,
    inline: bool,
    no_verify: bool,
    no_default: bool,
) -> Result<u8, CliError> {
    match interview(workspace, inline, no_verify, no_default).await {
        Ok(code) => Ok(code),
        Err(Stop::Cancelled) => {
            eprintln!("\nCancelled. No model profile saved.");
            Ok(130)
        }
        Err(Stop::Failed(error)) => Err(error),
    }
}

fn check_host() -> Answer<bool> {
    eprintln!(
        "\nansi {}    {} / {}\n\n1  Check this computer",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    eprintln!("  By default, ansi runs tools in a Linux VM to isolate them from your host.\n");
    loop {
        let host = Host::inspect();
        for line in host.notes {
            eprintln!("  {line}");
        }
        if host.problems.is_empty() {
            return Ok(true);
        }
        for issue in host.problems {
            eprintln!("\n  {issue}");
        }
        eprintln!("\n  You can configure a model now and fix the host before starting a session.");
        if !ask(prompt_confirm("Recheck this computer?", false))? {
            return Ok(false);
        }
    }
}

async fn interview(
    workspace: &Path,
    inline: bool,
    no_verify: bool,
    no_default: bool,
) -> Answer<u8> {
    let host_ok = check_host()?;
    eprintln!("\n2  Choose a model\n  Checking local profiles, credentials and model servers…");
    let profiles = list_profiles(workspace).map_err(|_| {
        Stop::Failed(session_backend_error(
            "Check the model profiles in ansi.toml and ~/.ansi/models.toml.",
        ))
    })?;
    let active = profiles.iter().find(|p| p.default);
    let Some(provider) = connection::choose_provider(active).await? else {
        eprintln!("\nKept the current profile. No live check requested.");
        return Ok(finish(inline, host_ok, None));
    };
    let provider = provider.as_ref();
    let mut creds = connection::credentials(provider, None).await?;
    let mut model = choose_model(provider, &mut creds).await?;
    let suggested = provider.default_profile_name(creds.url.as_deref());
    let (mut name, mut replace) = profile_name(&profiles, suggested)?;
    let project_default = active.is_some_and(|p| p.source == "ansi.toml");
    let default = !no_default
        && (inline
            || active.is_none()
            || ask(prompt_confirm(
                "Set as your personal default?",
                !project_default,
            ))?);
    if project_default {
        eprintln!("  This project's ansi.toml keeps its own default.");
    }

    let mut check = Verification::Skipped;
    loop {
        let draft = provider.build_profile(&creds, model.clone(), name.clone(), default);
        match review(&draft, provider, no_verify, check)? {
            Action::Verify => {
                eprintln!("  Waiting for a test reply from {}…", draft.model);
                check = match verify_draft(&draft).await {
                    Ok(ms) => Verification::Verified(ms),
                    Err(_) => Verification::Failed,
                };
                continue;
            }
            Action::Save => {
                if replace
                    && !ask(prompt_confirm(
                        "Replace the existing personal profile?",
                        false,
                    ))?
                {
                    return Err(Stop::Cancelled);
                }
                save_local_profile(&draft).map_err(|_| Stop::Failed(session_backend_error(
                    "Could not save ~/.ansi/models.toml. Check the directory, permissions and profile syntax."
                )))?;
                eprintln!("\nSaved {name} in ~/.ansi/models.toml.");
                if !matches!(check, Verification::Verified(_)) {
                    eprintln!("Model access remains unverified.");
                }
                if let Some(var) = draft.api_key_env
                    && !ansi_frontend::model::providers::env_var_present(&var)
                {
                    eprintln!("Set {var} in your shell before starting a session.");
                    return Ok(u8::from(inline));
                }
                let explicit = (!default || project_default).then_some(name.as_str());
                return Ok(finish(inline, host_ok, explicit));
            }
            Action::Model => model = manual_model(Some(&model))?,
            Action::Key => connection::change_credentials(provider, &mut creds).await?,
            Action::Endpoint => {
                let old_name = provider.default_profile_name(creds.url.as_deref());
                creds = connection::credentials(provider, None).await?;
                model = choose_model(provider, &mut creds).await?;
                let suggested = provider.default_profile_name(creds.url.as_deref());
                if name == old_name && suggested != old_name {
                    (name, replace) = profile_name(&profiles, suggested)?;
                }
            }
            Action::Cancel => return Err(Stop::Cancelled),
        }
        check = Verification::Skipped;
    }
}

fn finish(inline: bool, host_ok: bool, explicit: Option<&str>) -> u8 {
    if !host_ok {
        eprintln!("Host setup is incomplete. After the fixes, run ansi init to recheck.");
        return u8::from(inline);
    }
    if inline {
        eprintln!("Continuing your session. Model requests use quota or credits.\n");
    } else if let Some(name) = explicit {
        eprintln!("Start with `ansi --model {}`.", shell_words::quote(name));
    } else {
        eprintln!("Start a session with `ansi`.");
    }
    0
}

fn profile_name(profiles: &[ModelProfileSummary], suggested: String) -> Answer<(String, bool)> {
    if !profiles.iter().any(|p| p.source != "auto-detected") {
        return Ok((suggested, false));
    }
    loop {
        let name = ask(prompt_text("Personal profile name", Some(&suggested)))?;
        if name.starts_with('-') || name.chars().any(char::is_control) {
            eprintln!("  Use a profile name without a leading dash or control characters.");
            continue;
        }
        if profiles
            .iter()
            .any(|p| p.source == "ansi.toml" && p.name == name)
        {
            eprintln!("  That name belongs to this project. Choose a different personal name.");
            continue;
        }
        let replace = profiles
            .iter()
            .any(|p| p.source == "~/.ansi/models.toml" && p.name == name);
        return Ok((name, replace));
    }
}

fn manual_model(default: Option<&str>) -> Answer<String> {
    loop {
        let id = ask(prompt_text("Model ID", default))?;
        if !id.is_empty() && !id.chars().any(char::is_control) {
            return Ok(id);
        }
        eprintln!("  Enter a model ID available to your account.");
    }
}

fn pick_model(mut models: Vec<RemoteModel>, fallback: Option<&str>) -> Answer<String> {
    models.retain(|m| !m.id.trim().is_empty() && !m.id.chars().any(char::is_control));
    if models.is_empty() {
        eprintln!("  The server listed no usable models. Enter an ID manually.");
        return manual_model(fallback);
    }
    let mut items: Vec<_> = models
        .iter()
        .map(|model| {
            let label = model
                .display_name
                .clone()
                .filter(|s| !s.chars().any(char::is_control));
            SelectItem::new(&model.id, label)
        })
        .collect();
    items.push(SelectItem::new("Enter a model ID manually", None).pinned());
    let index = ask(select_filterable("Model (newest first)", &items))?;
    match models.get(index) {
        Some(model) => Ok(model.id.clone()),
        None => manual_model(fallback),
    }
}

async fn choose_model(
    provider: &dyn ModelProvider,
    creds: &mut ProviderCredentials,
) -> Answer<String> {
    let fallback = provider.fallback_model();
    if !ask(prompt_confirm(
        "Fetch the model list from this provider?",
        fallback.is_none(),
    ))? {
        return manual_model(fallback);
    }
    loop {
        eprintln!("  Requesting the model catalog…");
        match provider.fetch_models(creds).await {
            Ok(models) => return pick_model(models, fallback),
            Err(ModelFetchError::Unauthorized(_)) => {
                eprintln!("  The provider rejected the credentials.")
            }
            Err(ModelFetchError::Unavailable(_)) => {
                eprintln!("  The model catalog is unavailable.")
            }
        }
        let mut choices = vec![
            (Action::Model, "Enter a model ID manually"),
            (Action::Key, "Change credentials"),
        ];
        if provider.needs_endpoint() {
            choices.push((Action::Endpoint, "Change the endpoint"));
        }
        choices.push((Action::Cancel, "Cancel"));
        match menu("Model catalog", &choices)? {
            Action::Model => return manual_model(fallback),
            Action::Key => connection::change_credentials(provider, creds).await?,
            Action::Endpoint => *creds = connection::credentials(provider, None).await?,
            _ => return Err(Stop::Cancelled),
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Save,
    Verify,
    Model,
    Key,
    Endpoint,
    Cancel,
}

#[derive(Clone, Copy)]
enum Verification {
    Skipped,
    Verified(u64),
    Failed,
}

fn review(
    draft: &ProfileDraft,
    provider: &dyn ModelProvider,
    no_verify: bool,
    check: Verification,
) -> Answer<Action> {
    let source = connection::source(provider, draft);
    let role = if draft.default {
        "personal default"
    } else {
        "named profile"
    };
    eprintln!(
        "\n3  Review\n\n  Profile       {} ({role})\n  Model         {}\n  Destination   {}\n  Credentials   {source}\n",
        draft.name,
        draft.model,
        draft.endpoint()
    );

    let mut choices = Vec::new();
    match check {
        Verification::Skipped => {
            choices.push((Action::Save, "Save without a live test"));
            if !no_verify {
                choices.push((
                    Action::Verify,
                    "Send one test request (uses quota or credits)",
                ));
            }
        }
        Verification::Verified(ms) => {
            eprintln!("  Model replied in {ms} ms.");
            choices.push((Action::Save, "Save verified profile"));
        }
        Verification::Failed => {
            eprintln!(
                "  No verified reply. Check the destination, credentials, model ID and quota."
            );
        }
    }
    choices.push((Action::Model, "Edit model ID"));
    if matches!(check, Verification::Failed) {
        choices.push((
            Action::Verify,
            "Retry the live request (uses quota or credits)",
        ));
    }
    choices.push((Action::Key, "Change credentials"));
    if provider.needs_endpoint() {
        choices.push((Action::Endpoint, "Change endpoint"));
    }
    if matches!(check, Verification::Failed) {
        choices.push((Action::Save, "Save unverified profile"));
    }
    choices.push((Action::Cancel, "Cancel without saving"));
    menu("Next step", &choices)
}
