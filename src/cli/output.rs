use super::*;

pub(super) enum CliOutput {
    Human(HumanTurnPresenter<io::Stdout>),
    Raw { assistant: String },
    Json,
}

impl CliOutput {
    pub(super) fn new(turn: u64, json: bool) -> Self {
        if json {
            return Self::Json;
        }
        let stdout = io::stdout();
        if stdout.is_terminal() {
            let style = OutputStyle::detect(&stdout);
            return Self::Human(HumanTurnPresenter::new(stdout, turn, style));
        }
        Self::Raw {
            assistant: String::new(),
        }
    }

    pub(super) fn is_human(&self) -> bool {
        match self {
            Self::Human(_renderer) => true,
            Self::Raw {
                assistant: _assistant,
            } => false,
            Self::Json => false,
        }
    }

    pub(super) fn begin_submission(&mut self, turn: u64, mode: PresentationMode) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.begin_submission(turn, mode),
            Self::Raw {
                assistant: _assistant,
            } => Ok(()),
            Self::Json => Ok(()),
        }
    }

    pub(super) fn render(&mut self, output: &InterpreterEvent) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.render(output),
            Self::Raw { assistant } => {
                match output {
                    InterpreterEvent::AssistantText(text) => {
                        assistant.clear();
                        assistant.push_str(text);
                    }
                    InterpreterEvent::AssistantDelta(text) => assistant.push_str(text),
                    InterpreterEvent::ShellCommand(command) => {
                        assistant.clear();
                        let width = DEFAULT_COMMAND_COLUMNS.saturating_sub(2);
                        eprintln!("$ {}", command_preview(command, width));
                    }
                    InterpreterEvent::CommandOutput(output) => eprintln!("{output}"),
                    InterpreterEvent::CommandResult(result) => eprintln!("{}", result.rendered()),
                    InterpreterEvent::Activity(_activity)
                    | InterpreterEvent::ActivityFinished(_activity) => {}
                    InterpreterEvent::FileEdited(path) => {
                        assistant.clear();
                        eprintln!("> edited {}", path.display());
                    }
                    InterpreterEvent::Status(status) => {
                        assistant.clear();
                        eprintln!("{status}");
                    }
                    InterpreterEvent::Inspection(inspection) => {
                        assistant.clear();
                        eprintln!(
                            "{}",
                            crate::ui::line::inspection::render_inspection(inspection)
                        );
                    }
                    InterpreterEvent::Notice(notice) => eprintln!("{notice}"),
                    InterpreterEvent::Error(error) => eprintln!("error: {error}"),
                }
                Ok(())
            }
            Self::Json => {
                let output = serde_json::to_string(&json!({
                    "schema": "ansi.runtime_event.v1",
                    "event": runtime_output_value(output),
                }))
                .map_err(|error| io::Error::other(error.to_string()))?;
                let mut stdout = io::stdout().lock();
                writeln!(stdout, "{output}")?;
                stdout.flush()
            }
        }
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.flush(),
            Self::Raw { assistant } => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(assistant.as_bytes())?;
                if !assistant.is_empty() && !assistant.ends_with('\n') {
                    stdout.write_all(b"\n")?;
                }
                stdout.flush()
            }
            Self::Json => io::stdout().flush(),
        }
    }

    pub(super) fn finish_turn(&mut self, completion: TurnCompletion) -> io::Result<()> {
        match self {
            Self::Human(presenter) => presenter.finish_turn(completion),
            Self::Raw {
                assistant: _assistant,
            } => Ok(()),
            Self::Json => io::stdout().flush(),
        }
    }
}

pub(super) fn submit_interpreter_request<M, T>(
    backend: &mut Interpreter<M, T>,
    request: InterpreterRequest,
    turn: Option<u64>,
    fallback_turn: u64,
    output: &mut CliOutput,
) -> Result<Result<InterpreterOutcome, InterpreterError>, CliError>
where
    M: ConversationModel,
    T: crate::runtime::agent::AgentEnvironment,
{
    let mode = presentation_mode(&request);
    output
        .begin_submission(turn.unwrap_or(fallback_turn), mode)
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    let mut render_error = None;
    let mut emit = |event| {
        if render_error.is_some() {
            return;
        }
        if let Err(error) = output.render(&event) {
            render_error = Some(error);
        }
    };
    let action = backend.submit(request, &mut emit);
    if let Some(error) = render_error {
        return Err(CliError::Io {
            message: error.to_string(),
        });
    }
    if let Err(error) = &action {
        output
            .render(&InterpreterEvent::Error(error.to_string()))
            .map_err(|error| CliError::Io {
                message: error.to_string(),
            })?;
    }
    output
        .finish_turn(turn_completion(&action))
        .map_err(|error| CliError::Io {
            message: error.to_string(),
        })?;
    Ok(action)
}

fn presentation_mode(request: &InterpreterRequest) -> PresentationMode {
    match request {
        InterpreterRequest::Text(_text) => PresentationMode::CompactAgentTurn,
        InterpreterRequest::Shell(_command) => PresentationMode::Detailed,
        InterpreterRequest::Command(_command) => PresentationMode::Detailed,
    }
}

fn turn_completion(action: &Result<InterpreterOutcome, InterpreterError>) -> TurnCompletion {
    let Err(error) = action else {
        return TurnCompletion::Succeeded;
    };
    if let InterpreterError::Agent(CodingAgentError::Model(ModelError::Cancelled)) = error {
        return TurnCompletion::Cancelled;
    }
    TurnCompletion::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_agent_text_uses_compact_presentation() {
        assert_eq!(
            presentation_mode(&InterpreterRequest::Text(String::from("fix it"))),
            PresentationMode::CompactAgentTurn
        );
        assert_eq!(
            presentation_mode(&InterpreterRequest::Shell(
                crate::ui::line::UserShellCommand::Captured(String::from("cargo test")),
            )),
            PresentationMode::Detailed
        );
        assert_eq!(
            presentation_mode(&InterpreterRequest::Command(
                crate::interpreter::InterpreterCommand::Show(1),
            )),
            PresentationMode::Detailed
        );
    }

    #[test]
    fn completion_distinguishes_success_failure_and_cancellation() {
        assert_eq!(
            turn_completion(&Ok(InterpreterOutcome::Continue)),
            TurnCompletion::Succeeded
        );
        assert_eq!(
            turn_completion(&Err(InterpreterError::StepLimit { limit: 1 })),
            TurnCompletion::Failed
        );
        assert_eq!(
            turn_completion(&Err(InterpreterError::Agent(CodingAgentError::Model(
                ModelError::Cancelled,
            )))),
            TurnCompletion::Cancelled
        );
    }
}
