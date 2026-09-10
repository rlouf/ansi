//! The client side of durable jobs: delegating a prompt to the runtime,
//! following a job, answering its questions, and the administrative
//! commands that list, show, cancel, and message jobs.

use std::env;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use ansi_dispatch::Dispatch;
use serde_json::Value;

use super::args::{CliSessionArgs, SharedArgs};
use super::job_client::{
    Admission, JobAction, JobClient, JobReply, LEASE_VARIABLE, QuestionClaim, job_id,
    job_workspace, open_question,
};
use super::output::{CliOutput, EventEncoding};
use super::session::{
    CancellationSignal, EXIT_BLOCKED, Signals, exit_code, interruption_exit_code, open_host,
    resolve_launch,
};
use super::{CliError, OutputFormat, session_backend_error, usage_error};
use crate::host::{
    Backend, InteractiveAgent, InteractiveConfig, InteractiveHost, Projection, shell_binding_event,
};
use crate::interpreter::{InterpreterError, SessionHost, StepBudget, TurnOutcome};
use crate::transcript::SessionError;
use crate::ui::terminal::{TerminalQuestion, background_process, runs_as_filter};

/// How often `ansi ask` checks for its answer.
const ANSWER_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The administrative job commands, as `ansi jobs`, `ansi show`, and their
/// siblings invoke them.
pub(super) enum JobCommand {
    List,
    Show { id: String },
    Cancel { id: String },
    Send { id: String, text: String },
    Answer { id: String, text: String },
    Ask { text: String },
}

/// Reports whether a prompt should run as a durable job rather than a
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
    let client = JobClient::ensure(&workspace, &database)?;
    let parent = match parent {
        Some(parent) => parent,
        None => bind_anonymous_shell(&client, &workspace, &database)?,
    };
    let (host, _header) = open_host(launch)?;
    let job = client.call(JobAction::Admit(Admission {
        parent: &parent,
        objective: &prompt,
        stdin: input.as_deref(),
        cwd: std::env::current_dir()?,
        revision_id: host.revision_id(),
        agent: host.agent_slug(),
        history_notice: notice.as_deref(),
        strict_filter: runs_as_filter(),
    }))?;
    drop(host);
    let job = JobReply::parse(&job)?;
    client.while_waiting_on(&job.id, || {
        follow_job_client(&database, &client, &job, format, &cancelled, &received)
    })
}

