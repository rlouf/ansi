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
