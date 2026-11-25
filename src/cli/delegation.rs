//! The client side of durable children: delegating a prompt to the runtime,
//! following a child, answering its questions, and the administrative
//! commands that list, show, cancel, and message children.

use std::env;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ansi_dispatch::Dispatch;
use serde_json::Value;

use super::args::{CliSessionArgs, SharedArgs};

use super::output::{CliOutput, EventEncoding};
use super::session::{
    CancellationSignal, EXIT_BLOCKED, Signals, exit_code, interruption_exit_code, open_host,
    resolve_launch,
};
use super::session_control::{LEASE_VARIABLE, SessionControlClient, SessionReply, open_question};
use super::{CliError, OutputFormat, session_backend_error, usage_error};
use crate::host::session_request::Admission;
use crate::host::{
    Backend, InteractiveAgent, InteractiveConfig, InteractiveHost, Projection, SessionRequest,
};
use crate::interpreter::{InterpreterError, SessionHost, StepBudget, TurnOutcome};
use crate::interpreter::{SessionError, SessionErrorKind};
use crate::ui::terminal::{TerminalQuestion, background_process, runs_as_filter};

/// Reports whether a prompt should run as a durable child rather than a
/// foreground turn: the process is backgrounded, runs under an executor
/// lease, or sits inside a session it did not bind itself.
pub(super) fn delegates(args: &CliSessionArgs) -> bool {
    args.prompt.is_some()
        && (background_process()
            || env::var_os(LEASE_VARIABLE).is_some()
            || (args.shell_session.is_none()
                && env::var_os("ANSI_SESSION").is_some_and(|value| !value.is_empty())))
}

/// Who is delegating: a model's turn under an executor lease, or a person.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Delegator {
    ModelChild,
    Person,
}

impl Delegator {
    fn from_environment() -> Self {
        if env::var_os(LEASE_VARIABLE).is_some() {
            Self::ModelChild
        } else {
            Self::Person
        }
    }
}

pub(super) fn run_delegation(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    let delegator = Delegator::from_environment();
    reject_delegation_options(&args, delegator)?;
    let parent = args
        .shell_session
        .clone()
        .or_else(|| env::var("ANSI_SESSION").ok());
    if delegator == Delegator::Person
        && let Some(parent) = &parent
    {
        require_registered_shell(&shared, parent)?;
    }
    let notice = args.shell_history_notice.clone();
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
    let client = SessionControlClient::ensure(&workspace, &database)?;
    let parent = match parent {
        Some(parent) => parent,
        None => bind_anonymous_shell(&client, &workspace)?,
    };
    let (host, _header) = open_host(launch)?;
    let child = client.call(&SessionRequest::Admit(Admission {
        parent: parent.clone(),
        objective: prompt.clone(),
        key: uuid::Uuid::new_v4().to_string(),
        stdin: input.clone(),
        cwd: Some(std::env::current_dir()?),
        revision_id: host.revision_id().to_owned(),
        agent: host.agent_slug().to_owned(),
        history_notice: notice.clone(),
        strict_filter: runs_as_filter(),
    }))?;
    drop(host);
    let child = SessionReply::parse(&child)?;
    client.while_waiting_on(&child.id, || {
        follow_session_client(&database, &client, &child, format, &cancelled, &received)
    })
}

/// A model child inherits its parent's agent and budget, and no delegated
/// child may pick its own session or runtime.
fn reject_delegation_options(args: &CliSessionArgs, delegator: Delegator) -> Result<(), CliError> {
    match delegator {
        Delegator::ModelChild => {
            if args.agent.is_some()
                || args.model.is_some()
                || args.instructions.is_some()
                || args.raw
                || args.max_steps.is_some()
            {
                return Err(usage_error(
                    "model children inherit their parent's pinned agent, model, instructions, and step budget",
                ));
            }
        }
        Delegator::Person => {
            if env::var_os("ANSI_AGENT_EXECUTION").is_some() {
                return Err(usage_error(
                    "model delegation requires an active executor lease",
                ));
            }
        }
    }
    if args.persistence.ephemeral
        || args.persistence.resume.is_some()
        || args.persistence.continue_session
        || args.persistence.name.is_some()
    {
        return Err(usage_error(
            "delegated jobs use the durable runtime and their own session",
        ));
    }
    Ok(())
}

/// A person's lineage must name a shell the database knows.
fn require_registered_shell(shared: &SharedArgs, parent: &str) -> Result<(), CliError> {
    let database = shared.database()?;
    if !database.exists() {
        return Err(usage_error(
            "inherited lineage does not name a registered shell session",
        ));
    }
    let dispatch = Dispatch::open_read_only(&database).map_err(session_backend_error)?;
    let bindings = Projection::new(&dispatch)
        .shell_bindings()
        .map_err(session_backend_error)?;
    if !bindings.contains_key(parent) {
        return Err(usage_error(
            "inherited lineage does not name a registered shell session",
        ));
    }
    Ok(())
}

