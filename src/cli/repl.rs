//! Owns terminal editing, parsed REPL requests, and interactive prompt state.

use crate::interpreter::{InterpreterEvent, InterpreterOutcome, SessionHost, TurnOutcome};
use crate::ui::line::{LineAction, PresentationMode, ReplEvent, ReplSession, TerminalRepl};

use super::CliError;
use super::output::{CliOutput, submit_interpreter_request};

pub(super) fn run_interactive(
    backend: &mut dyn SessionHost,
    header: String,
    output: &mut CliOutput,
    mut initial: Option<String>,
    received: &std::sync::atomic::AtomicUsize,
    observation: Option<(Box<dyn crate::host::JournalRead + Send>, &str)>,
) -> Result<(), CliError> {
    let mut session = ReplSession::new(header, backend.next_turn());
    let mut terminal = TerminalRepl::with_skill_names(&backend.skill_names());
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
                let action = submit_interpreter_request(
                    backend,
                    request,
                    turn,
                    session.next_turn(),
                    output,
                )?;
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
    args: super::args::ReplArgs,
    shared: super::args::SharedArgs,
) -> Result<u8, CliError> {
    use super::session::{CancellationSignal, Signals};
    use std::sync::{Arc, atomic::AtomicUsize};
    let socket = match args.attach {
        Some(socket) => socket,
        None => {
            let database =
                super::session::attachment_database(shared.session_store, &args.session)?;
            super::session::served_socket(&database)?.ok_or_else(|| {
                std::io::Error::other(
                    "no runtime serves this session; start its runtime before attaching",
                )
            })?
        }
    };
    let mut host = crate::host::InteractiveHost::connect_session(&socket, &args.session)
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
        crate::ui::DetailHint::SessionsShow {
            session: host.session_name().into(),
        },
    );
    let header = format!("{} · {}", host.workspace().display(), host.session_name());
    let frontend = host.frontend_id().to_owned();
    let journal = host
        .observer_journal(None)
        .map_err(super::session_backend_error)?;
    run_interactive(
        &mut host,
        header,
        &mut output,
        None,
        &received,
        Some((journal, &frontend)),
    )?;
    output.finish()?;
    Ok(0)
}
