//! Runs the terminal REPL against a credential-free mock host.
//!
//! Text input replays a scripted agent turn through the same compact presenter
//! the real CLI uses, so the transient activity stack, streamed answer, and
//! turn summary look exactly like a live session without a model or a shell.

use std::env;
use std::io;
use std::thread;
use std::time::Duration;

use ansi::interpreter::{ActionSummary, InterpreterCommand};
use ansi::ui::line::{
    ActivityKind, CommandOutcome, CommandResult, HumanTurnPresenter, InterpreterActivity,
    InterpreterEvent, MagicCommand, OutputStyle, PresentationMode, ReplEvent, ReplInput,
    ReplSession, TerminalRepl, TurnOutcome, magic_command_help,
};

type Presenter = HumanTurnPresenter<io::Stdout>;

const BEAT: Duration = Duration::from_millis(350);

struct MockHost;

impl MockHost {
    fn respond(&mut self, input: ReplInput, output: &mut Presenter) -> io::Result<HostAction> {
        match input {
            ReplInput::Text(_instruction) | ReplInput::UnknownCommand(_instruction) => {
                for event in scripted_agent_turn() {
                    output.render(&event)?;
                    thread::sleep(BEAT);
                }
                Ok(HostAction::Continue)
            }
            ReplInput::Shell(command) => {
                output.render(&InterpreterEvent::Notice(format!(
                    "mock host received `{command}`; nothing was executed"
                )))?;
                Ok(HostAction::Continue)
            }
            ReplInput::Magic(command) => self.magic(command, output),
        }
    }

    fn magic(&mut self, command: MagicCommand, output: &mut Presenter) -> io::Result<HostAction> {
        match command {
            MagicCommand::Help(topic) => {
                output.render(&InterpreterEvent::Notice(magic_command_help(topic)))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Interpreter(command) => {
                output.render(&InterpreterEvent::Notice(mock_notice(&command)))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Quit => Ok(HostAction::Quit),
        }
    }
}

fn mock_notice(command: &InterpreterCommand) -> String {
    match command {
        InterpreterCommand::History => {
            "reedline keeps input history for this demo process".to_owned()
        }
        InterpreterCommand::Show(turn) => format!("mock host would show turn {turn}"),
        InterpreterCommand::Output(turn) => {
            format!("mock host would show complete command output for turn {turn}")
        }
        InterpreterCommand::Fork(turn) => format!("mock host would fork from turn {turn}"),
        InterpreterCommand::Sessions => "main (current)".to_owned(),
        InterpreterCommand::Switch(session) => format!("mock host would switch to `{session}`"),
        InterpreterCommand::Name(Some(name)) => {
            format!("mock host would name the session `{name}`")
        }
        InterpreterCommand::Name(None) => "mock host would clear the session name".to_owned(),
        InterpreterCommand::Context => "mock context: no model is connected".to_owned(),
        InterpreterCommand::Skills => "mock host has no configured skills".to_owned(),
        InterpreterCommand::Request(turn) => {
            format!("mock request inspection for {turn:?}: no model is connected")
        }
        InterpreterCommand::RequestDiff { before, after } => {
            format!("mock request diff for turns {before} and {after}: no model is connected")
        }
        InterpreterCommand::Diff => "mock diff: no files were changed".to_owned(),
    }
}

fn scripted_agent_turn() -> Vec<InterpreterEvent> {
    vec![
        thinking(0),
        thinking(1_100),
        InterpreterEvent::ActionStarted(ActionSummary::Read {
            path: "src/parser.rs".into(),
        }),
        running(0),
        finished_running(40),
        InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: "parse_error".into(),
        }),
        running(0),
        finished_running(80),
        thinking(0),
        InterpreterEvent::ShellCommand("cargo test parser".into()),
        running(0),
        running(1_200),
        InterpreterEvent::CommandResult(CommandResult {
            outcome: CommandOutcome::Failed,
            exit_code: Some(101),
            duration_millis: 2_000,
            captured_lines: 186,
            capture_truncated: false,
            excerpt: vec![String::from("error: 2 tests failed")],
        }),
        thinking(0),
        InterpreterEvent::ActionStarted(ActionSummary::Edit {
            path: "src/parser.rs".into(),
        }),
        running(0),
        finished_running(30),
        InterpreterEvent::FileEdited("src/parser.rs".into()),
        InterpreterEvent::ActionStarted(ActionSummary::Edit {
            path: "tests/parser.rs".into(),
        }),
        running(0),
        finished_running(30),
        InterpreterEvent::FileEdited("tests/parser.rs".into()),
        InterpreterEvent::ShellCommand("cargo test parser".into()),
        running(0),
        InterpreterEvent::CommandResult(CommandResult {
            outcome: CommandOutcome::Succeeded,
            exit_code: Some(0),
            duration_millis: 900,
            captured_lines: 18,
            capture_truncated: false,
            excerpt: vec![String::from("✓ 18 passed")],
        }),
        thinking(0),
        InterpreterEvent::AssistantDelta("Fixed empty ".into()),
        InterpreterEvent::AssistantDelta("alternatives and added the regression test.".into()),
    ]
}

fn thinking(elapsed_millis: u64) -> InterpreterEvent {
    InterpreterEvent::Activity(InterpreterActivity {
        kind: ActivityKind::Thinking { attempt: 1 },
        elapsed_millis,
    })
}

fn running(elapsed_millis: u64) -> InterpreterEvent {
    InterpreterEvent::Activity(InterpreterActivity {
        kind: ActivityKind::Running,
        elapsed_millis,
    })
}

fn finished_running(elapsed_millis: u64) -> InterpreterEvent {
    InterpreterEvent::ActivityFinished(InterpreterActivity {
        kind: ActivityKind::Running,
        elapsed_millis,
    })
}

enum HostAction {
    Continue,
    Quit,
}

fn main() -> io::Result<()> {
    let directory = env::current_dir()?;
    let header = format!("{} · mock", directory.display());
    let mut session = ReplSession::new(header, 12);
    let mut repl = TerminalRepl::new();
    let output = io::stdout();
    let style = OutputStyle::detect(&output);
    let mut output = HumanTurnPresenter::new(output, session.next_turn(), style);
    let mut host = MockHost;

    loop {
        let event = repl.read_event(&session)?;
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                let input = submission.into_input();
                let mode = match &input {
                    ReplInput::Text(_) | ReplInput::UnknownCommand(_) => {
                        PresentationMode::CompactAgentTurn
                    }
                    ReplInput::Shell(_) | ReplInput::Magic(_) => PresentationMode::Detailed,
                };
                output.begin_submission(turn.unwrap_or(session.next_turn()), mode)?;
                let action = host.respond(input, &mut output)?;
                output.finish_turn(TurnOutcome::Succeeded)?;
                if let Some(turn) = turn {
                    session.set_next_turn(turn + 1);
                }
                match action {
                    HostAction::Continue => {}
                    HostAction::Quit => break,
                }
            }
            ReplEvent::InputCancelled => {}
            ReplEvent::CancelRequested => {
                output.render(&InterpreterEvent::Status("cancellation requested".into()))?;
            }
            ReplEvent::QuitRequested => break,
            ReplEvent::ParseError(error) => {
                output.render(&InterpreterEvent::Error(error.to_string()))?;
            }
        }
    }

    output.flush()
}
