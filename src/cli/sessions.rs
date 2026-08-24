mod inspection;

use self::inspection::render_session_inspection;
pub(super) use self::inspection::runtime_output_value;
use super::*;

enum ResolvedSessionRequest {
    Fresh { name: Option<String> },
    Resume { id: String },
}

pub(super) fn run_sessions(args: SessionsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let SessionsArgs {
        scope,
        json,
        command,
    } = args;
    let workspace = scoped_path(shared.workspace, scope.workspace, "--workspace")?;
    let session_store = scoped_path(shared.session_store, scope.session_store, "--session-store")?;
    let path = session_store_path(session_store, DirectoryCreation::Preserve)?;
    let workspace_root = canonical_workspace(workspace.as_deref())?;
    let summaries = list_sessions(&path, &workspace_root).map_err(session_backend_error)?;
    match command {
        Some(SessionsCommand::List) | None => {
            render_session_catalog(&workspace_root, &summaries, json)?;
        }
        Some(SessionsCommand::Show(show)) => {
            let session = resolve_session_command_query(&summaries, &show.session, json)?;
            let snapshot = inspect_session(&path, &workspace_root, &session.id)
                .map_err(session_backend_error)?;
            render_session_inspection(&workspace_root, &snapshot, &show, json)?;
        }
        Some(SessionsCommand::Rename(rename)) => {
            let session = resolve_session_command_query(&summaries, &rename.session, json)?;
            let old_name = session.name.clone();
            rename_session(&path, &workspace_root, &session.id, &rename.name)
                .map_err(session_backend_error)?;
            if json {
                println!(
                    "{}",
                    encode_cli_json(&json!({
                        "schema": "ansi.session_rename.v1",
                        "id": session.id,
                        "old_name": old_name,
                        "name": rename.name,
                    }))?
                );
            } else {
                println!(
                    "renamed {} to {}",
                    short_session_id(&session.id),
                    rename.name
                );
                if is_human_stdout() {
                    println!(
                        "\nNext steps:\n  Resume this session:  ansi --resume {}\n  Inspect this session: ansi sessions show {}",
                        rename.name, rename.name
                    );
                }
            }
        }
        Some(SessionsCommand::Delete(delete)) => {
            let session = resolve_session_command_query(&summaries, &delete.session, json)?;
            if !delete.yes {
                if json || !io::stdin().is_terminal() {
                    return Err(CliError::Usage {
                        message:
                            "sessions delete requires --yes when confirmation cannot be requested"
                                .to_owned(),
                    });
                }
                if !confirm_session_deletion(session)? {
                    return Ok(1);
                }
            }
            let deletion = delete_session(&path, &workspace_root, &session.id)
                .map_err(session_backend_error)?;
            render_session_deletion(&deletion, json)?;
        }
    }
    Ok(0)
}

fn resolve_session_request(
    path: Option<&std::path::Path>,
    workspace_root: &std::path::Path,
    request: SessionRequest,
    machine_output: bool,
) -> Result<ResolvedSessionRequest, CliError> {
    match request {
        SessionRequest::Fresh { name } => {
            if let Some(name) = &name {
                validate_new_session_name(path, workspace_root, name)?;
            }
            Ok(ResolvedSessionRequest::Fresh { name })
        }
        SessionRequest::Continue => {
            let summaries = load_requested_sessions(path, workspace_root, machine_output)?;
            let Some(summary) = summaries.first() else {
                return Err(no_sessions_error(machine_output));
            };
            Ok(ResolvedSessionRequest::Resume {
                id: summary.id.clone(),
            })
        }
        SessionRequest::Resume { query } => {
            let summaries = load_requested_sessions(path, workspace_root, machine_output)?;
            let summary = resolve_session_query(&summaries, &query)
                .map_err(|error| session_query_guidance(error, machine_output))?;
            Ok(ResolvedSessionRequest::Resume {
                id: summary.id.clone(),
            })
        }
        SessionRequest::Choose => {
            let summaries = load_requested_sessions(path, workspace_root, machine_output)?;
            let summary = choose_session(&summaries)?;
            Ok(ResolvedSessionRequest::Resume { id: summary.id })
        }
    }
}

