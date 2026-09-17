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
use crate::ui::render_inspection;
use crate::ui::terminal::{SessionRow, session_line};

use super::args::SharedArgs;
use super::{CliError, OutputFormat, io_error, session_backend_error, usage_error};

/// `ansi sessions`: list the workspace's sessions or replay one.
#[derive(Debug, Args)]
pub(super) struct SessionsArgs {
    #[command(subcommand)]
    pub(super) command: Option<SessionsCommand>,
    #[command(flatten)]
    pub(super) list: ListArgs,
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
#[derive(Debug, Args, Default)]
pub(super) struct ListArgs {
    #[arg(
        long,
        value_name = "SESSION",
        help = "List direct child sessions of this session"
    )]
    pub(super) children: Option<String>,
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
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let dispatch = open_dispatch(&database)?;
    let revisions = revision_store(&database);
    match args.command.unwrap_or(SessionsCommand::List(args.list)) {
        SessionsCommand::List(list) => {
            let projection = Projection::new(&dispatch);
            let all = list.children.is_some();
            let mut sessions = recorded_sessions(
                &projection,
                &revisions,
                if all { None } else { Some(&workspace) },
            )?;
            let delegations = crate::host::runtime_services::delegations(&dispatch)
                .map_err(session_backend_error)?;
            let mut setups =
                crate::host::runtime_services::incomplete_delegations(&dispatch, &delegations)
                    .map_err(session_backend_error)?;
            if let Some(parent) = &list.children {
                let mut parents = std::collections::BTreeSet::new();
                for session in &sessions {
                    parents.insert(session.id.clone());
                }
                for delegation in &delegations {
                    parents.insert(delegation.parent_session.clone());
                }
                for binding in projection
                    .shell_bindings()
                    .map_err(session_backend_error)?
                    .keys()
                {
                    parents.insert(binding.clone());
                }
                let parent = if parents.contains(parent) {
                    parent.clone()
                } else if sessions
                    .iter()
                    .any(|session| session.name.as_deref() == Some(parent))
                {
                    resolve_session(&sessions, parent)?
                } else {
                    let mut selected = None;
                    for candidate in parents {
                        if candidate.starts_with(parent) {
                            if selected.is_some() {
                                return Err(usage_error(
                                    "ambiguous parent session; use a longer prefix",
                                ));
                            }
                            selected = Some(candidate);
                        }
                    }
                    selected
                        .ok_or_else(|| usage_error(format!("unknown parent session {parent:?}")))?
                };
                setups.retain(|setup| setup["parent_session"] == parent);
                sessions.retain(|session| {
                    delegations.iter().any(|delegation| {
                        delegation.session_id == session.id && delegation.parent_session == parent
                    })
                });
            }
            if !all {
                let bindings = projection.shell_bindings().map_err(session_backend_error)?;
                setups.retain(|setup| {
                    setup["parent_session"].as_str().is_some_and(|parent| {
                        sessions.iter().any(|session| session.id == parent)
                            || bindings.get(parent) == Some(&workspace)
                    })
                });
            }
            list_sessions(
                &dispatch,
                sessions,
                setups,
                &workspace,
                OutputFormat::from_json_flag(list.json),
            )
        }
        SessionsCommand::Rename(rename) => {
            let sessions = workspace_sessions(&Projection::new(&dispatch), &revisions, &workspace)?;
            rename_session(&database, &sessions, &rename)
        }
        SessionsCommand::Show(show) => {
            let projection = Projection::new(&dispatch);
            show_session(&projection, &revisions, &workspace, &show)
        }
    }
}

fn list_sessions(
    dispatch: &Dispatch,
    mut sessions: Vec<SessionRow>,
    setups: Vec<Value>,
    workspace: &Path,
    format: OutputFormat,
) -> Result<u8, CliError> {
    let delegations =
        crate::host::runtime_services::delegations(dispatch).map_err(session_backend_error)?;
    for session in &mut sessions {
        if let Some(delegation) = delegations
            .iter()
            .find(|delegation| delegation.session_id == session.id)
        {
            session.preview.clone_from(&delegation.objective);
        }
    }
    sessions.sort_by_key(|row| std::cmp::Reverse(row.latest_cursor));
    match format {
        OutputFormat::Json => {
            let mut values = Vec::new();
            for session in &sessions {
                values.push(json!({
                    "id": session.id,
                    "name": session.name,
                    "agent": session.agent,
                    "turns": session.turns,
                    "preview": session.preview,
                    "depth": delegations.iter().find(|delegation| delegation.session_id == session.id).map(|delegation| delegation.depth),
                    "limits": delegations.iter().find(|delegation| delegation.session_id == session.id).map(|delegation| delegation.limits),
                    "workspace": delegations.iter().find(|delegation| delegation.session_id == session.id).map(|delegation| &delegation.workspace),
                    "objective": session.preview,
                    "parent_session": delegations.iter().find(|delegation| delegation.session_id == session.id).map(|delegation| &delegation.parent_session),
                    "status": crate::host::runtime_services::session_status(dispatch, &session.id, None).map_err(session_backend_error)?["status"],
                }));
            }
            values.extend(setups);
            println!("{}", serde_json::to_string(&values).map_err(io_error)?);
        }
        OutputFormat::Text => {
            if sessions.is_empty() && setups.is_empty() {
                println!("no sessions in {}", workspace.display());
                return Ok(0);
            }
            let mut stdout = io::stdout().lock();
            for setup in setups {
                writeln!(
                    stdout,
                    "{}  setup_failed  {}",
                    setup["id"].as_str().unwrap_or_default(),
                    setup["directory"].as_str().unwrap_or_default()
                )?;
            }
            for session in sessions {
                let status =
                    crate::host::runtime_services::session_status(dispatch, &session.id, None)
                        .map_err(session_backend_error)?;
                write!(
                    stdout,
                    "{}  {}",
                    session_line(&session),
                    status["status"].as_str().unwrap_or_default()
                )?;
                if let Some(delegation) = delegations
                    .iter()
                    .find(|delegation| delegation.session_id == session.id)
                {
                    write!(stdout, "  parent: {}", delegation.parent_session)?;
                }
                writeln!(stdout)?;
            }
        }
    }
    Ok(0)
}

