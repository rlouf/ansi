//! Lists, selects, renames, and deletes stored sessions.

mod inspection;

use std::io::{self, IsTerminal, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use chrono::Utc;
use clap::{ArgGroup, Args, Subcommand};
use serde_json::json;

use crate::store::journal::{
    SessionDeletion, SessionSummary, delete_session, inspect_session, list_sessions,
    rename_session, resolve_session, short_session_id, validate_session_name,
};

use self::inspection::render_session_inspection;
use super::args::SharedArgs;
use super::{
    CliError, DirectoryCreation, canonical_workspace, encode_cli_json, is_human_stderr,
    is_human_stdout, scoped_path, session_backend_error, session_store_path, usage_error,
};

#[derive(Debug, Args)]
pub(super) struct SessionsArgs {
    #[command(flatten)]
    scope: SessionCommandScope,
    #[arg(long, global = true, help = "Emit one versioned JSON document")]
    json: bool,
    #[command(subcommand)]
    command: Option<SessionsCommand>,
}

#[derive(Debug, Args)]
struct SessionCommandScope {
    #[arg(
        short = 'C',
        long,
        global = true,
        value_name = "PATH",
        help = "Select the workspace whose sessions are managed"
    )]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "Override the default $HOME/.ansi/sessions.sqlite store"
    )]
    session_store: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// Lists sessions in descending update order.
    List,
    #[command(
        about = "Inspect one stored session without entering the REPL",
        long_about = "Inspect a stored session without running a model. With no view option, this shows session metadata and its submitted turns. Select `--turn N` or `--last` to replay a turn. Add `--output` for captured shell-command output, or `--request` for the last prepared model request. Use `--events` for event-oriented pagination.",
        after_long_help = "Examples:\n  ansi sessions show NAME\n  ansi sessions show NAME --turn 2\n  ansi sessions show NAME --last\n  ansi sessions show NAME --turn 2 --output\n  ansi sessions show NAME --last --request\n  ansi sessions show NAME --events --after 100 --limit 25"
    )]
    Show(SessionShowArgs),
    /// Assigns a workspace-local name to a stored session.
    Rename(SessionRenameArgs),
    /// Removes a session namespace without deleting stored objects.
    Delete(SessionDeleteArgs),
}

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("turn_selector").args(["turn", "last"]).multiple(false)))]
struct SessionShowArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(
        long,
        value_name = "TURN",
        conflicts_with = "events",
        help = "Show one numbered submitted turn"
    )]
    turn: Option<u64>,
    #[arg(
        long,
        conflicts_with = "events",
        help = "Select the most recent submitted turn"
    )]
    last: bool,
    #[arg(
        long,
        requires = "turn_selector",
        conflicts_with_all = ["events", "request"],
        help = "Show captured shell-command output for the selected turn"
    )]
    output: bool,
    #[arg(
        long,
        conflicts_with = "events",
        help = "Show the last prepared model request, optionally within a selected turn"
    )]
    request: bool,
    #[arg(
        long,
        conflicts_with_all = ["turn", "last", "output", "request"],
        help = "List recorded events instead of the turn-oriented view"
    )]
    events: bool,
    #[arg(
        long,
        value_name = "EVENT",
        requires = "events",
        help = "Return events strictly after this event number"
    )]
    after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        requires = "events",
        help = "Limit the number of returned events"
    )]
    limit: Option<NonZeroUsize>,
}

#[derive(Debug, Args)]
struct SessionRenameArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(value_name = "NAME", help = "New workspace-local name")]
    name: String,
}

#[derive(Debug, Args)]
struct SessionDeleteArgs {
    #[arg(value_name = "SESSION", help = "Session ID, short ID, or name")]
    session: String,
    #[arg(long, help = "Skip interactive confirmation")]
    yes: bool,
}

/// Which stored session an interactive invocation asked for.
pub(super) enum SessionRequest {
    Fresh { name: Option<String> },
    Continue,
    Resume { query: String },
    Choose,
}

