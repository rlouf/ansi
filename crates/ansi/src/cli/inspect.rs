//! Reads and maintains the runtime database without running a model:
//! sessions, journal export/import, and the queue.
//!
//! Every command here opens the shared database read-only through the same
//! projection the REPL uses, so what `ansi show` prints is what the
//! person saw in the REPL.

use std::io::{self, BufWriter, Write as _};
use std::path::Path;

use ansi_dispatch::{Dispatch, QueueItem, Wait, WaitMode};

use serde_json::{Value, json};

use crate::interpreter::InterpreterInspection;
use crate::ui::terminal::{SessionRow, SessionTableRow, format_session_table};
use crate::ui::{OutputStyle, render_inspection};
use ansi_frontend::{ProjectRevisionStore, Projection, Selection, validate_session_name};

use super::args::SharedArgs;
use super::{CliError, OutputFormat, io_error, session_backend_error, usage_error};

pub(super) use ansi_cli::cli::inspect::*;
pub(super) fn run_ls(list: ListArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let dispatch = open_dispatch(&database)?;
    let revisions = revision_store(&database);
    let projection = Projection::new(&dispatch);
    let all = list.all || list.children.is_some();
    let mut sessions = recorded_sessions(
        &projection,
        &revisions,
        if all { None } else { Some(&workspace) },
    )?;
    let delegations =
        ansi_frontend::runtime_services::delegations(&dispatch).map_err(session_backend_error)?;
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
                        return Err(usage_error("ambiguous parent session; use a longer prefix"));
                    }
                    selected = Some(candidate);
                }
            }
            selected.ok_or_else(|| usage_error(format!("unknown parent session {parent:?}")))?
        };
        sessions.retain(|session| {
            delegations.iter().any(|delegation| {
                delegation.session_id == session.id && delegation.parent_session == parent
            })
        });
    }
    list_sessions(
        &dispatch,
        sessions,
        &workspace,
        OutputFormat::from_json_flag(list.json),
    )
}

pub(super) fn run_rename(rename: RenameArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let dispatch = open_dispatch(&database)?;
    let revisions = revision_store(&database);
    let sessions = workspace_sessions(&Projection::new(&dispatch), &revisions, &workspace)?;
    rename_session(&database, &workspace, &sessions, &rename)
}

pub(super) fn run_show(show: ShowArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let dispatch = open_dispatch(&database)?;
    let revisions = revision_store(&database);
    let projection = Projection::new(&dispatch);
    show_session(&dispatch, &projection, &revisions, &workspace, &show)
}

/// Says in a few words what a parked session is waiting on.
fn waiting_on(wait: &Wait) -> String {
    let arms: Vec<String> = wait
        .arms()
        .iter()
        .map(|arm| {
            if arm.is_mailbox() {
                return "mail".to_owned();
            }
            match arm.fields().get("session_id").and_then(Value::as_str) {
                Some(child) if arm.event_type() == "ansi.job.joined" => {
                    format!("child {}", short_session_id(child))
                }
                _ => arm.event_type().to_owned(),
            }
        })
        .collect();
    match (arms.as_slice(), wait.mode()) {
        ([one], _) => one.clone(),
        (_, WaitMode::Any) => format!("any of {}", arms.join(", ")),
        (_, WaitMode::All) => format!("all of {}", arms.join(", ")),
    }
}

/// The mail a session has not consumed, as `ansi show` lists it.
fn pending_mail(dispatch: &Dispatch, session: &str) -> Result<Vec<Value>, CliError> {
    let Ok(session) = session.parse::<ansi_dispatch::SessionId>() else {
        return Ok(Vec::new());
    };
    Ok(dispatch
        .mailbox(&session, &[], &[])
        .map_err(session_backend_error)?
        .iter()
        .map(|message| {
            let event = message.event();
            json!({
                "id": event.id,
                "type": event.event_type,
                "source": event.source,
                "timestamp_ms": event.timestamp_ms,
                "watches": message.watches(),
            })
        })
        .collect())
}

fn render_mail(mail: &[Value]) -> String {
    let mut text = format!("\nmail ({} pending)\n", mail.len());
    for message in mail {
        text.push_str(&format!(
            "  {}  {}  from {}\n",
            message["id"].as_str().unwrap_or_default(),
            message["type"].as_str().unwrap_or_default(),
            message["source"].as_str().unwrap_or_default(),
        ));
    }
    text
}