/// A model child inherits its parent's agent and budget, and no delegated
/// job may pick its own session or runtime.
fn reject_delegation_options(args: &CliSessionArgs, delegator: Delegator) -> Result<(), CliError> {
    match delegator {
        Delegator::ModelChild => {
            if args.agent.is_some()
                || args.model.is_some()
                || args.instructions.is_some()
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
        || args.persistence.local
        || args.persistence.resume.is_some()
        || args.persistence.continue_session
        || args.persistence.choose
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
    let dispatch = Dispatch::open(&database).map_err(session_backend_error)?;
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

/// Records a shell binding for a delegation that has no shell, so the job
/// still has a parent to report to.
fn bind_anonymous_shell(
    client: &JobClient,
    workspace: &Path,
    database: &Path,
) -> Result<String, CliError> {
    let parent = format!("shell-{}", uuid::Uuid::new_v4());
    let event = shell_binding_event(&parent, workspace, chrono::Utc::now().timestamp_millis());
    let backend = Backend::attach(client.socket(), database).map_err(session_backend_error)?;
    backend.append(event).map_err(session_backend_error)?;
    Ok(parent)
}

struct QuestionClient {
    client: JobClient,
    owner: String,
    cancellation: Arc<AtomicBool>,
    pending: Option<(Value, TerminalQuestion)>,
}

impl QuestionClient {
    fn new(socket: &Path, cancellation: Arc<AtomicBool>) -> Result<Self, CliError> {
        Ok(Self {
            client: JobClient::connect(socket)?,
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
            .call(JobAction::Questions { id: session })
            .map_err(poll_error)?;
        let Some(question) = open_question(&questions).cloned() else {
            return Ok(());
        };
        let text = question["text"].as_str().unwrap_or_default().to_owned();
        if self.client.delegated() {
            return Err(poll_error(format!(
                "job-needs-input: {session}: {text}. Use ansi answer {session} 'answer', then ansi wait {session}; escalate with ansi ask if needed."
            )));
        }
        let claim = self.client.call(JobAction::ClaimInput {
            id: session,
            claim: QuestionClaim {
                question_id: question["question_id"].as_str().unwrap_or_default(),
                owner: &self.owner,
            },
            pid: std::process::id(),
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
            .call(JobAction::Answer {
                id: session,
                text: &answer,
                claim: Some(QuestionClaim {
                    question_id: question["question_id"].as_str().unwrap_or_default(),
                    owner: &self.owner,
                }),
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

fn run_ask(client: &JobClient, text: &str) -> Result<u8, CliError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::register(
        Arc::clone(&cancelled),
        Arc::clone(&received),
        Signals::InterruptAndTerminate,
    )?;
    let asked = client.call(JobAction::Ask { text })?;
    let question_id = asked["question_id"].as_str().unwrap_or_default();
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(interruption_exit_code(&received));
        }
        let question = client.call(JobAction::QuestionShow { question_id })?;
        if let Some(answer) = question["answer"]["text"].as_str()
            && question["ready"] != false
        {
            println!("{answer}");
            return Ok(0);
        }
        std::thread::sleep(ANSWER_POLL_INTERVAL);
    }
}

pub(super) fn run_job_admin(
    shared: SharedArgs,
    command: JobCommand,
    format: OutputFormat,
) -> Result<u8, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let client = JobClient::ensure(&workspace, &database)?;
    let value = match &command {
        JobCommand::List => client.call(JobAction::List)?,
        JobCommand::Show { id } => client.call(JobAction::Show { id })?,
        JobCommand::Cancel { id } => client.call(JobAction::Cancel { id })?,
        JobCommand::Send { id, text } => client.call(JobAction::Send { id, text })?,
        JobCommand::Answer { id, text } => client.call(JobAction::Answer {
            id,
            text,
            claim: None,
        })?,
        JobCommand::Ask { text } => return run_ask(&client, text),
    };
    let listing = match command {
        JobCommand::List => true,
        JobCommand::Show { .. }
        | JobCommand::Cancel { .. }
        | JobCommand::Send { .. }
        | JobCommand::Answer { .. }
        | JobCommand::Ask { .. } => false,
    };
    if listing && format == OutputFormat::Text {
        print_job_listing(&value);
        return Ok(0);
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&value).map_err(session_backend_error)?
    );
    Ok(0)
}

fn print_job_listing(value: &Value) {
    for job in value["jobs"].as_array().into_iter().flatten() {
        println!(
            "{}  {}  {}  {}",
            job_id(job).unwrap_or_default(),
            job["status"].as_str().unwrap_or_default(),
            job["objective"].as_str().unwrap_or_default(),
            job_workspace(job).unwrap_or(Path::new("")).display()
        );
    }
    for setup in value["setups"].as_array().into_iter().flatten() {
        println!(
            "{}  setup_failed  {}",
            setup["id"].as_str().unwrap_or_default(),
            setup["directory"].as_str().unwrap_or_default()
        );
    }
}

pub(super) fn run_job_attachment(
    shared: SharedArgs,
    id: &str,
    format: EventEncoding,
) -> Result<u8, CliError> {
    let database = shared.database()?;
    let workspace = shared.workspace()?;
    let client = JobClient::ensure(&workspace, &database)?;
    let job = JobReply::parse(&client.call(JobAction::Show { id })?)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::register(
        Arc::clone(&cancelled),
        Arc::clone(&received),
        Signals::InterruptAndTerminate,
    )?;
    client.while_waiting_on(&job.id, || {
        follow_job_client(&database, &client, &job, format, &cancelled, &received)
    })
}

fn follow_job_client(
    database: &Path,
    client: &JobClient,
    job: &JobReply,
    format: EventEncoding,
    cancelled: &AtomicBool,
    received: &Arc<AtomicUsize>,
) -> Result<u8, CliError> {
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            model: None,
            workspace: job.workspace.clone(),
            database: database.to_path_buf(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: Some(job.id.clone()),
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
    let mut output = CliOutput::job(1, format);
    let mut completion = TurnOutcome::Failed;
    let mut rendering = Ok(());
    let result = host.follow_job(
        &job.follow,
        &mut || {
            let _status = client
                .call(JobAction::Show { id: &job.id })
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
        if error.to_string().contains("job-needs-input:") {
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
