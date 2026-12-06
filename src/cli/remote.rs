//! Terminal sessions on an existing runtime. No local project discovery.
use super::output::{CliOutput, EventEncoding, submit_interpreter_request};
use super::{CliError, session_backend_error, usage_error};
use ansi_interpreter::{
    InterpreterCommand, InterpreterError, InterpreterEvent, InterpreterInspection,
    InterpreterOutcome, InterpreterRequest, SessionError, SessionHost, ShowTarget, TurnOutcome,
};
use ansi_remote::{Runtime, Session, endpoint};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Read, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "ansi",
    about = "Use a provisioned ANSI runtime over 9P. TCP has no authentication or TLS. Use a trusted tunnel.",
    subcommand_precedence_over_arg = true
)]
struct Options {
    /// unix:///absolute/socket or tcp://HOST:PORT.
    #[arg(long, value_name = "ENDPOINT")]
    connect: String,
    /// Select a declared server-side agent for the first turn.
    #[arg(long, conflicts_with = "resume")]
    agent: Option<String>,
    /// Resume by session ID, unique prefix or name.
    #[arg(long)]
    resume: Option<String>,
    /// Send a JSON object alongside the first prompt.
    #[arg(long, value_parser = |s: &str| serde_json::from_str::<Value>(s))]
    input: Option<Value>,
    /// Retry key for this prompt.
    #[arg(long)]
    key: Option<String>,
    /// Print the submission receipt without waiting for completion.
    #[arg(long, conflicts_with = "jsonl")]
    no_wait: bool,
    /// Emit interpreter events as JSON lines.
    #[arg(long)]
    jsonl: bool,
    #[command(subcommand)]
    command: Option<Action>,
    /// Omit to enter the terminal, or supply text on stdin.
    prompt: Option<String>,
}
#[derive(Subcommand)]
enum Action {
    /// List retained sessions as JSON.
    Ls,
    /// Show active agents and runtime health.
    Status,
    /// Replay the durable transcript as JSON.
    Show { session: String },
    /// Cancel only the specified run from a submission receipt.
    Cancel { session: String, run: String },
}
fn print_json(value: Value) -> Result<u8, CliError> {
    writeln!(io::stdout().lock(), "{value}")?;
    Ok(0)
}

pub(super) fn run(args: Vec<std::ffi::OsString>) -> Result<u8, CliError> {
    let options = Options::parse_from(args);
    let runtime = Runtime::connect(endpoint(&options.connect).map_err(session_backend_error)?)
        .map_err(session_backend_error)?;
    if let Some(command) = options.command {
        if options.agent.is_some()
            || options.resume.is_some()
            || options.input.is_some()
            || options.key.is_some()
            || options.no_wait
            || options.jsonl
            || options.prompt.is_some()
        {
            return Err(usage_error(
                "session options require a prompt or interactive session",
            ));
        }
        return match command {
            Action::Ls => print_json(json!(runtime.sessions().map_err(session_backend_error)?)),
            Action::Status => print_json(runtime.status().map_err(session_backend_error)?),
            Action::Show { session } => {
                let selected = runtime.resume(&session).map_err(session_backend_error)?;
                print_json(json!(
                    runtime.history(&selected).map_err(session_backend_error)?
                ))
            }
            Action::Cancel { session, run } => {
                let selected = runtime.resume(&session).map_err(session_backend_error)?;
                runtime
                    .cancel(&selected, &run)
                    .map_err(session_backend_error)?;
                Ok(0)
            }
        };
    }
    let mut session = match (options.agent, options.resume) {
        (Some(agent), None) => runtime.spawn(&agent),
        (None, Some(selector)) => runtime.resume(&selector),
        _ => return Err(usage_error("provide --agent NAME or --resume SESSION")),
    }
    .map_err(session_backend_error)?;
    let prompt = match options.prompt {
        Some(text) if text != "-" => Some(text),
        _ if !io::stdin().is_terminal() => {
            let mut text = String::new();
            io::stdin().read_to_string(&mut text)?;
            if text.trim().is_empty() {
                return Err(usage_error("empty prompt"));
            }
            Some(text)
        }
        _ => None,
    };
    if options.no_wait {
        let text = prompt.ok_or_else(|| usage_error("--no-wait requires a prompt"))?;
        let key = options.key.unwrap_or_else(|| Uuid::new_v4().to_string());
        let receipt = runtime
            .send(&mut session, &text, options.input.as_ref(), &key)
            .map_err(session_backend_error)?;
        return print_json(json!({"session":session.id(),"key":key,"queued":receipt}));
    }
    let next = runtime.next_turn(&session).map_err(session_backend_error)?;
    let mut host = Host {
        runtime,
        session,
        next,
        key: options.key,
        input: options.input,
        cancel: Arc::default(),
    };
    let format = EventEncoding::from_jsonl_flag(options.jsonl);
    let signal =
        signal_hook::flag::register(signal_hook::consts::SIGINT, host.cancellation_flag())?;
    let result = run_terminal(&mut host, prompt, format);
    signal_hook::low_level::unregister(signal);
    result
}