fn list_sessions(
    dispatch: &Dispatch,
    mut sessions: Vec<SessionRow>,
    workspace: &Path,
    format: OutputFormat,
) -> Result<u8, CliError> {
    let delegations =
        ansi_frontend::runtime_services::delegations(dispatch).map_err(session_backend_error)?;
    for session in &mut sessions {
        if let Some(delegation) = delegations
            .iter()
            .find(|delegation| delegation.session_id == session.id)
        {
            session.preview.clone_from(&delegation.objective);
        }
    }
    sessions.sort_by_key(|row| std::cmp::Reverse(row.latest_cursor));
    // A session that ended its turn on a wait is parked, not finished: the
    // listing says so, and what it is waiting on.
    let parked: std::collections::BTreeMap<String, String> = dispatch
        .list_active_waits()
        .map_err(session_backend_error)?
        .iter()
        .map(|wait| (wait.session_id().as_str().to_owned(), waiting_on(wait)))
        .collect();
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
                    "status": ansi_frontend::runtime_services::session_status(dispatch, &session.id, None).map_err(session_backend_error)?["status"],
                    "waiting_on": parked.get(&session.id),
                }));
            }
            println!("{}", serde_json::to_string(&values).map_err(io_error)?);
        }
        OutputFormat::Text => {
            if sessions.is_empty() {
                println!("no sessions in {}", workspace.display());
                return Ok(0);
            }
            let styled = OutputStyle::detect(&io::stdout()) == OutputStyle::Ansi;
            let mut stdout = io::stdout().lock();
            let mut table_rows = Vec::with_capacity(sessions.len());
            for session in sessions {
                let status =
                    ansi_frontend::runtime_services::session_status(dispatch, &session.id, None)
                        .map_err(session_backend_error)?;
                let parent = delegations
                    .iter()
                    .find(|delegation| delegation.session_id == session.id)
                    .map(|delegation| delegation.parent_session.clone());
                let status = match parked.get(&session.id) {
                    Some(waiting_on) => format!("waiting on {waiting_on}"),
                    None => status["status"].as_str().unwrap_or_default().to_owned(),
                };
                table_rows.push(SessionTableRow {
                    session,
                    status,
                    parent,
                });
            }
            write!(stdout, "{}", format_session_table(&table_rows, styled))?;
        }
    }
    Ok(0)
}

/// Names a session through the runtime, which judges the name; a runtime
/// is started when none serves.
fn rename_session(
    database: &Path,
    workspace: &Path,
    sessions: &[SessionRow],
    args: &RenameArgs,
) -> Result<u8, CliError> {
    let session = resolve_session(sessions, &args.session)?;
    let name = validate_session_name(&args.name).map_err(session_backend_error)?;
    let socket = match ansi_frontend::served_socket(database).map_err(session_backend_error)? {
        Some(socket) => socket,
        None => {
            ansi_frontend::ensure_runtime(workspace, database).map_err(session_backend_error)?
        }
    };
    let backend = ansi_frontend::Backend::attach(&socket).map_err(session_backend_error)?;
    backend
        .rename(&session, Some(&name))
        .map_err(|error| usage_error(error.to_string()))?;
    println!("session {session} named {name}");
    Ok(0)
}

fn show_session(
    dispatch: &Dispatch,
    projection: &Projection<'_>,
    revisions: &ProjectRevisionStore,
    workspace: &Path,
    show: &ShowArgs,
) -> Result<u8, CliError> {
    let (selector, json_output) = match &show.command {
        Some(ShowCommand::Request(args) | ShowCommand::Output(args)) => {
            (args.session.as_deref(), args.json)
        }
        None => (show.session.as_deref(), show.json),
    };
    let session = resolve_show_session(projection, revisions, workspace, selector)?;
    let inspection = show_inspection(projection, &session, show)?;
    // The session as a whole shows its mailbox; one turn of it does not.
    let mail = match inspection {
        InterpreterInspection::History(_) => pending_mail(dispatch, &session)?,
        _ => Vec::new(),
    };
    if json_output {
        let mut view = json!({"session": session, "view": inspection});
        if !mail.is_empty() {
            view["mailbox"] = Value::Array(mail);
        }
        println!("{}", serde_json::to_string(&view).map_err(io_error)?);
        return Ok(0);
    }
    println!("{}", render_inspection(&inspection));
    if !mail.is_empty() {
        print!("{}", render_mail(&mail));
    }
    Ok(0)
}

fn resolve_show_session(
    projection: &Projection<'_>,
    revisions: &ProjectRevisionStore,
    workspace: &Path,
    selector: Option<&str>,
) -> Result<String, CliError> {
    match selector {
        Some(selector) => {
            let exact = projection.first_turns().map_err(session_backend_error)?;
            if exact.contains_key(selector) {
                Ok(selector.to_owned())
            } else {
                let sessions = workspace_sessions(projection, revisions, workspace)?;
                resolve_session(&sessions, selector)
            }
        }
        None => {
            let sessions = workspace_sessions(projection, revisions, workspace)?;
            sessions
                .into_iter()
                .max_by_key(|row| row.latest_cursor)
                .map(|row| row.id)
                .ok_or_else(|| usage_error(format!("no sessions in {}", workspace.display())))
        }
    }
}