pub(super) enum ResolvedSessionRequest {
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
    let explicit_store = session_store.is_some();
    let path = session_store_path(session_store, DirectoryCreation::Preserve)?;
    if explicit_store && !path.exists() {
        return Err(CliError::Session {
            message: format!("session store {} does not exist", path.display()),
        });
    }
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
            rename_stored_session(&path, &workspace_root, session, &rename.name, json)?;
        }
        Some(SessionsCommand::Delete(delete)) => {
            let session = resolve_session_command_query(&summaries, &delete.session, json)?;
            if !delete.yes {
                if json || !io::stdin().is_terminal() {
                    return Err(usage_error(
                        "sessions delete requires --yes when confirmation cannot be requested",
                    ));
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

fn rename_stored_session(
    path: &Path,
    workspace_root: &Path,
    session: &SessionSummary,
    name: &str,
    json: bool,
) -> Result<(), CliError> {
    if session.name.as_deref() == Some(name) {
        if json {
            println!(
                "{}",
                encode_cli_json(&json!({
                    "schema": "ansi.session_rename.v1",
                    "id": session.id,
                    "old_name": session.name,
                    "name": name,
                }))?
            );
            return Ok(());
        }
        println!(
            "session {} is already named {name}",
            short_session_id(&session.id)
        );
        return Ok(());
    }
    rename_session(path, workspace_root, &session.id, name).map_err(session_backend_error)?;
    if json {
        println!(
            "{}",
            encode_cli_json(&json!({
                "schema": "ansi.session_rename.v1",
                "id": session.id,
                "old_name": session.name,
                "name": name,
            }))?
        );
        return Ok(());
    }
    println!("renamed {} to {name}", short_session_id(&session.id));
    if is_human_stdout() {
        println!(
            "\nNext steps:\n  Resume this session:  ansi --resume {name}\n  Inspect this session: ansi sessions show {name}"
        );
    }
    Ok(())
}

pub(super) fn resolve_session_request(
    path: Option<&Path>,
    workspace_root: &Path,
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
    path: Option<&Path>,
    workspace_root: &Path,
    name: &str,
) -> Result<(), CliError> {
    validate_session_name(name).map_err(session_backend_error)?;
    let Some(path) = path else {
        return Err(usage_error("named sessions require persistence"));
    };
    let summaries = list_sessions(path, workspace_root).map_err(session_backend_error)?;
    ensure_available_session_name(&summaries, name)
}

fn load_requested_sessions(
    path: Option<&Path>,
    workspace_root: &Path,
    machine_output: bool,
) -> Result<Vec<SessionSummary>, CliError> {
    let Some(path) = path else {
        return Err(usage_error("resuming requires session persistence"));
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
    usage_error(message)
}

fn session_query_guidance(error: CliError, machine_output: bool) -> CliError {
    let CliError::Usage { mut message } = error else {
        return error;
    };
    if !machine_output && is_human_stderr() {
        message.push_str("\n\nNext step:\n  List available sessions: ansi sessions list");
    }
    usage_error(message)
}

fn resolve_session_query<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, CliError> {
    resolve_session(summaries, query).map_err(|error| usage_error(error.to_string()))
}

fn resolve_session_command_query<'a>(
    summaries: &'a [SessionSummary],
    query: &str,
    json_output: bool,
) -> Result<&'a SessionSummary, CliError> {
    resolve_session_query(summaries, query)
        .map_err(|error| session_query_guidance(error, json_output))
}

fn ensure_available_session_name(summaries: &[SessionSummary], name: &str) -> Result<(), CliError> {
    for summary in summaries {
        let Some(existing) = &summary.name else {
            continue;
        };
        if existing.eq_ignore_ascii_case(name) {
            return Err(usage_error(format!(
                "session name {name} is already used by {}",
                summary.id
            )));
        }
    }
    Ok(())
}

fn choose_session(summaries: &[SessionSummary]) -> Result<SessionSummary, CliError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(usage_error(
            "--resume without a value requires a terminal; pass an ID or name",
        ));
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
    io::stdout().flush()?;
    let mut selection = String::new();
    io::stdin().read_line(&mut selection)?;
    let selection = selection.trim();
    if selection.is_empty() {
        let Some(summary) = summaries.first() else {
            return Err(usage_error("no stored sessions exist in this workspace"));
        };
        return Ok(summary.clone());
    }
    let Ok(index) = selection.parse::<usize>() else {
        return resolve_session_query(summaries, selection).cloned();
    };
    let Some(summary) = index.checked_sub(1).and_then(|index| summaries.get(index)) else {
        return Err(usage_error(format!(
            "invalid session selection {selection}"
        )));
    };
    Ok(summary.clone())
}

fn render_session_catalog(
    workspace_root: &Path,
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
        return Ok(());
    }
    println!(
        "deleted session namespace {} (0 objects deleted)",
        short_session_id(&deletion.id)
    );
    if is_human_stdout() {
        println!("\nNext step:\n  List remaining sessions: ansi sessions list");
    }
    Ok(())
}
