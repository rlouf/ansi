//! Reads the runtime database without running a model: sessions, agents,
//! events, and the queue.
//!
//! Every command here opens the shared database read-only through the same
//! projection the REPL uses, so what `ansi sessions show` prints is what the
//! person saw in the REPL.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use ansi_dispatch::{Dispatch, QueueItem};
use ansi_journal::EventFilter;
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::host::{
    Project, ProjectRevisionStore, Projection, session_name_event, validate_session_name,
};
use crate::interpreter::InterpreterInspection;
use crate::ui::line::render_inspection;

use super::args::SharedArgs;
use super::{CliError, session_backend_error, usage_error};

/// `ansi sessions`: list the workspace's sessions or replay one.
#[derive(Debug, Args)]
pub(super) struct SessionsArgs {
    #[command(subcommand)]
    pub(super) command: SessionsCommand,
}

#[derive(Debug, Subcommand)]
pub(super) enum SessionsCommand {
    #[command(about = "List the sessions of this workspace, most recent first")]
    List(ListArgs),
    #[command(about = "Replay one session's turns from the journal")]
    Show(ShowArgs),
    #[command(about = "Name a session so it can be resumed by name")]
    Rename(RenameArgs),
}

/// `ansi sessions rename`: give one session a name.
#[derive(Debug, Args)]
pub(super) struct RenameArgs {
    #[arg(value_name = "SESSION", help = "Session id, name, or unique id prefix")]
    pub(super) session: String,
    #[arg(value_name = "NAME", help = "The new name")]
    pub(super) name: String,
}

/// `ansi sessions list` output selection.
#[derive(Debug, Args)]
pub(super) struct ListArgs {
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

/// `ansi sessions show`: one session, one turn, or one turn's request or output.
#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("selection").args(["turn", "last"]))]
pub(super) struct ShowArgs {
    #[arg(value_name = "SESSION", help = "Session id, name, or unique id prefix")]
    pub(super) session: String,
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "last",
        help = "Show one numbered submitted turn"
    )]
    pub(super) turn: Option<u64>,
    #[arg(long, help = "Select the most recent submitted turn")]
    pub(super) last: bool,
    #[arg(
        long,
        requires = "selection",
        conflicts_with = "request",
        help = "Show captured shell-command output for the selected turn"
    )]
    pub(super) output: bool,
    #[arg(
        long,
        requires = "selection",
        help = "Show the last model request the selected turn sent"
    )]
    pub(super) request: bool,
    #[arg(long, help_heading = "Output", help = "Print JSON instead of text")]
    pub(super) json: bool,
}

/// `ansi events`: list journal events.
#[derive(Debug, Args)]
pub(super) struct EventsArgs {
    #[arg(
        long = "type",
        value_name = "TYPE",
        help = "Keep events of exactly this type"
    )]
    pub(super) event_type: Option<String>,
    #[arg(long, value_name = "SESSION", help = "Keep events on this session")]
    pub(super) session: Option<String>,
    #[arg(
        long,
        value_name = "CURSOR",
        help = "Keep events strictly after this cursor"
    )]
    pub(super) after: Option<u64>,
    #[arg(
        long,
        value_name = "N",
        default_value = "50",
        help = "Limit the number of events"
    )]
    pub(super) limit: usize,
}

pub(super) fn run_sessions(args: SessionsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = database_path(shared.session_store)?;
    let workspace = canonical_workspace(shared.workspace.as_deref())?;
    let dispatch = open_dispatch(&database)?;
    let projection = Projection::new(&dispatch);
    let revisions = ProjectRevisionStore::new(
        database
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("revisions"),
    );
    match args.command {
        SessionsCommand::List(list) => {
            let mut sessions = workspace_sessions(&projection, &revisions, &workspace)?;
            sessions.sort_by_key(|row| std::cmp::Reverse(row.latest_cursor));
            if list.json {
                let mut values = Vec::new();
                for session in &sessions {
                    values.push(json!({
                        "id": session.id,
                        "name": session.name,
                        "agent": session.agent,
                        "turns": session.turns,
                        "preview": session.preview,
                    }));
                }
                println!("{}", serde_json::to_string(&values).map_err(io_error)?);
                return Ok(0);
            }
            if sessions.is_empty() {
                println!("no sessions in {}", workspace.display());
                return Ok(0);
            }
            let mut stdout = io::stdout().lock();
            for session in sessions {
                writeln!(stdout, "{}", session_line(&session))?;
            }
            Ok(0)
        }
        SessionsCommand::Rename(rename) => {
            let sessions = workspace_sessions(&projection, &revisions, &workspace)?;
            let session = resolve_session(&sessions, &rename.session)?;
            let name = validate_session_name(&rename.name).map_err(session_backend_error)?;
            let taken = sessions
                .iter()
                .any(|row| row.id != session && row.name.as_deref() == Some(name.as_str()));
            if taken {
                return Err(usage_error(format!(
                    "session name {name} is already in use"
                )));
            }
            let now_ms = i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(io_error)?
                    .as_millis(),
            )
            .unwrap_or(i64::MAX);
            let mut dispatch = dispatch;
            dispatch
                .append_trusted_event(session_name_event(&session, Some(&name), now_ms))
                .map_err(session_backend_error)?;
            println!("session {session} named {name}");
            Ok(0)
        }
        SessionsCommand::Show(show) => {
            let exact = projection.first_turns().map_err(session_backend_error)?;
            let session = if exact.contains_key(&show.session) {
                show.session.clone()
            } else {
                let sessions = workspace_sessions(&projection, &revisions, &workspace)?;
                resolve_session(&sessions, &show.session)?
            };
            let inspection = show_inspection(&projection, &session, &show)?;
            if show.json {
                let view = json!({"session": session, "view": inspection});
                println!("{}", serde_json::to_string(&view).map_err(io_error)?);
                return Ok(0);
            }
            println!("{}", render_inspection(&inspection));
            Ok(0)
        }
    }
}

