//! The client side of durable jobs: delegating a prompt to the runtime,
//! following a job, answering its questions, and the administrative
//! commands that list, show, cancel, and message jobs.

use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ansi_dispatch::Dispatch;

use super::args::{CliSessionArgs, SharedArgs};
use super::output::CliOutput;
use super::session::{CancellationSignal, interruption_exit_code, open_host, resolve_launch};
use super::{CliError, session_backend_error, usage_error};
use crate::host::{
    Backend, InteractiveAgent, InteractiveConfig, InteractiveHost, Projection, shell_binding_event,
};
use crate::interpreter::{SessionHost, StepBudget, TurnOutcome};
use crate::ui::terminal::{TerminalQuestion, background_process, runs_as_filter};

/// Reports whether a prompt should run as a durable job rather than a
/// foreground turn: the process is backgrounded, runs under an executor
/// lease, or sits inside a session it did not bind itself.
pub(super) fn delegates(args: &CliSessionArgs) -> bool {
    args.prompt.is_some()
        && (background_process()
            || env::var_os("ANSI_EXECUTOR_LEASE").is_some()
            || (args.shell_session.is_none()
                && env::var_os("ANSI_SESSION").is_some_and(|value| !value.is_empty())))
}

pub(super) fn job_call(
    client: &crate::host::IpcClient,
    params: serde_json::Value,
) -> Result<serde_json::Value, CliError> {
    let mut params = params
        .as_object()
        .cloned()
        .ok_or_else(|| usage_error("job parameters must be an object"))?;
    if let Ok(lease) = env::var("ANSI_EXECUTOR_LEASE") {
        params.insert("lease".to_owned(), serde_json::Value::String(lease));
    }
    loop {
        let value = client
            .request("ansi.jobs", params.clone())
            .map_err(session_backend_error)?;
        if params["action"] != "wait_off" || value["ready"] != false {
            return Ok(value);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub(super) fn run_delegation(args: CliSessionArgs, shared: SharedArgs) -> Result<u8, CliError> {
    if env::var_os("ANSI_EXECUTOR_LEASE").is_some()
        && (args.agent.is_some()
            || args.model.is_some()
            || args.instructions.is_some()
            || args.max_steps.is_some())
    {
        return Err(usage_error(
            "model children inherit their parent's pinned agent, model, instructions, and step budget",
        ));
    }
    if env::var_os("ANSI_AGENT_EXECUTION").is_some() && env::var_os("ANSI_EXECUTOR_LEASE").is_none()
    {
        return Err(usage_error(
            "model delegation requires an active executor lease",
        ));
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
    let parent = args
        .shell_session
        .clone()
        .or_else(|| env::var("ANSI_SESSION").ok());
    if env::var_os("ANSI_EXECUTOR_LEASE").is_none()
        && let Some(parent) = &parent
    {
        let database = super::inspect::database_path(shared.session_store.clone())?;
        if !database.exists()
            || !Projection::new(&Dispatch::open(&database).map_err(session_backend_error)?)
                .shell_bindings()
                .map_err(session_backend_error)?
                .contains_key(parent)
        {
            return Err(usage_error(
                "inherited lineage does not name a registered shell session",
            ));
        }
    }
    let notice = args.shell_history_notice.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::job(Arc::clone(&cancelled), Arc::clone(&received))?;
    let launch = resolve_launch(args, shared, &cancelled)?;
    let prompt = launch
        .prompt
        .clone()
        .ok_or_else(|| usage_error("a job requires a quoted objective"))?;
    let input = launch.input.clone();
    let database = std::path::absolute(&launch.database)?;
    let workspace = std::fs::canonicalize(&launch.workspace)?;
    let jsonl = launch.jsonl;
    let socket = super::serve::ensure_job_runtime(&workspace, &database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    let parent = match parent {
        Some(parent) => parent,
        None => {
            let parent = format!("shell-{}", uuid::Uuid::new_v4());
            let event =
                shell_binding_event(&parent, &workspace, chrono::Utc::now().timestamp_millis());
            let backend = Backend::attach(&socket, &database).map_err(session_backend_error)?;
            backend.append(event).map_err(session_backend_error)?;
            parent
        }
    };
    let (host, _header) = open_host(launch)?;
    let job = job_call(
        &client,
        serde_json::json!({
            "action": "admit", "key": uuid::Uuid::new_v4().to_string(), "parent": parent,
            "objective": prompt, "stdin": input, "cwd": std::env::current_dir()?,
        "revision_id": host.revision_id(), "agent": host.agent_slug(), "history_notice": notice,
        "strict_filter": runs_as_filter(),
        }),
    )?;
    drop(host);
    let delegated = env::var_os("ANSI_EXECUTOR_LEASE").is_some();
    let id = job["id"].clone();
    if delegated {
        job_call(&client, serde_json::json!({"action": "wait_on", "id": id}))?;
    }
    let result = follow_job_client(&database, &socket, job, jsonl, cancelled, received);
    if delegated {
        let _released = job_call(&client, serde_json::json!({"action": "wait_off", "id": id}));
    }
    result
}

struct QuestionClient {
    client: crate::host::IpcClient,
    owner: String,
    cancellation: Arc<AtomicBool>,
    pending: Option<(serde_json::Value, TerminalQuestion)>,
}

impl QuestionClient {
    fn new(socket: &Path, cancellation: Arc<AtomicBool>) -> Result<Self, CliError> {
        Ok(Self {
            client: crate::host::IpcClient::connect(socket).map_err(session_backend_error)?,
            owner: uuid::Uuid::new_v4().to_string(),
            cancellation,
            pending: None,
        })
    }

    fn poll(&mut self, session: &str) -> Result<(), crate::interpreter::InterpreterError> {
        let error = |message: String| {
            crate::interpreter::InterpreterError::from(crate::transcript::SessionError::invalid(
                message,
            ))
        };
        if self.cancellation.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some((question, dialog)) = &mut self.pending {
            dialog.show().map_err(|cause| error(cause.to_string()))?;
            let Some(answer) = dialog
                .try_answer()
                .map_err(|cause| error(cause.to_string()))?
            else {
                return Ok(());
            };
            job_call(
                &self.client,
                serde_json::json!({"action": "answer", "id": session,
                "question_id": question["question_id"], "owner": self.owner, "text": answer}),
            )
            .map_err(|cause| error(cause.to_string()))?;
            self.pending = None;
            return Ok(());
        }
        let value = job_call(
            &self.client,
            serde_json::json!({"action": "questions", "id": session}),
        )
        .map_err(|cause| error(cause.to_string()))?;
        let Some(question) = value["questions"]
            .as_array()
            .and_then(|questions| {
                questions
                    .iter()
                    .find(|question| question["answer"].is_null() && question["closed"] != true)
            })
            .cloned()
        else {
            return Ok(());
        };
        let text = question["text"].as_str().unwrap_or_default().to_owned();
        if env::var_os("ANSI_EXECUTOR_LEASE").is_some() {
            return Err(error(format!(
                "job-needs-input: {session}: {text}. Use ansi answer {session} 'answer', then ansi wait {session}; escalate with ansi ask if needed."
            )));
        }
        let claim = job_call(
            &self.client,
            serde_json::json!({"action": "claim_input", "id": session,
            "question_id": question["question_id"], "owner": self.owner, "pid": std::process::id()}),
        );
        if let Err(cause) = claim {
            if cause.to_string().contains("another live client") {
                return Ok(());
            }
            return Err(error(cause.to_string()));
        }
        let dialog = match TerminalQuestion::open(text) {
            Ok(dialog) => dialog,
            Err(cause) => {
                let _cancelled = self.client.request("session.cancel", serde_json::json!({
                    "session_id": session, "run_id": question["run"], "reason": "no controlling terminal is available for the question",
                }).as_object().unwrap().clone());
                return Err(error(format!(
                    "cannot ask without a controlling terminal: {cause}"
                )));
            }
        };
        self.pending = Some((question, dialog));
        Ok(())
    }
}

pub(super) fn configure_questions(
    host: &mut InteractiveHost,
    socket: &Path,
) -> Result<(), CliError> {
    let mut questions = QuestionClient::new(socket, host.cancellation_flag())?;
    host.set_question_poll(Box::new(move |session| questions.poll(session)));
    Ok(())
}

fn run_ask(client: &crate::host::IpcClient, question: &str) -> Result<u8, CliError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::job(Arc::clone(&cancelled), Arc::clone(&received))?;
    let question = job_call(
        client,
        serde_json::json!({"action": "ask", "text": question}),
    )?;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Ok(interruption_exit_code(&received));
        }
        let question = job_call(
            client,
            serde_json::json!({"action": "question_show", "question_id": question["question_id"]}),
        )?;
        if let Some(answer) = question["answer"]["text"].as_str()
            && question["ready"] != false
        {
            println!("{answer}");
            return Ok(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub(super) fn run_job_admin(
    shared: SharedArgs,
    action: &str,
    id: Option<String>,
    text: Option<String>,
    json: bool,
) -> Result<u8, CliError> {
    let database = super::inspect::database_path(shared.session_store)?;
    let workspace = super::inspect::canonical_workspace(shared.workspace.as_deref())?;
    let socket = super::serve::ensure_job_runtime(&workspace, &database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    if action == "ask" {
        return run_ask(
            &client,
            text.as_deref()
                .ok_or_else(|| usage_error("provide a question"))?,
        );
    }
    let value = job_call(
        &client,
        serde_json::json!({"action": action, "id": id, "text": text}),
    )?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(session_backend_error)?
        );
    } else if action == "list" {
        for job in value["jobs"].as_array().into_iter().flatten() {
            println!(
                "{}  {}  {}  {}",
                job["id"].as_str().unwrap_or_default(),
                job["status"].as_str().unwrap_or_default(),
                job["objective"].as_str().unwrap_or_default(),
                job["workspace"]["directory"].as_str().unwrap_or_default()
            );
        }
        for setup in value["setups"].as_array().into_iter().flatten() {
            println!(
                "{}  setup_failed  {}",
                setup["id"].as_str().unwrap_or_default(),
                setup["directory"].as_str().unwrap_or_default()
            );
        }
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&value).map_err(session_backend_error)?
        );
    }
    Ok(0)
}

pub(super) fn run_job_attachment(shared: SharedArgs, id: &str, json: bool) -> Result<u8, CliError> {
    let database = super::inspect::database_path(shared.session_store)?;
    let workspace = super::inspect::canonical_workspace(shared.workspace.as_deref())?;
    let socket = super::serve::ensure_job_runtime(&workspace, &database)?;
    let client = crate::host::IpcClient::connect(&socket).map_err(session_backend_error)?;
    let job = job_call(&client, serde_json::json!({"action": "show", "id": id}))?;
    let id = job["id"]
        .as_str()
        .ok_or_else(|| usage_error("job response has no stable ID"))?
        .to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let received = Arc::new(AtomicUsize::new(0));
    let _signal = CancellationSignal::job(Arc::clone(&cancelled), Arc::clone(&received))?;
    let delegated = env::var_os("ANSI_EXECUTOR_LEASE").is_some();
    if delegated {
        job_call(&client, serde_json::json!({"action": "wait_on", "id": id}))?;
    }
    let result = follow_job_client(&database, &socket, job, json, cancelled, received);
    if delegated {
        let _released = job_call(&client, serde_json::json!({"action": "wait_off", "id": id}));
    }
    result
}

fn follow_job_client(
    database: &Path,
    socket: &Path,
    job: serde_json::Value,
    json: bool,
    cancelled: Arc<AtomicBool>,
    received: Arc<AtomicUsize>,
) -> Result<u8, CliError> {
    let id = job["id"]
        .as_str()
        .ok_or_else(|| usage_error("the runtime returned no job ID"))?;
    let mut host = InteractiveHost::attach(
        InteractiveConfig {
            model: None,
            workspace: PathBuf::from(
                job["workspace"]["directory"]
                    .as_str()
                    .ok_or_else(|| usage_error("the job has no workspace"))?,
            ),
            database: database.to_path_buf(),
            agent: InteractiveAgent::BuiltIn { instructions: None },
            session: Some(id.to_owned()),
            name: None,
            step_budget: StepBudget::Unlimited,
        },
        socket,
    )
    .map_err(session_backend_error)?;
    configure_questions(&mut host, socket)?;
    let _signal = CancellationSignal::job(host.cancellation_flag(), Arc::clone(&received))?;
    let client = crate::host::IpcClient::connect(socket).map_err(session_backend_error)?;
    let mut output = CliOutput::job(1, json);
    let mut completion = TurnOutcome::Failed;
    let mut rendering = Ok(());
    let result = host.follow_job(
        &job,
        &mut || {
            let _status = job_call(&client, serde_json::json!({"action": "show", "id": id}))
                .map_err(|error| crate::transcript::SessionError::invalid(error.to_string()))?;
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
            return Ok(3);
        }
        return Err(session_backend_error(error));
    }
    if cancelled.load(Ordering::SeqCst) || received.load(Ordering::SeqCst) != 0 {
        return Ok(interruption_exit_code(&received));
    }
    Ok(match completion {
        TurnOutcome::Succeeded => 0,
        TurnOutcome::Failed => 1,
        TurnOutcome::Blocked => 3,
        TurnOutcome::Cancelled => 130,
    })
}