fn validate_new_session_name(
    path: Option<&std::path::Path>,
    workspace_root: &std::path::Path,
    name: &str,
) -> Result<(), CliError> {
    validate_session_name(name).map_err(session_backend_error)?;
    let Some(path) = path else {
        return Err(CliError::Usage {
            message: "named sessions require persistence".to_owned(),
        });
    };
    let summaries = list_sessions(path, workspace_root).map_err(session_backend_error)?;
    ensure_available_session_name(&summaries, name)
}

fn load_requested_sessions(
    path: Option<&std::path::Path>,
    workspace_root: &std::path::Path,
    machine_output: bool,
) -> Result<Vec<SessionSummary>, CliError> {
    let Some(path) = path else {
        return Err(CliError::Usage {
            message: "resuming requires session persistence".to_owned(),
        });
    };
    let summaries = list_sessions(path, workspace_root).map_err(session_backend_error)?;
    if summaries.is_empty() {
        return Err(no_sessions_error(machine_output));
    }
    Ok(summaries)
}

fn no_sessions_error(machine_output: bool) -> CliError {
    let mut message = "no stored sessions exist in this workspace".to_owned();
    if !machine_output && is_human_stderr() {
        message.push_str(
            "\n\nNext steps:\n  Start an interactive session: ansi\n  Start a named session:       ansi --name NAME",
        );
    }
    CliError::Usage { message }
}

fn session_query_guidance(error: CliError, machine_output: bool) -> CliError {
    let CliError::Usage { mut message } = error else {
        return error;
    };
    if !machine_output && is_human_stderr() {
        message.push_str("\n\nNext step:\n  List available sessions: ansi sessions list");
    }
    CliError::Usage { message }
}

fn resolve_session_query<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, CliError> {
    resolve_session(summaries, query).map_err(|error| CliError::Usage {
        message: error.to_string(),
    })
}

fn resolve_session_command_query<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
    json_output: bool,
) -> Result<&'a SessionSummary, CliError> {
    resolve_session_query(summaries, query).map_err(|error| {
        let CliError::Usage { mut message } = error else {
            return error;
        };
        if !json_output && is_human_stderr() {
            message.push_str("\n\nNext step:\n  List available sessions: ansi sessions list");
        }
        CliError::Usage { message }
    })
}

fn ensure_available_session_name(summaries: &[SessionSummary], name: &str) -> Result<(), CliError> {
    for summary in summaries {
        let Some(existing) = &summary.name else {
            continue;
        };
        if existing.eq_ignore_ascii_case(name) {
            return Err(CliError::Usage {
                message: format!("session name {name} is already used by {}", summary.id),
            });
        }
    }
    Ok(())
}

fn choose_session(summaries: &[SessionSummary]) -> Result<SessionSummary, CliError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(CliError::Usage {
            message: "--resume without a value requires a terminal; pass an ID or name".to_owned(),
        });
    }
    println!("Select a session:\n");
    for (index, summary) in summaries.iter().enumerate() {
        println!(
            "  {}) {}",
            index.saturating_add(1),
            format_session_summary(summary)
        );
    }
    print!("\nSession [1]: ");
    io::stdout().flush().map_err(|error| CliError::Io {
        message: error.to_string(),
    })?;
    let mut selection = String::new();
    io::stdin()
        .read_line(&mut selection)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    let selection = selection.trim();
    if selection.is_empty() {
        let Some(summary) = summaries.first() else {
            return Err(CliError::Usage {
                message: "no stored sessions exist in this workspace".to_owned(),
            });
        };
        return Ok(summary.clone());
    }
    match selection.parse::<usize>() {
        Ok(index) => {
            let index = index.checked_sub(1);
            let Some(index) = index else {
                return Err(CliError::Usage {
                    message: format!("invalid session selection {selection}"),
                });
            };
            let Some(summary) = summaries.get(index) else {
                return Err(CliError::Usage {
                    message: format!("invalid session selection {selection}"),
                });
            };
            return Ok(summary.clone());
        }
        Err(_error) => {}
    }
    resolve_session_query(summaries, selection).cloned()
}