pub(super) fn run_journal(args: JournalArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let database = shared.database()?;
    match args.command {
        JournalCommand::Export(export) => export_journal(&database, export.output.as_deref()),
        JournalCommand::Import(import) => import_journal(&database, import.input.as_deref()),
    }
}

fn export_journal(database: &Path, output: Option<&Path>) -> Result<u8, CliError> {
    let dispatch = open_dispatch(database)?;
    match output {
        Some(path) => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
                io_error(format!("could not create {}: {error}", path.display()))
            })?;
            {
                let mut writer = BufWriter::new(temp.as_file_mut());
                dispatch
                    .export_journal(&mut writer)
                    .map_err(session_backend_error)?;
                writer.flush()?;
            }
            temp.persist(path).map_err(|error| {
                io_error(format!(
                    "could not write {}: {}",
                    path.display(),
                    error.error
                ))
            })?;
        }
        None => {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            dispatch
                .export_journal(&mut writer)
                .map_err(session_backend_error)?;
            writer.flush()?;
        }
    }
    Ok(0)
}

fn import_journal(database: &Path, input: Option<&Path>) -> Result<u8, CliError> {
    use std::os::unix::process::CommandExt;
    let mut command = ansi_frontend::runtime_command()?;
    command.arg("import").arg(database);
    if let Some(path) = input {
        command.arg(path);
    }
    Err(command.exec().into())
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
    let index = ansi_frontend::session_index(projection.journal(), |revision_id| {
        revisions
            .load(revision_id)
            .ok()
            .flatten()
            .map(|revision| revision.project_root().to_path_buf())
    })
    .map_err(session_backend_error)?;
    let mut rows = Vec::new();
    for entry in index {
        if entry.revision_id.is_none() {
            continue;
        }
        if workspace.is_some_and(|workspace| entry.workspace.as_deref() != Some(workspace)) {
            continue;
        }
        rows.push(SessionRow {
            id: entry.id,
            name: entry.name,
            agent: entry.agent,
            turns: entry.turns,
            preview: entry.preview.unwrap_or_default(),
            latest_cursor: entry.latest_cursor,
        });
    }
    Ok(rows)
}

fn resolve_session(sessions: &[SessionRow], selector: &str) -> Result<String, CliError> {
    let candidates = sessions
        .iter()
        .map(|session| (session.id.as_str(), session.name.as_deref()));
    let selector = selector.trim();
    match ansi_frontend::select_session(candidates, selector) {
        Selection::Unique(id) => Ok(id),
        Selection::None => Err(usage_error(format!(
            "session {selector} does not exist in this workspace"
        ))),
        Selection::Ambiguous => Err(usage_error(format!("session {selector} is ambiguous"))),
    }
}

fn select_turn(
    projection: &Projection<'_>,
    session: &str,
    turn: Option<u64>,
    select_last: bool,
) -> Result<Option<u64>, CliError> {
    if let Some(turn) = turn {
        return Ok(Some(turn));
    }
    if !select_last {
        return Ok(None);
    }
    let turns = projection.turns(session).map_err(session_backend_error)?;
    match turns.len() {
        0 => Err(usage_error("the session has no turns")),
        count => Ok(Some(u64::try_from(count).unwrap_or(u64::MAX))),
    }
}

fn show_inspection(
    projection: &Projection<'_>,
    session: &str,
    show: &ShowArgs,
) -> Result<InterpreterInspection, CliError> {
    match &show.command {
        Some(ShowCommand::Output(args)) => {
            let number = select_turn(projection, session, args.turn, true)?
                .expect("output always selects a turn");
            let output = projection
                .command_output(session, number)
                .map_err(session_backend_error)?;
            let Some(output) = output else {
                return Err(usage_error(format!("turn {number} does not exist")));
            };
            Ok(InterpreterInspection::CommandOutput(Box::new(output)))
        }
        Some(ShowCommand::Request(args)) => {
            let number = select_turn(projection, session, args.turn, true)?
                .expect("request always selects a turn");
            let request = projection
                .request(session, number, "", "")
                .map_err(session_backend_error)?;
            let Some(request) = request else {
                return Err(usage_error(format!("turn {number} has no model request")));
            };
            Ok(InterpreterInspection::Request(Box::new(request)))
        }
        None => {
            let Some(number) = select_turn(projection, session, show.turn, show.last)? else {
                let history = projection.history(session).map_err(session_backend_error)?;
                return Ok(InterpreterInspection::History(history));
            };
            let turn = projection
                .turn_inspection(session, number)
                .map_err(session_backend_error)?;
            let Some(turn) = turn else {
                return Err(usage_error(format!("turn {number} does not exist")));
            };
            Ok(InterpreterInspection::Turn(Box::new(turn)))
        }
    }
}

