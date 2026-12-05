//! The client side of durable children: delegating a background prompt to the
//! runtime, following a session, and cancelling sessions.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::args::{CliSessionArgs, SharedArgs};
use super::output::{CliOutput, EventEncoding};
use super::session::{
    CancellationSignal, EXIT_BLOCKED, Signals, exit_code, interruption_exit_code, open_host,
    resolve_launch,
};
use super::{CliError, OutputFormat, session_backend_error, usage_error};
use crate::interpreter::{
    InterpreterError, SessionErrorKind, SessionHost, StepBudget, TurnOutcome,
};
use crate::ui::terminal::background_process;
use ansi_frontend::session_request::Admission;
use ansi_frontend::{InteractiveAgent, InteractiveConfig, InteractiveHost, SessionRequest};
use ansi_frontend::{SessionControlClient, SessionReply};

/// Reports whether a prompt should run as a durable background child:
/// the process is backgrounded behind a controlling terminal.
pub(super) fn delegates(args: &CliSessionArgs) -> bool {
    args.prompt.is_some() && background_process()
}

pub(super) fn run_delegation(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if args.persistence.ephemeral
        || args.persistence.resume.is_some()
        || args.persistence.continue_session
        || args.persistence.name.is_some()
    {
        return Err(usage_error(
            "delegated jobs use the durable runtime and their own session",
        ));
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::register(
        Arc::clone(&cancelled),
        Arc::clone(&received),
        Signals::InterruptAndTerminate,
    )?;
    let (launch, turn) = resolve_launch(args, shared, &cancelled)?;
    let prompt = turn
        .prompt
        .ok_or_else(|| usage_error("a job requires a quoted objective"))?;
    let input = launch.input.clone();
    let database = std::path::absolute(&launch.database)?;
    let workspace = std::fs::canonicalize(&launch.workspace)?;
    let format = turn.format;
    let client =
        SessionControlClient::ensure(&workspace, &database).map_err(session_backend_error)?;
    let parent = bind_anonymous_shell(&client, &workspace)?;
    let (host, _header) = open_host(launch)?;
    let child = client
        .call(&SessionRequest::Admit(Admission {
            parent,
            objective: prompt,
            key: uuid::Uuid::new_v4().to_string(),
            stdin: input,
            input: None,
            cwd: Some(std::env::current_dir()?),
            revision_id: host.revision_id().to_owned(),
            agent: host.agent_slug().to_owned(),
        }))
        .map_err(session_backend_error)?;
    drop(host);
    let child = SessionReply::parse(&child).map_err(session_backend_error)?;
    follow_session_client(&database, &client, &child, format, &cancelled, &received)
}

/// Records a shell binding for a delegation that has no shell, so the child
/// still has a parent to report to.
fn bind_anonymous_shell(
    client: &SessionControlClient,
    workspace: &Path,
) -> Result<String, CliError> {
    let parent = format!("shell-{}", uuid::Uuid::new_v4());
    client
        .call(&SessionRequest::Bind {
            id: parent.clone(),
            workspace: workspace.display().to_string(),
        })
        .map_err(session_backend_error)?;
    Ok(parent)
}

pub(super) fn run_cancel(
    shared: SharedArgs,
    id: &str,
    cascade: bool,
    format: OutputFormat,
) -> Result<u8, CliError> {
    let id = id.trim();
    let database = super::session::attachment_database(shared.session_store.clone(), id)?;
    let workspace = shared.workspace()?;
    let client =
        SessionControlClient::ensure(&workspace, &database).map_err(session_backend_error)?;
    let value = client
        .call(&SessionRequest::Cancel {
            id: id.to_owned(),
            run: None,
            reason: None,
            cascade,
        })
        .map_err(session_backend_error)?;
    match format {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(session_backend_error)?
        ),
        OutputFormat::Text => println!("Cancelled {}", value["id"].as_str().unwrap_or(id)),
    }
    Ok(0)
}

pub(super) fn run_session_attachment(
    shared: SharedArgs,
    id: &str,
    format: EventEncoding,
) -> Result<u8, CliError> {
    let id = id.trim();
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let client =
        SessionControlClient::ensure(&workspace, &database).map_err(session_backend_error)?;
    let reply = client
        .call(&SessionRequest::Show { id: id.to_owned() })
        .map_err(session_backend_error)?;
    let child = SessionReply::parse(&reply).map_err(session_backend_error)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::register(
        Arc::clone(&cancelled),
        Arc::clone(&received),
        Signals::InterruptAndTerminate,
    )?;
    follow_session_client(&database, &client, &child, format, &cancelled, &received)
}

fn follow_session_client(
    database: &Path,
    client: &SessionControlClient,
    child: &SessionReply,
    format: EventEncoding,
    cancelled: &AtomicBool,
    received: &Arc<AtomicUsize>,
) -> Result<u8, CliError> {
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            model: None,
            workspace: child.workspace.clone(),
            database: database.to_path_buf(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: Some(child.id.clone()),
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        client.socket(),
    )
    .map_err(session_backend_error)?;
    let _signal = CancellationSignal::register(
        host.cancellation_flag(),
        Arc::clone(received),
        Signals::InterruptAndTerminate,
    )?;
    let mut output = CliOutput::shell(1, format);
    let mut completion = TurnOutcome::Failed;
    let mut rendering = Ok(());
    let result = host.follow_turn(&child.follow, &mut || Ok(()), &mut |event| {
        if let crate::interpreter::InterpreterEvent::TurnFinished { outcome, .. } = &event {
            completion = *outcome;
        }
        if rendering.is_ok() {
            rendering = output.render(&event);
        }
    });
    output.finish_turn(completion)?;
    output.finish()?;
    rendering?;
    if let Err(error) = result {
        if let InterpreterError::Session(cause) = &error
            && cause.kind() == SessionErrorKind::NeedsInput
        {
            eprintln!("{error}");
            return Ok(EXIT_BLOCKED);
        }
        return Err(session_backend_error(error));
    }
    if cancelled.load(Ordering::SeqCst) || received.load(Ordering::SeqCst) != 0 {
        return Ok(interruption_exit_code(received));
    }
    Ok(exit_code(completion))
}