fn render_session_catalog(
    workspace_root: &std::path::Path,
    summaries: &[SessionSummary],
    json_output: bool,
) -> Result<(), CliError> {
    if json_output {
        let mut values = Vec::new();
        for summary in summaries {
            values.push(json!({
                "id": summary.id,
                "name": summary.name,
                "preview": summary.preview,
                "updated_at_millis": summary.updated_at_millis,
                "last_event": summary.last_event,
                "snapshot_state": snapshot_state(summary.checkpoint_count),
                "checkpoint_count": summary.checkpoint_count,
            }));
        }
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_catalog.v1",
                "workspace_root": workspace_root,
                "sessions": values,
            }))?
        );
        return Ok(());
    }
    if summaries.is_empty() {
        println!("No sessions in this workspace.");
        if is_human_stdout() {
            println!(
                "\nNext steps:\n  Start an interactive session: ansi\n  Start a named session:       ansi --name NAME"
            );
        }
        return Ok(());
    }
    for summary in summaries {
        println!("{}", format_session_summary(summary));
    }
    if is_human_stdout() {
        println!(
            "\nNext steps:\n  Resume a session:  ansi --resume NAME_OR_ID\n  Inspect a session: ansi sessions show NAME_OR_ID"
        );
    }
    Ok(())
}

fn format_session_summary(summary: &SessionSummary) -> String {
    let id = short_session_id(&summary.id);
    let age = format_session_age(summary.updated_at_millis);
    let mut description = match &summary.name {
        Some(name) => name.clone(),
        None => summary
            .preview
            .clone()
            .unwrap_or_else(|| "(untitled)".to_owned()),
    };
    match (&summary.name, &summary.preview) {
        (Some(_name), Some(preview)) if preview != &description => {
            description.push_str(" — ");
            description.push_str(preview);
        }
        (Some(_), Some(_)) | (Some(_), None) | (None, Some(_)) | (None, None) => {}
    }
    format!("{id:<8} {age:<12} {description}")
}

fn format_session_age(updated_at_millis: Option<i64>) -> String {
    let Some(updated_at_millis) = updated_at_millis else {
        return "unknown".to_owned();
    };
    let elapsed = Utc::now()
        .timestamp_millis()
        .saturating_sub(updated_at_millis)
        / 1_000;
    if elapsed < 60 {
        return "now".to_owned();
    }
    if elapsed < 3_600 {
        return format!("{}m ago", elapsed / 60);
    }
    if elapsed < 86_400 {
        return format!("{}h ago", elapsed / 3_600);
    }
    format!("{}d ago", elapsed / 86_400)
}

pub(super) fn canonical_workspace(path: Option<&std::path::Path>) -> Result<PathBuf, CliError> {
    let path = path.unwrap_or_else(|| std::path::Path::new("."));
    fs::canonicalize(path).map_err(|error| CliError::Io {
        message: format!("could not resolve workspace {}: {error}", path.display()),
    })
}

const fn snapshot_state(checkpoint_count: usize) -> &'static str {
    if checkpoint_count == 0 {
        "settled"
    } else {
        "unsettled"
    }
}

