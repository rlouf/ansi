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
) -> Result<(), CliError> {
    let mut session = ReplSession::new(header, backend.next_turn());
    let mut terminal = TerminalRepl::with_skill_names(&backend.skill_names());
    loop {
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
