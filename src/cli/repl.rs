//! Owns terminal editing, parsed REPL requests, and interactive prompt state.

use crate::interpreter::{InterpreterEvent, InterpreterOutcome, SessionHost, TurnOutcome};
use crate::ui::line::{LineAction, PresentationMode, ReplEvent, ReplSession, TerminalRepl};

use super::CliError;
use super::output::{CliOutput, submit_interpreter_request};

pub(super) fn run_interactive(
    backend: &mut dyn SessionHost,
    workspace: &std::path::Path,
    header: String,
    output: &mut CliOutput,
    mut initial: Option<String>,
    received: &std::sync::atomic::AtomicUsize,
    observation: Option<(Box<dyn crate::host::JournalRead + Send>, &str)>,
) -> Result<(), CliError> {
    let mut session = ReplSession::new(header, backend.next_turn());
    let mut terminal = TerminalRepl::with_context(&backend.skill_names(), Some(workspace));
    let selected = std::sync::Arc::new(std::sync::Mutex::new(backend.session_name().to_owned()));
    if let Some((journal, frontend)) = observation {
        let observer =
            super::observer::Observer::new(journal, frontend, std::sync::Arc::clone(&selected))?;
        terminal.observe(Box::new(observer));
    }
    loop {
        *selected
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))? =
            backend.session_name().to_owned();
        session.set_next_turn(backend.next_turn());
        received.store(0, std::sync::atomic::Ordering::SeqCst);
        backend
            .cancellation_flag()
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let event = match initial.take() {
            Some(input) => {
                terminal.display_submission(&session, &input)?;
                ReplEvent::Submitted(crate::ui::line::ReplSubmission::new(
                    crate::ui::line::ReplInput::Text(input),
                    session.next_turn(),
                ))
            }
            None => terminal
                .read_event(&session)
                .map_err(terminal_input_error)?,
        };
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                let request = match submission.into_input().into_action() {
                    LineAction::Quit => return Ok(()),
                    LineAction::ShowHelp(help) => {
                        output.begin_submission(
                            turn.unwrap_or(session.next_turn()),
                            PresentationMode::Detailed,
                        )?;
                        output.render(&InterpreterEvent::Notice(help))?;
                        output.finish_turn(TurnOutcome::Succeeded)?;
                        continue;
                    }
                    LineAction::Submit(request) => request,
                    LineAction::NoticeAndSubmit { notice, request } => {
                        output.render(&InterpreterEvent::Notice(notice))?;
                        request
                    }
                };
                let action = {
                    let mut input = terminal.execution_input()?;
                    submit_interpreter_request(
                        backend,
                        request,
                        turn,
                        session.next_turn(),
                        output,
                        Some(&mut input),
                    )?
                };
                session.set_next_turn(backend.next_turn());
                if let Ok(InterpreterOutcome::SessionChanged(_name)) = &action.action {
                    session.set_context(backend.session_display_name());
                }
            }
            ReplEvent::InputCancelled => {}
            ReplEvent::CancelRequested => {
                backend.cancel();
                output.render(&InterpreterEvent::Status(
                    "cancellation requested".to_owned(),
                ))?;
            }
            ReplEvent::QuitRequested => return Ok(()),
            ReplEvent::ParseError(error) => {
                output.render(&InterpreterEvent::Error(error.to_string()))?;
            }
        }
    }
}

fn terminal_input_error(error: impl std::fmt::Display) -> CliError {
    CliError::Io {
        message: error.to_string(),
    }
}

pub(super) fn attach(
    args: super::args::AttachArgs,
    shared: super::args::SharedArgs,
) -> Result<u8, CliError> {
    use super::session::{CancellationSignal, Signals};
    use std::sync::{Arc, atomic::AtomicUsize};
    let session_selector = match args.session {
        Some(session) => session,
        None => match super::inspect::pick_workspace_session(&shared, "Attach to session")? {
            Some(session) => session,
            None => return Ok(130),
        },
    };
    let database =
        super::session::attachment_database(shared.session_store.clone(), &session_selector)?;
    let workspace = shared.workspace()?;
    let client = super::session_control::SessionControlClient::ensure(&workspace, &database)?;
    let mut host =
        crate::host::InteractiveHost::connect_session(client.socket(), &session_selector)
            .map_err(super::session_backend_error)?;
    let received = Arc::new(AtomicUsize::new(0));
    let _signals = CancellationSignal::register(
        host.cancellation_flag(),
        Arc::clone(&received),
        Signals::Interrupt,
    )?;
    let mut output = CliOutput::new(
        host.next_turn(),
        super::output::EventEncoding::Rendered,
        crate::ui::DetailHint::ReplShow,
    );
    let mut header = format!(
        "{} · {}",
        host.workspace().display(),
        host.session_display_name()
    );
    if let Some(model) = host.model_name() {
        header.push_str(&format!(" · {model}"));
    }
    let workspace_path = host.workspace().to_path_buf();
    let frontend = host.frontend_id().to_owned();
    let journal = host
        .observer_journal()
        .map_err(super::session_backend_error)?;
    run_interactive(
        &mut host,
        &workspace_path,
        header,
        &mut output,
        None,
        &received,
        Some((journal, &frontend)),
    )?;
    output.finish()?;
    Ok(0)
}