fn confirm_session_deletion(session: &SessionSummary) -> Result<bool, CliError> {
    let name = session.name.as_deref().unwrap_or("(unnamed)");
    let last_event = match session.last_event {
        Some(event) => event.to_string(),
        None => "none".to_owned(),
    };
    println!(
        "delete session {name} ({}, last event {last_event})\n\
         This removes only its namespace; content-addressed objects are retained.",
        short_session_id(&session.id),
    );
    print!("Continue? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let answer = answer.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

fn render_session_deletion(deletion: &SessionDeletion, json_output: bool) -> Result<(), CliError> {
    if json_output {
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_deletion.v1",
                "id": deletion.id,
                "name": deletion.name,
                "last_event": deletion.last_event,
                "objects_deleted": 0,
            }))?
        );
    } else {
        println!(
            "deleted session namespace {} (0 objects deleted)",
            short_session_id(&deletion.id)
        );
        if is_human_stdout() {
            println!("\nNext step:\n  List remaining sessions: ansi sessions list");
        }
    }
    Ok(())
}

fn empty_marker(value: &str) -> &str {
    if value.is_empty() { "<empty>" } else { value }
}

pub(super) fn usage_error(message: impl Into<String>) -> CliError {
    CliError::Usage {
        message: message.into(),
    }
}

pub(super) fn session_backend_error(error: impl std::fmt::Display) -> CliError {
    CliError::Session {
        message: error.to_string(),
    }
}

pub(super) fn encode_cli_json(value: &impl serde::Serialize) -> Result<String, CliError> {
    serde_json::to_string(value).map_err(|error| CliError::Io {
        message: format!("could not encode JSON output: {error}"),
    })
}