pub(super) fn run_agents(shared: SharedArgs, json: bool) -> Result<u8, CliError> {
    let workspace = canonical_workspace(shared.workspace.as_deref())?;
    let project = Project::open(&workspace).map_err(session_backend_error)?;
    let revision = project.revision().map_err(session_backend_error)?;
    let status = revision.status();
    if json {
        println!("{}", serde_json::to_string(&status).map_err(io_error)?);
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "revision {}", status.revision_id)?;
    for agent in status.agents {
        let schedules = match agent.schedule_count {
            0 => String::new(),
            1 => "  1 schedule".to_owned(),
            count => format!("  {count} schedules"),
        };
        writeln!(stdout, "{}  {}{schedules}", agent.slug, agent.description)?;
    }
    Ok(0)
}

pub(super) fn run_events(args: EventsArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = database_path(shared.session_store)?;
    let dispatch = open_dispatch(&database)?;
    let events = dispatch
        .list_events(&EventFilter {
            event_type: args.event_type,
            session_id: args.session,
            after_cursor: args.after,
            limit: Some(args.limit),
            ..EventFilter::default()
        })
        .map_err(session_backend_error)?;
    let mut stdout = io::stdout().lock();
    for event in events {
        writeln!(
            stdout,
            "{}",
            serde_json::to_string(&event).map_err(io_error)?
        )?;
    }
    Ok(0)
}