/// Records a shell binding for a delegation that has no shell, so the child
/// still has a parent to report to.
fn bind_anonymous_shell(
    client: &SessionControlClient,
    workspace: &Path,
) -> Result<String, CliError> {
    let parent = format!("shell-{}", uuid::Uuid::new_v4());
    let backend = Backend::attach(client.socket()).map_err(session_backend_error)?;
    backend
        .bind_shell(&parent, workspace)
        .map_err(session_backend_error)?;
    Ok(parent)
}

struct QuestionClient {
    client: SessionControlClient,
    owner: String,
    cancellation: Arc<AtomicBool>,
    pending: Option<(Value, TerminalQuestion)>,
}

impl QuestionClient {
    fn new(socket: &Path, cancellation: Arc<AtomicBool>) -> Result<Self, CliError> {
        Ok(Self {
            client: SessionControlClient::connect(socket)?,
            owner: uuid::Uuid::new_v4().to_string(),
            cancellation,
            pending: None,
        })
    }

    fn poll(&mut self, session: &str) -> Result<(), InterpreterError> {
        if self.cancellation.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.pending.is_some() {
            return self.deliver_answer(session);
        }
        let questions = self
            .client
            .call(&SessionRequest::Questions {
                id: session.to_owned(),
            })
            .map_err(poll_error)?;
        let Some(question) = open_question(&questions).cloned() else {
            return Ok(());
        };
        let text = question["text"].as_str().unwrap_or_default().to_owned();
        if self.client.delegated() {
            return Err(SessionError::needs_input(format!(
                "job-needs-input: {session}: {text}. Attach to the session to respond."
            ))
            .into());
        }
        let claim = self.client.call(&SessionRequest::ClaimInput {
            id: session.to_owned(),
            question_id: question["question_id"].as_str().map(str::to_owned),
            owner: self.owner.clone(),
            pid: Some(u64::from(std::process::id())),
        });
        if let Err(cause) = claim {
            if cause.to_string().contains("another live client") {
                return Ok(());
            }
            return Err(poll_error(cause));
        }
        let dialog = match TerminalQuestion::open(text) {
            Ok(dialog) => dialog,
            Err(cause) => {
                self.client.cancel_run(
                    session,
                    question["run"].as_str().unwrap_or_default(),
                    "no controlling terminal is available for the question",
                );
                return Err(poll_error(format!(
                    "cannot ask without a controlling terminal: {cause}"
                )));
            }
        };
        self.pending = Some((question, dialog));
        Ok(())
    }

    fn deliver_answer(&mut self, session: &str) -> Result<(), InterpreterError> {
        let Some((question, dialog)) = &mut self.pending else {
            return Ok(());
        };
        dialog.show().map_err(poll_error)?;
        let Some(answer) = dialog.try_answer().map_err(poll_error)? else {
            return Ok(());
        };
        self.client
            .call(&SessionRequest::Answer {
                id: session.to_owned(),
                text: Some(answer),
                question_id: question["question_id"].as_str().map(str::to_owned),
                owner: Some(self.owner.clone()),
            })
            .map_err(poll_error)?;
        self.pending = None;
        Ok(())
    }
}

fn poll_error(cause: impl ToString) -> InterpreterError {
    InterpreterError::from(SessionError::invalid(cause.to_string()))
}

pub(super) fn configure_questions(
    host: &mut InteractiveHost,
    socket: &Path,
) -> Result<(), CliError> {
    let mut questions = QuestionClient::new(socket, host.cancellation_flag())?;
    host.set_question_poll(Box::new(move |session| questions.poll(session)));
    Ok(())
}

pub(super) fn run_cancel(
    shared: SharedArgs,
    id: &str,
    cascade: bool,
    format: OutputFormat,
) -> Result<u8, CliError> {
    let database = super::session::attachment_database(shared.session_store.clone(), id)?;
    let workspace = shared.workspace()?;
    let client = SessionControlClient::ensure(&workspace, &database)?;
    let value = client.call(&SessionRequest::Cancel {
        id: id.to_owned(),
        run: None,
        reason: None,
        cascade,
    })?;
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
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let client = SessionControlClient::ensure(&workspace, &database)?;
    let child = SessionReply::parse(&client.call(&SessionRequest::Show { id: id.to_owned() })?)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::register(
        Arc::clone(&cancelled),
        Arc::clone(&received),
        Signals::InterruptAndTerminate,
    )?;
    client.while_waiting_on(&child.id, || {
        follow_session_client(&database, &client, &child, format, &cancelled, &received)
    })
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
    configure_questions(&mut host, client.socket())?;
    let _signal = CancellationSignal::register(
        host.cancellation_flag(),
        Arc::clone(received),
        Signals::InterruptAndTerminate,
    )?;
    let mut output = CliOutput::child(1, format);
    let mut completion = TurnOutcome::Failed;
    let mut rendering = Ok(());
    let result = host.follow_turn(
        &child.follow,
        &mut || {
            let _status = client
                .call(&SessionRequest::Show {
                    id: child.id.clone(),
                })
                .map_err(|error| SessionError::invalid(error.to_string()))?;
            Ok(())
        },
        &mut |event| {
            if let crate::interpreter::InterpreterEvent::TurnFinished { outcome, .. } = &event {
                completion = *outcome;
            }
            if rendering.is_ok() {
                rendering = output.render(&event);
            }
        },
    );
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