pub(super) fn run_session(
    args: CliSessionArgs,
    harness: Harness,
    shared: SharedArgs,
) -> Result<u8, CliError> {
    let CliSessionArgs {
        prompt,
        model,
        max_steps,
        environment_discovery,
        discovery,
        persistence,
        jsonl,
    } = args;
    let harness = if environment_discovery {
        harness
    } else {
        harness.with_environment_discovery(false)
    };
    if persistence.ephemeral && shared.session_store.is_some() {
        return Err(usage_error("--ephemeral conflicts with --session-store"));
    }
    let prompt = one_shot_prompt(prompt)?;
    let (session_store, session_request) = persistence.resolve(shared.session_store)?;
    let model = model.resolve()?;
    let workspace = shared.workspace.unwrap_or_else(|| PathBuf::from("."));
    let skills = discovery.selector()?;
    let factory_skills = skills.clone();
    let factory_skill_dirs = discovery.skill_dirs.clone();
    let session =
        harness.session_with_skills(&workspace, model.profile(), skills, discovery.skill_dirs)?;
    let workspace_root = session.workspace_root().to_path_buf();
    let selection = resolve_session_request(
        session_store.as_deref(),
        &workspace_root,
        session_request,
        jsonl,
    )?;
    let mut announce_created_session = if session_store.is_some() {
        match &selection {
            ResolvedSessionRequest::Fresh { name: _name } => true,
            ResolvedSessionRequest::Resume { id: _id } => false,
        }
    } else {
        false
    };
    let header = format!(
        "{} · {}",
        session.workspace_root().display(),
        model.model_name()
    );
    let agent = model.interactive_agent(session);
    let factory_model = model.clone();
    let step_budget = match max_steps {
        Some(limit) => StepBudget::Limited(limit),
        None => StepBudget::Unlimited,
    };
    let backend = Interpreter::with_session_factory(agent, step_budget, move || {
        let session = harness
            .session_with_skills(
                &workspace_root,
                factory_model.profile(),
                factory_skills.clone(),
                factory_skill_dirs.clone(),
            )
            .map_err(|error| error.to_string())?;
        Ok(factory_model.interactive_agent(session))
    })
    .with_host(TerminalHost::new());
    let mut backend = match session_store {
        Some(path) => match selection {
            ResolvedSessionRequest::Fresh { name: Some(name) } => {
                Ok(backend.with_fresh_named_session_store(path, name))
            }
            ResolvedSessionRequest::Fresh { name: None } => {
                Ok(backend.with_fresh_session_store(path))
            }
            ResolvedSessionRequest::Resume { id } => backend.with_named_session_store(path, id),
        }
        .map_err(session_backend_error)?,
        None => backend,
    };
    let _signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, backend.cancellation_flag())
            .map_err(|error| CliError::Io {
                message: format!("could not install cancellation handler: {error}"),
            })?;
    let mut session = ReplSession::new(header, backend.session_display_name(), backend.next_turn());
    let mut output = CliOutput::new(session.next_turn(), jsonl);

    if let Some(prompt) = prompt {
        let display_prompt = prompt.clone();
        if output.is_human() {
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{}\n", session.display_header())?;
            writeln!(stdout, "{} │ {display_prompt}", session.next_turn())?;
            stdout.flush()?;
        }
        let action = submit_interpreter_request(
            &mut backend,
            InterpreterRequest::Text(prompt),
            Some(session.next_turn()),
            session.next_turn(),
            &mut output,
        )?;
        session.set_next_turn(backend.next_turn());
        let exit_code = match &action {
            Ok(InterpreterOutcome::Continue) => 0,
            Ok(InterpreterOutcome::SessionChanged(_name)) => 0,
            Err(_error) => 1,
        };
        output.finish()?;
        let created = match &action {
            Ok(InterpreterOutcome::Continue) => true,
            Ok(InterpreterOutcome::SessionChanged(_name)) => false,
            Err(_error) => false,
        };
        if announce_created_session && created && output.is_human() {
            render_created_session_guidance(backend.session_name(), backend.session_display_name());
        }
        return Ok(exit_code);
    }

    let mut terminal = TerminalRepl::with_skill_names(&backend.skill_names());

    loop {
        let event = terminal
            .read_event(&session)
            .map_err(|error| CliError::Io {
                message: error.to_string(),
            })?;
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                let input = submission.into_input();
                let request = match input.into_action() {
                    LineAction::Quit => break,
                    LineAction::ShowHelp(help) => {
                        output.begin_submission(
                            turn.unwrap_or(session.next_turn()),
                            PresentationMode::Detailed,
                        )?;
                        output.render(&InterpreterEvent::Notice(help))?;
                        output.finish_turn(TurnCompletion::Succeeded)?;
                        continue;
                    }
                    LineAction::Submit(request) => request,
                };
                let action = submit_interpreter_request(
                    &mut backend,
                    request,
                    turn,
                    session.next_turn(),
                    &mut output,
                )?;
                session.set_next_turn(backend.next_turn());
                match &action {
                    Ok(InterpreterOutcome::Continue) => {}
                    Ok(InterpreterOutcome::SessionChanged(_name)) => {
                        session.set_session_name(backend.session_display_name());
                    }
                    Err(_error) => {}
                }
                if announce_created_session && output.is_human() {
                    let created = match &action {
                        Ok(InterpreterOutcome::Continue) => true,
                        Ok(InterpreterOutcome::SessionChanged(_name)) => {
                            announce_created_session = false;
                            false
                        }
                        Err(_error) => false,
                    };
                    if created {
                        render_created_session_guidance(
                            backend.session_name(),
                            backend.session_display_name(),
                        );
                        announce_created_session = false;
                    }
                }
            }
            ReplEvent::InputCancelled => {}
            ReplEvent::CancelRequested => {
                backend.cancel();
                output.render(&InterpreterEvent::Status(
                    "cancellation requested".to_owned(),
                ))?;
            }
            ReplEvent::QuitRequested => break,
            ReplEvent::ParseError(error) => {
                output.render(&InterpreterEvent::Error(error.to_string()))?;
            }
        }
    }
    output.finish()?;
    Ok(0)
}

fn render_created_session_guidance(id: &str, display_name: &str) {
    let short_id = short_session_id(id);
    let query = if display_name == id {
        shell_words::join([short_id.as_str()])
    } else {
        shell_words::join([display_name])
    };
    if display_name == id {
        println!("\nSession saved as {short_id}.");
    } else {
        println!("\nSession saved as {display_name} ({short_id}).");
    }
    println!(
        "\nNext steps:\n  Resume it:  ansi --resume {query}\n  Inspect it: ansi sessions show {query}"
    );
}