pub(super) fn run_queue(shared: SharedArgs, json: bool) -> Result<u8, CliError> {
    let database = database_path(shared.session_store)?;
    let dispatch = open_dispatch(&database)?;
    let projection = Projection::new(&dispatch);
    let mut items = dispatch.list_queue_items().map_err(session_backend_error)?;
    items.sort_by_key(QueueItem::input_cursor);
    if json {
        let mut values = Vec::new();
        for item in &items {
            values.push(queue_item_value(item, &projection)?);
        }
        println!("{}", serde_json::to_string(&values).map_err(io_error)?);
        return Ok(0);
    }
    if items.is_empty() {
        println!("the queue is empty");
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    for item in &items {
        let value = queue_item_value(item, &projection)?;
        writeln!(
            stdout,
            "{}  {}  {}  {}  {}",
            value["id"].as_str().unwrap_or_default(),
            value["status"].as_str().unwrap_or_default(),
            value["agent"].as_str().unwrap_or_default(),
            value["session"].as_str().unwrap_or_default(),
            value["input"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default()
        )?;
    }
    Ok(0)
}

fn queue_item_value(item: &QueueItem, projection: &Projection<'_>) -> Result<Value, CliError> {
    Ok(json!({
        "id": item.id().as_str(),
        "status": item.status().to_string(),
        "agent": item.target_agent(),
        "session": item.session_id().map(|session| session.as_str()),
        "event": item.event_id(),
        "input": projection.turn_input(item).map_err(session_backend_error)?,
    }))
}

/// One session of the selected workspace, as `sessions list` shows it.
#[derive(Clone, Debug)]
pub(super) struct SessionRow {
    id: String,
    name: Option<String>,
    agent: String,
    turns: usize,
    preview: String,
    latest_cursor: u64,
}

fn session_line(session: &SessionRow) -> String {
    let turns = if session.turns == 1 { "turn" } else { "turns" };
    let label = match &session.name {
        Some(name) => format!("{name}  {}", session.id),
        None => session.id.clone(),
    };
    format!(
        "{label}  {}  {} {turns}  {}",
        session.agent,
        session.turns,
        session.preview.lines().next().unwrap_or_default()
    )
}

/// Lists the workspace's sessions, most recent first, for `--choose`.
///
/// # Errors
///
/// Returns [`CliError`] when the database cannot be read.
pub(super) fn recent_sessions(
    database: &Path,
    workspace: &Path,
) -> Result<Vec<SessionRow>, CliError> {
    if !database.exists() {
        return Ok(Vec::new());
    }
    let dispatch = open_dispatch(database)?;
    let projection = Projection::new(&dispatch);
    let revisions = ProjectRevisionStore::new(
        database
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("revisions"),
    );
    let mut sessions = workspace_sessions(&projection, &revisions, workspace)?;
    sessions.sort_by_key(|row| std::cmp::Reverse(row.latest_cursor));
    Ok(sessions)
}

/// Asks the person to pick one of the sessions by number or by any selector
/// `--resume` accepts, and returns that session's id.
///
/// # Errors
///
/// Returns [`CliError`] when there is nothing to choose from, the input
/// cannot be read, or the answer names no session.
pub(super) fn choose_session(
    sessions: &[SessionRow],
    input: &mut dyn io::BufRead,
    output: &mut dyn io::Write,
) -> Result<String, CliError> {
    if sessions.is_empty() {
        return Err(usage_error(
            "no sessions exist in this workspace yet; run ansi without --choose to start one",
        ));
    }
    writeln!(output, "Select a session:\n")?;
    for (index, session) in sessions.iter().enumerate() {
        writeln!(output, "  {}) {}", index + 1, session_line(session))?;
    }
    write!(output, "\nSession [1]: ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    let answer = answer.trim();
    if answer.is_empty() {
        return Ok(sessions[0].id.clone());
    }
    if let Ok(number) = answer.parse::<usize>() {
        return match number.checked_sub(1).and_then(|index| sessions.get(index)) {
            Some(session) => Ok(session.id.clone()),
            None => Err(usage_error(format!("invalid session selection {answer}"))),
        };
    }
    resolve_session(sessions, answer)
}

fn workspace_sessions(
    projection: &Projection<'_>,
    revisions: &ProjectRevisionStore,
    workspace: &Path,
) -> Result<Vec<SessionRow>, CliError> {
    let mut rows = Vec::new();
    let mut names = projection.session_names().map_err(session_backend_error)?;
    for (session, first) in projection.first_turns().map_err(session_backend_error)? {
        let Some(revision_id) = first.project_revision() else {
            continue;
        };
        let revision = revisions.load(revision_id).map_err(session_backend_error)?;
        if !revision.is_some_and(|revision| revision.project_root() == workspace) {
            continue;
        }
        rows.push(SessionRow {
            name: names.remove(&session),
            id: session.clone(),
            agent: first.target_agent().to_owned(),
            turns: projection
                .turns(&session)
                .map_err(session_backend_error)?
                .len(),
            preview: projection
                .turn_input(&first)
                .map_err(session_backend_error)?,
            latest_cursor: projection
                .latest_cursor(&session)
                .map_err(session_backend_error)?,
        });
    }
    Ok(rows)
}

fn resolve_session(sessions: &[SessionRow], selector: &str) -> Result<String, CliError> {
    let selector = selector.trim();
    let mut named = Vec::new();
    let mut prefixed = Vec::new();
    for session in sessions {
        if session.id == selector {
            return Ok(session.id.clone());
        }
        if session.name.as_deref() == Some(selector) {
            named.push(session.id.clone());
        }
        if session.id.starts_with(selector) {
            prefixed.push(session.id.clone());
        }
    }
    let matches = if named.is_empty() { prefixed } else { named };
    match matches.as_slice() {
        [session] => Ok(session.clone()),
        [] => Err(usage_error(format!(
            "session {selector} does not exist in this workspace"
        ))),
        _several => Err(usage_error(format!("session {selector} is ambiguous"))),
    }
}

fn show_inspection(
    projection: &Projection<'_>,
    session: &str,
    show: &ShowArgs,
) -> Result<InterpreterInspection, CliError> {
    let turns = projection.turns(session).map_err(session_backend_error)?;
    let selected = if show.last {
        match turns.len() {
            0 => return Err(usage_error("the session has no turns")),
            count => Some(u64::try_from(count).unwrap_or(u64::MAX)),
        }
    } else {
        show.turn
    };
    let Some(number) = selected else {
        let history = projection.history(session).map_err(session_backend_error)?;
        return Ok(InterpreterInspection::History(history));
    };
    if show.output {
        let output = projection
            .command_output(session, number)
            .map_err(session_backend_error)?;
        let Some(output) = output else {
            return Err(usage_error(format!("turn {number} does not exist")));
        };
        return Ok(InterpreterInspection::CommandOutput(Box::new(output)));
    }
    if show.request {
        let request = projection
            .request(session, number, "", "")
            .map_err(session_backend_error)?;
        let Some(request) = request else {
            return Err(usage_error(format!("turn {number} has no model request")));
        };
        return Ok(InterpreterInspection::Request(Box::new(request)));
    }
    let turn = projection
        .turn_inspection(session, number)
        .map_err(session_backend_error)?;
    let Some(turn) = turn else {
        return Err(usage_error(format!("turn {number} does not exist")));
    };
    Ok(InterpreterInspection::Turn(Box::new(turn)))
}

fn open_dispatch(database: &Path) -> Result<Dispatch, CliError> {
    if !database.exists() {
        return Err(CliError::Session {
            message: format!(
                "runtime database {} does not exist; run ansi once to create it",
                database.display()
            ),
        });
    }
    Dispatch::open(database).map_err(session_backend_error)
}

pub(super) fn database_path(explicit: Option<PathBuf>) -> Result<PathBuf, CliError> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("ANSI_SESSION_STORE") {
        return Ok(PathBuf::from(path));
    }
    let Some(home) = std::env::var_os("HOME") else {
        return Err(usage_error(
            "HOME is not set; pass --session-store to choose the runtime database",
        ));
    };
    Ok(PathBuf::from(home).join(".ansi").join("ansi.sqlite"))
}

pub(super) fn canonical_workspace(path: Option<&Path>) -> Result<PathBuf, CliError> {
    let path = path.unwrap_or_else(|| Path::new("."));
    std::fs::canonicalize(path).map_err(|error| CliError::Io {
        message: format!("could not resolve workspace {}: {error}", path.display()),
    })
}

fn io_error(error: impl std::fmt::Display) -> CliError {
    CliError::Io {
        message: error.to_string(),
    }
}

pub(super) fn job_candidates(
    database: &Path,
) -> Result<Vec<(String, String)>, ansi_dispatch::DispatchError> {
    let dispatch = Dispatch::open_read_only(database)?;
    let mut candidates = Vec::new();
    for job in crate::host::runtime_services::job_contexts(&dispatch)? {
        let status = crate::host::runtime_services::job_status(&dispatch, &job)?;
        let status = status["status"].as_str().unwrap_or("unknown");
        let mut description = format!("{status} — ");
        for character in job.objective.chars().take(160) {
            description.push(if character.is_control() {
                ' '
            } else {
                character
            });
        }
        candidates.push((job.id, description));
        if candidates.len() == 512 {
            break;
        }
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, name: Option<&str>) -> SessionRow {
        SessionRow {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            agent: "interactive".to_owned(),
            turns: 1,
            preview: "hello".to_owned(),
            latest_cursor: 0,
        }
    }

    fn choose(sessions: &[SessionRow], answer: &str) -> Result<String, String> {
        let mut input = io::Cursor::new(answer.as_bytes().to_vec());
        let mut output = Vec::new();
        choose_session(sessions, &mut input, &mut output).map_err(|error| error.to_string())
    }

    #[test]
    fn choosing_accepts_a_number_a_name_a_prefix_or_the_default() {
        let sessions = [
            row("session-aaaa", Some("auth fix")),
            row("session-bbbb", None),
        ];
        assert_eq!(choose(&sessions, "\n").unwrap(), "session-aaaa");
        assert_eq!(choose(&sessions, "2\n").unwrap(), "session-bbbb");
        assert_eq!(choose(&sessions, "auth fix\n").unwrap(), "session-aaaa");
        assert_eq!(choose(&sessions, "session-b\n").unwrap(), "session-bbbb");
        assert!(
            choose(&sessions, "3\n")
                .unwrap_err()
                .contains("invalid session selection 3")
        );
        assert!(
            choose(&sessions, "nope\n")
                .unwrap_err()
                .contains("does not exist")
        );
        assert!(
            choose(&[], "1\n")
                .unwrap_err()
                .contains("no sessions exist")
        );
    }

    #[test]
    fn the_menu_numbers_sessions_and_shows_their_names() {
        let sessions = [row("session-aaaa", Some("auth fix"))];
        let mut input = io::Cursor::new(b"1\n".to_vec());
        let mut output = Vec::new();
        choose_session(&sessions, &mut input, &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("  1) auth fix  session-aaaa  interactive  1 turn  hello"));
        assert!(output.ends_with("Session [1]: "));
    }
}