/// Opens an interactive filterable session picker for the current workspace
/// when `--resume` or `attach` is invoked without a session selector.
///
/// Returns `Ok(None)` when the user cancels cleanly (`Esc` / `Ctrl-C`).
pub(super) fn pick_workspace_session(
    shared: &SharedArgs,
    title: &str,
) -> Result<Option<String>, CliError> {
    use crate::ui::terminal::{PromptOutcome, SelectItem, is_interactive_tty, select_filterable};

    if !is_interactive_tty() {
        return Err(usage_error(
            "provide a SESSION name or ID (or run in a terminal to pick interactively)",
        ));
    }
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    if !database.exists() {
        return Err(usage_error(format!(
            "no sessions exist in {} yet; run ansi to start one",
            workspace.display()
        )));
    }
    let dispatch = open_dispatch(&database)?;
    let revisions = revision_store(&database);
    let projection = Projection::new(&dispatch);
    let mut sessions = workspace_sessions(&projection, &revisions, &workspace)?;
    if sessions.is_empty() {
        return Err(usage_error(format!(
            "no sessions exist in {} yet; run ansi to start one",
            workspace.display()
        )));
    }
    sessions.sort_by_key(|row| std::cmp::Reverse(row.latest_cursor));

    let items: Vec<SelectItem> = sessions
        .iter()
        .map(|session| {
            let status =
                ansi_frontend::runtime_services::session_status(&dispatch, &session.id, None)
                    .ok()
                    .and_then(|value| value["status"].as_str().map(ToOwned::to_owned))
                    .unwrap_or_default();
            let turns_unit = if session.turns == 1 { "turn" } else { "turns" };
            let label = match &session.name {
                Some(name) => format!("{name} ({})", short_session_id(&session.id)),
                None => session.id.clone(),
            };
            let preview = session.preview.lines().next().unwrap_or_default().trim();
            let mut detail = format!("{} · {} {turns_unit}", session.agent, session.turns);
            if !status.is_empty() {
                detail.push_str(&format!(" · {status}"));
            }
            if !preview.is_empty() {
                let clipped: String = preview.chars().take(60).collect();
                detail.push_str(&format!(" · {clipped}"));
            }
            SelectItem::new(label, Some(detail))
        })
        .collect();

    match select_filterable(title, &items).map_err(io_error)? {
        PromptOutcome::Value(index) => Ok(Some(sessions[index].id.clone())),
        PromptOutcome::Cancelled => Ok(None),
    }
}

fn short_session_id(id: &str) -> String {
    id.chars().take(16).collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(mode: &str, arms: Value) -> Wait {
        serde_json::from_value(json!({
            "handle": "wait_1",
            "agent_id": "manager",
            "session_id": "session-1",
            "event_type": arms[0]["event_type"],
            "fields": arms[0]["fields"],
            "deadline_ms": null,
            "source_queue_item_id": "qi_evt_1_manager",
            "project_revision": null,
            "created_event_id": "evt_wait",
            "status": "active",
            "matched_event_id": null,
            "terminal_event_id": null,
            "updated_at": 1,
            "arms": arms,
            "mode": mode,
        }))
        .unwrap()
    }

    #[test]
    fn a_parked_session_is_listed_with_what_it_waits_on() {
        let one = wait(
            "any",
            json!([{"event_type": "linear.Comment", "fields": {}}]),
        );
        assert_eq!(waiting_on(&one), "linear.Comment");
        let mail = wait("any", json!([{"event_type": "ansi.mailbox", "fields": {}}]));
        assert_eq!(waiting_on(&mail), "mail");
        let family = wait(
            "all",
            json!([
                {"event_type": "ansi.job.joined", "fields": {"session_id": "0123456789abcdef"}},
                {"event_type": "ansi.mailbox", "fields": {}},
            ]),
        );
        assert_eq!(
            waiting_on(&family),
            format!(
                "all of child {}, mail",
                short_session_id("0123456789abcdef")
            )
        );
        let either = wait(
            "any",
            json!([
                {"event_type": "review.posted", "fields": {}},
                {"event_type": "build.finished", "fields": {}},
            ]),
        );
        assert_eq!(waiting_on(&either), "any of review.posted, build.finished");
    }

    #[test]
    fn pending_mail_is_listed_one_message_a_line() {
        let mail = [
            json!({"id": "evt_1", "type": "linear.Comment", "source": "linear"}),
            json!({"id": "evt_2", "type": "note.posted", "source": "agent:reviewer"}),
        ];
        assert_eq!(
            render_mail(&mail),
            "\nmail (2 pending)\n  evt_1  linear.Comment  from linear\n  evt_2  note.posted  from agent:reviewer\n"
        );
    }
}