/// Names a session through the serving runtime, which judges the name;
/// with no runtime serving, the name is appended to the database directly.
fn rename_session(
    database: &Path,
    sessions: &[SessionRow],
    args: &RenameArgs,
) -> Result<u8, CliError> {
    let session = resolve_session(sessions, &args.session)?;
    let name = validate_session_name(&args.name).map_err(session_backend_error)?;
    if let Some(socket) = super::session::served_socket(database)? {
        let backend = crate::host::Backend::attach(&socket).map_err(session_backend_error)?;
        backend
            .rename(&session, Some(&name))
            .map_err(|error| usage_error(error.to_string()))?;
    } else {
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
        let mut dispatch = Dispatch::open(database).map_err(session_backend_error)?;
        dispatch
            .append_trusted_event(session_name_event(&session, Some(&name), now_ms))
            .map_err(session_backend_error)?;
    }
    println!("session {session} named {name}");
    Ok(0)
}

fn show_session(
    projection: &Projection<'_>,
    revisions: &ProjectRevisionStore,
    workspace: &Path,
    show: &ShowArgs,
) -> Result<u8, CliError> {
    let exact = projection.first_turns().map_err(session_backend_error)?;
    let session = if exact.contains_key(&show.session) {
        show.session.clone()
    } else {
        let sessions = workspace_sessions(projection, revisions, workspace)?;
        resolve_session(&sessions, &show.session)?
    };
    let inspection = show_inspection(projection, &session, show)?;
    if show.json {
        let view = json!({"session": session, "view": inspection});
        println!("{}", serde_json::to_string(&view).map_err(io_error)?);
        return Ok(0);
    }
    println!("{}", render_inspection(&inspection));
    Ok(0)
}

pub(super) fn run_agents(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
    let workspace = shared.workspace()?;
    let project = Project::open(&workspace).map_err(session_backend_error)?;
    let revision = project.revision().map_err(session_backend_error)?;
    let status = revision.status();
    if format == OutputFormat::Json {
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
    let database = shared.database()?;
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

pub(super) fn run_queue(shared: SharedArgs, format: OutputFormat) -> Result<u8, CliError> {
    let database = shared.database()?;
    let dispatch = open_dispatch(&database)?;
    let projection = Projection::new(&dispatch);
    let mut items = dispatch.list_queue_items().map_err(session_backend_error)?;
    items.sort_by_key(QueueItem::input_cursor);
    if format == OutputFormat::Json {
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

fn workspace_sessions(
    projection: &Projection<'_>,
    revisions: &ProjectRevisionStore,
    workspace: &Path,
) -> Result<Vec<SessionRow>, CliError> {
    recorded_sessions(projection, revisions, Some(workspace))
}

fn recorded_sessions(
    projection: &Projection<'_>,
    revisions: &ProjectRevisionStore,
    workspace: Option<&Path>,
) -> Result<Vec<SessionRow>, CliError> {
    let mut rows = Vec::new();
    let mut names = projection.session_names().map_err(session_backend_error)?;
    for (session, first) in projection.first_turns().map_err(session_backend_error)? {
        let Some(revision_id) = first.project_revision() else {
            continue;
        };
        let revision = revisions.load(revision_id).map_err(session_backend_error)?;
        if workspace.is_some_and(|workspace| {
            !revision.is_some_and(|revision| revision.project_root() == workspace)
        }) {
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

/// Opens the store for inspection. Frontends only ever read it; the runtime
/// process holds the writable handle.
pub(super) fn open_dispatch(database: &Path) -> Result<Dispatch, CliError> {
    if !database.exists() {
        return Err(session_backend_error(format!(
            "runtime database {} does not exist; run ansi once to create it",
            database.display()
        )));
    }
    Dispatch::open_read_only(database).map_err(session_backend_error)
}

/// The store of project revisions kept beside `database`.
pub(super) fn revision_store(database: &Path) -> ProjectRevisionStore {
    ProjectRevisionStore::new(
        database
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("revisions"),
    )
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
    std::fs::canonicalize(path).map_err(|error| {
        io_error(format!(
            "could not resolve workspace {}: {error}",
            path.display()
        ))
    })
}
