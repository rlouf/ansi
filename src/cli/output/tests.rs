use super::TurnOutcome;
use crate::interpreter::{
    InterpreterError, InterpreterEvent, InterpreterOutcome, InterpreterRequest,
};

struct CompletedHost {
    completion: TurnOutcome,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl crate::interpreter::SessionHost for CompletedHost {
    fn submit(
        &mut self,
        _request: InterpreterRequest,
        emit: &mut dyn FnMut(InterpreterEvent),
    ) -> Result<InterpreterOutcome, InterpreterError> {
        emit(InterpreterEvent::TurnFinished {
            turn: 1,
            outcome: self.completion,
            steps: 1,
            elapsed_millis: 1,
        });
        Ok(InterpreterOutcome::Continue)
    }
    fn cancel(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn cancellation_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        std::sync::Arc::clone(&self.cancelled)
    }
    fn skill_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn next_turn(&self) -> u64 {
        2
    }
    fn session_name(&self) -> &str {
        "test-session"
    }
    fn session_display_name(&self) -> &str {
        "test-session"
    }
}

#[test]
fn reported_turn_outcome_overrides_successful_host_submission() {
    for completion in [
        TurnOutcome::Failed,
        TurnOutcome::Blocked,
        TurnOutcome::Cancelled,
    ] {
        let mut host = CompletedHost {
            completion,
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let mut output = super::CliOutput::Pipe(crate::ui::terminal::PipeOutput::new(
            1,
            crate::ui::OutputStyle::Plain,
        ));
        let result = super::submit_interpreter_request(
            &mut host,
            InterpreterRequest::Text(String::from("request")),
            Some(1),
            1,
            &mut output,
            None,
        )
        .unwrap();
        assert!(result.action.is_ok());
        assert_eq!(result.completion, completion);
    }
}

#[test]
fn one_shot_uses_inline_spacing_only_when_both_streams_are_terminals() {
    use super::{CliOutput, EventEncoding};
    use crate::ui::OutputStyle;
    use crate::ui::terminal::AnswerPlacement;

    match CliOutput::one_shot_for_streams(1, EventEncoding::Rendered, true, true, OutputStyle::Ansi)
    {
        CliOutput::OneShot(output) => {
            assert_eq!(output.answer_placement(), AnswerPlacement::Inline);
        }
        _ => panic!("expected OneShot output when both streams are terminals"),
    }

    for (stdout_terminal, stderr_terminal) in [(false, true), (true, false)] {
        match CliOutput::one_shot_for_streams(
            1,
            EventEncoding::Rendered,
            stdout_terminal,
            stderr_terminal,
            OutputStyle::Plain,
        ) {
            CliOutput::OneShot(output) => {
                assert_eq!(output.answer_placement(), AnswerPlacement::Stream);
            }
            _ => panic!("expected OneShot stream output when only one stream is a terminal"),
        }
    }

    assert!(matches!(
        CliOutput::one_shot_for_streams(
            1,
            EventEncoding::Rendered,
            false,
            false,
            OutputStyle::Plain
        ),
        CliOutput::Pipe(_)
    ));
    assert!(matches!(
        CliOutput::one_shot_for_streams(1, EventEncoding::JsonLines, true, true, OutputStyle::Ansi),
        CliOutput::Json
    ));
}