fn run_terminal(
    host: &mut Host,
    prompt: Option<String>,
    format: EventEncoding,
) -> Result<u8, CliError> {
    let next = host.next_turn();
    let Some(prompt) = prompt else {
        if !io::stdout().is_terminal() || matches!(format, EventEncoding::JsonLines) {
            return Err(usage_error("provide a prompt or run in a terminal"));
        }
        let mut output = CliOutput::new(next, format, ansi_ui::DetailHint::ReplShow);
        let header = format!("remote · {}", host.session_name());
        super::repl::run_interactive(
            host,
            None,
            header,
            &mut output,
            None,
            &AtomicUsize::new(0),
            |_| Ok(None),
        )?;
        output.finish()?;
        return Ok(0);
    };
    let mut output = CliOutput::one_shot(next, format);
    let result = submit_interpreter_request(
        host,
        InterpreterRequest::Text(prompt),
        Some(next),
        next,
        &mut output,
        None,
    )?;
    output.finish()?;
    Ok(match result.completion {
        TurnOutcome::Succeeded => 0,
        TurnOutcome::Cancelled => 130,
        _ => 1,
    })
}
struct Host {
    runtime: Runtime,
    session: Session,
    next: u64,
    key: Option<String>,
    input: Option<Value>,
    cancel: Arc<AtomicBool>,
}
fn failure(error: io::Error) -> SessionError {
    SessionError::io(error.to_string())
}
impl SessionHost for Host {
    fn submit(
        &mut self,
        request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        match request {
            InterpreterRequest::Text(text) => {
                self.cancel.store(false, Ordering::SeqCst);
                let key = self
                    .key
                    .take()
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                self.runtime
                    .prompt(
                        &mut self.session,
                        &text,
                        self.input.take().as_ref(),
                        &key,
                        &self.cancel,
                        &mut |event| {
                            if let InterpreterEvent::TurnStarted { turn, .. } = &event {
                                self.next = turn.saturating_add(1);
                            }
                            emit(event);
                        },
                    )
                    .map_err(failure)?;
            }
            InterpreterRequest::Command(InterpreterCommand::Show(ShowTarget::Turn(number))) => {
                let mut history = self.runtime.history(&self.session).map_err(failure)?;
                let turn = match number {
                    Some(n) => history.into_iter().find(|t| t.turn == n),
                    None => history.pop(),
                }
                .ok_or_else(|| SessionError::not_found("no matching turn"))?;
                emit(InterpreterEvent::Inspection(InterpreterInspection::Turn(
                    Box::new(turn),
                )));
            }
            InterpreterRequest::Command(InterpreterCommand::Fork(turn)) => {
                self.session = self.runtime.fork(&self.session, turn).map_err(failure)?;
                self.next = self.runtime.next_turn(&self.session).map_err(failure)?;
                return Ok(InterpreterOutcome::SessionChanged(
                    self.session.id().to_owned(),
                ));
            }
            InterpreterRequest::Command(_) => {
                return Err(SessionError::invalid(
                    "remote sessions support /show TURN and /fork TURN",
                )
                .into());
            }
        }
        Ok(InterpreterOutcome::Continue)
    }
    fn cancel(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    fn cancellation_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
    fn disconnection_flag(&self) -> Arc<AtomicBool> {
        self.session.disconnection_flag()
    }
    fn skill_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn next_turn(&self) -> u64 {
        self.next
    }
    fn session_name(&self) -> &str {
        self.session.id()
    }
    fn session_display_name(&self) -> &str {
        self.session.id()
    }
}
