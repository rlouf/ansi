//! Runs the terminal REPL against a credential-free mock host.

use std::env;
use std::io;

use ansi::repl::{
    CommandOutcome, CommandResult, MagicCommand, OutputStyle, ReplEvent, ReplInput, ReplOutput,
    ReplRenderer, ReplSession, TerminalRepl,
};

struct MockHost;

impl MockHost {
    fn respond(
        &mut self,
        input: ReplInput,
        output: &mut ReplRenderer<io::Stdout>,
    ) -> io::Result<HostAction> {
        match input {
            ReplInput::Text(_instruction) => {
                output.render(&ReplOutput::ShellCommand("cargo test parser".into()))?;
                output.render(&ReplOutput::CommandResult(CommandResult {
                    outcome: CommandOutcome::Failed,
                    exit_code: Some(101),
                    duration_millis: 2_000,
                    captured_lines: 186,
                    capture_truncated: false,
                    excerpt: vec![String::from("error: 2 tests failed")],
                }))?;
                output.render(&ReplOutput::FileEdited("src/parser.rs".into()))?;
                output.render(&ReplOutput::FileEdited("tests/parser.rs".into()))?;
                output.render(&ReplOutput::ShellCommand("cargo test parser".into()))?;
                output.render(&ReplOutput::CommandResult(CommandResult {
                    outcome: CommandOutcome::Succeeded,
                    exit_code: Some(0),
                    duration_millis: 900,
                    captured_lines: 18,
                    capture_truncated: false,
                    excerpt: vec![String::from("✓ 18 passed")],
                }))?;
                output.render(&ReplOutput::AssistantDelta("Fixed empty ".into()))?;
                output.render(&ReplOutput::AssistantDelta(
                    "alternatives and added the regression test.".into(),
                ))?;
                output.flush()?;
                Ok(HostAction::Continue)
            }
            ReplInput::Shell(command) => {
                output.render(&ReplOutput::Notice(format!(
                    "mock host received `{command}`; nothing was executed"
                )))?;
                Ok(HostAction::Continue)
            }
            ReplInput::Magic(command) => self.magic(command, output),
        }
    }

    fn magic(
        &mut self,
        command: MagicCommand,
        output: &mut ReplRenderer<io::Stdout>,
    ) -> io::Result<HostAction> {
        match command {
            MagicCommand::Help => {
                output.render(&ReplOutput::Notice(
                    "%help %history %show N %output N %fork N %sessions %switch SESSION %context %request [N] %request diff A B %diff %quit"
                        .into(),
                ))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::History => {
                output.render(&ReplOutput::Notice(
                    "reedline keeps input history for this demo process".into(),
                ))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Show(turn) => {
                output.render(&ReplOutput::Notice(format!(
                    "mock host would show turn {turn}"
                )))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Output(turn) => {
                output.render(&ReplOutput::Notice(format!(
                    "mock host would show complete command output for turn {turn}"
                )))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Fork(turn) => {
                output.render(&ReplOutput::Notice(format!(
                    "mock host would fork from turn {turn}"
                )))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Sessions => {
                output.render(&ReplOutput::Notice("main (current)".into()))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Switch(session) => {
                output.render(&ReplOutput::Notice(format!(
                    "mock host would switch to `{session}`"
                )))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Context => {
                output.render(&ReplOutput::Notice(
                    "mock context: no model is connected".into(),
                ))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Skills => {
                output.render(&ReplOutput::Notice(
                    "mock host has no configured skills".into(),
                ))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Request(turn) => {
                output.render(&ReplOutput::Notice(format!(
                    "mock request inspection for {turn:?}: no model is connected"
                )))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::RequestDiff { before, after } => {
                output.render(&ReplOutput::Notice(format!(
                    "mock request diff for turns {before} and {after}: no model is connected"
                )))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Diff => {
                output.render(&ReplOutput::Notice(
                    "mock diff: no files were changed".into(),
                ))?;
                Ok(HostAction::Continue)
            }
            MagicCommand::Quit => Ok(HostAction::Quit),
        }
    }
}

enum HostAction {
    Continue,
    Quit,
}

fn main() -> io::Result<()> {
    let directory = env::current_dir()?;
    let header = format!("{} · mock", directory.display());
    let mut session = ReplSession::new(header, "main", 12);
    let mut repl = TerminalRepl::new();
    let output = io::stdout();
    let style = OutputStyle::detect(&output);
    let mut output = ReplRenderer::new(output, session.next_turn(), style);
    let mut host = MockHost;

    loop {
        let event = repl.read_event(&session)?;
        match event {
            ReplEvent::Submitted(submission) => {
                let turn = submission.turn();
                output.set_turn(turn.unwrap_or(session.next_turn()))?;
                let action = host.respond(submission.into_input(), &mut output)?;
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
                output.render(&ReplOutput::Status("cancellation requested".into()))?;
            }
            ReplEvent::QuitRequested => break,
            ReplEvent::ParseError(error) => {
                output.render(&ReplOutput::Error(error.to_string()))?;
            }
        }
    }

    output.flush()
}
