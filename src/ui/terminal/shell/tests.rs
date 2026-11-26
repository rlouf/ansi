//! Checks what a shell-run turn writes to each stream: tool rows, the retained
//! final screen, and answers and artifacts kept byte-exact.

use super::{AnswerPlacement, MAX_ASSISTANT_BYTES, ShellOutput, TurnOutcome};
use crate::interpreter::InterpreterEvent;

#[test]
fn one_shot_keeps_tool_rows_and_prints_a_plain_answer_without_a_summary() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Ansi,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    for event in completed_command("cargo test", crate::interpreter::CommandOutcome::Succeeded) {
        output.render(&event).unwrap();
    }
    output
        .render(&InterpreterEvent::AssistantText("All tests pass.".into()))
        .unwrap();
    output.finish_one_shot(TurnOutcome::Succeeded).unwrap();
    let (trace, answer) = output.into_inner().unwrap();
    assert_eq!(answer, b"All tests pass.\n");
    let trace = screen(&trace);
    assert!(trace.contains("✓ ran · $ cargo test"), "{trace}");
    assert!(!trace.contains("command passed"), "{trace}");
    assert!(!trace.contains("for details"), "{trace}");
}

#[test]
fn one_shot_inline_separates_activity_answer_and_next_prompt() {
    use std::io::{self, Write};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct SharedTerminal(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedTerminal {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let combined = SharedTerminal::default();
    let mut output = ShellOutput::new(
        combined.clone(),
        combined.clone(),
        1,
        crate::ui::OutputStyle::Ansi,
        AnswerPlacement::Inline,
    );
    output.begin_submission(1).unwrap();
    for event in completed_command("cargo test", crate::interpreter::CommandOutcome::Succeeded) {
        output.render(&event).unwrap();
    }
    output
        .render(&InterpreterEvent::AssistantText("All tests pass.".into()))
        .unwrap();
    output.finish_one_shot(TurnOutcome::Succeeded).unwrap();

    let rendered = screen(&combined.0.lock().unwrap());
    assert!(
        rendered.contains("✓ ran · $ cargo test\n\nAll tests pass."),
        "expected blank line between actions and answer:\n{rendered:?}"
    );
    assert!(
        combined.0.lock().unwrap().ends_with(b"All tests pass.\n\n"),
        "expected trailing blank line before next prompt:\n{:?}",
        String::from_utf8_lossy(&combined.0.lock().unwrap())
    );

    // Without tool activity, there is no leading blank line before the answer,
    // while the trailing blank line before the next prompt is still present.
    let combined_no_activity = SharedTerminal::default();
    let mut plain = ShellOutput::new(
        combined_no_activity.clone(),
        combined_no_activity.clone(),
        1,
        crate::ui::OutputStyle::Ansi,
        AnswerPlacement::Inline,
    );
    plain.begin_submission(1).unwrap();
    plain
        .render(&InterpreterEvent::AssistantText("Hello.".into()))
        .unwrap();
    plain.finish_one_shot(TurnOutcome::Succeeded).unwrap();
    assert_eq!(
        combined_no_activity.0.lock().unwrap().as_slice(),
        b"Hello.\n\n"
    );
}

#[test]
fn one_shot_discards_an_unfinished_answer_on_failure() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Plain,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    output
        .render(&InterpreterEvent::AssistantDelta("unfinished".into()))
        .unwrap();
    output
        .render(&InterpreterEvent::Error("model failed".into()))
        .unwrap();
    output.finish_one_shot(TurnOutcome::Failed).unwrap();
    let (trace, answer) = output.into_inner().unwrap();
    assert!(answer.is_empty());
    assert!(String::from_utf8(trace).unwrap().contains("model failed"));
}

fn screen(bytes: &[u8]) -> String {
    let mut terminal = vt100::Parser::new(80, 120, 0);
    for byte in bytes {
        if *byte == b'\n' {
            terminal.process(b"\r");
        }
        terminal.process(&[*byte]);
    }
    terminal.screen().contents()
}

fn completed_command(
    command: &str,
    outcome: crate::interpreter::CommandOutcome,
) -> [InterpreterEvent; 2] {
    [
        InterpreterEvent::ShellCommand(command.to_owned()),
        InterpreterEvent::CommandResult(crate::interpreter::CommandResult {
            outcome,
            exit_code: Some(
                if outcome == crate::interpreter::CommandOutcome::Succeeded {
                    0
                } else {
                    1
                },
            ),
            duration_millis: 140,
            captured_lines: 30,
            capture_truncated: false,
            excerpt: vec![String::from("private captured evidence")],
        }),
    ]
}

#[test]
fn final_shell_screen_retains_only_the_visible_completed_tail_above_the_answer() {
    use crate::interpreter::{ActivityKind, CommandOutcome, InterpreterActivity};
    for terminal_answer in [true, false] {
        let mut output = ShellOutput::new(
            b"earlier shell output\n$ ansi task".to_vec(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Ansi,
            AnswerPlacement::for_streams(terminal_answer, true),
        );
        output.begin_submission(1).unwrap();
        for command in 1..=7 {
            let outcome = if command == 6 {
                CommandOutcome::Failed
            } else {
                CommandOutcome::Succeeded
            };
            for event in completed_command(&format!("command-{command}"), outcome) {
                output.render(&event).unwrap();
            }
        }
        output
            .render(&InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 1_000,
            }))
            .unwrap();
        output
            .render(&InterpreterEvent::AssistantText(String::from(
                "Final answer",
            )))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        output.flush().unwrap();
        output.begin_submission(2).unwrap();
        output
            .render(&InterpreterEvent::AssistantText(String::from(
                "Next answer",
            )))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = screen(&trace);
        assert!(
            trace.starts_with("earlier shell output\n$ ansi task"),
            "{trace}"
        );
        assert_eq!(trace.matches("… 4 earlier actions").count(), 1, "{trace}");
        assert!(!trace.contains("command-4"), "{trace}");
        for row in [
            "✓ ran · $ command-5",
            "✗ failed · $ command-6",
            "✓ ran · $ command-7",
        ] {
            assert_eq!(trace.matches(row).count(), 1, "{trace}");
        }
        assert!(!trace.contains("thinking"), "{trace}");
        assert!(!trace.contains("running"), "{trace}");
        assert!(!trace.contains("private captured evidence"), "{trace}");
        if terminal_answer {
            assert!(artifact.is_empty());
            assert!(
                trace.find("command-7").unwrap() < trace.find("    Final answer").unwrap(),
                "{trace}"
            );
            assert_eq!(trace.matches("Final answer").count(), 1, "{trace}");
            assert_eq!(trace.matches("Next answer").count(), 1, "{trace}");
        } else {
            assert_eq!(artifact, b"Final answerNext answer");
            assert!(!trace.contains("Final answer"), "{trace}");
        }
    }
}

#[test]
fn empty_and_interrupted_shell_answers_retain_completed_work_without_completing_active_work() {
    use crate::interpreter::CommandOutcome;
    for completion in [
        TurnOutcome::Succeeded,
        TurnOutcome::Failed,
        TurnOutcome::Blocked,
        TurnOutcome::Cancelled,
    ] {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Ansi,
            AnswerPlacement::Inline,
        );
        output.begin_submission(1).unwrap();
        for event in completed_command("done-command", CommandOutcome::Succeeded) {
            output.render(&event).unwrap();
        }
        output
            .render(&InterpreterEvent::ShellCommand(String::from(
                "unfinished-command",
            )))
            .unwrap();
        output.finish_turn(completion).unwrap();
        output.flush().unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = screen(&trace);
        assert_eq!(
            trace.matches("✓ ran · $ done-command").count(),
            1,
            "{trace}"
        );
        assert!(!trace.contains("unfinished-command"), "{trace}");
        assert!(!trace.contains("running"), "{trace}");
        assert!(artifact.is_empty());
    }
}

#[test]
fn child_turn_started_selects_the_same_compact_shell_presentation() {
    use crate::interpreter::CommandOutcome;
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Ansi,
        AnswerPlacement::Inline,
    );
    output
        .render(&InterpreterEvent::TurnStarted {
            turn: 12,
            input: String::from("task"),
        })
        .unwrap();
    for event in completed_command("false", CommandOutcome::Failed) {
        output.render(&event).unwrap();
    }
    output
        .render(&InterpreterEvent::AssistantText(String::from("Recovered")))
        .unwrap();
    output.finish_turn(TurnOutcome::Succeeded).unwrap();
    let (trace, artifact) = output.into_inner().unwrap();
    let trace = screen(&trace);
    assert!(
        trace.contains("   ✗ failed · $ false\n\n     Recovered"),
        "{trace}"
    );
    assert!(!trace.contains("private captured evidence"), "{trace}");
    assert!(artifact.is_empty());
}

#[test]
fn redirected_shell_streams_omit_intermediate_commentary() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Plain,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    output
        .render(&InterpreterEvent::AssistantDelta(String::from(
            "I'll inspect it.",
        )))
        .unwrap();
    output
        .render(&InterpreterEvent::ShellCommand(String::from(
            "cat summary.md",
        )))
        .unwrap();
    output
        .render(&InterpreterEvent::AssistantDelta(String::from(
            "# Résumé\n\nRevised text.\n",
        )))
        .unwrap();
    output.finish_turn(TurnOutcome::Succeeded).unwrap();
    let (trace, artifact) = output.into_inner().unwrap();
    let trace = String::from_utf8(trace).unwrap();
    assert_eq!(artifact, b"# R\xc3\xa9sum\xc3\xa9\n\nRevised text.\n");
    assert!(!trace.contains("I'll inspect it."), "{trace:?}");
    assert!(trace.contains("$ cat summary.md"), "{trace:?}");
    assert!(!trace.contains("Revised text."), "{trace:?}");
    assert!(!trace.contains('\u{1b}'), "{trace:?}");
    assert!(trace.ends_with("\n\n"), "{trace:?}");
}

#[test]
fn shell_activity_omits_intermediate_assistant_messages() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Ansi,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    for event in [
        InterpreterEvent::AssistantText(String::from("I'll inspect it.")),
        InterpreterEvent::ShellCommand(String::from("cat summary.md")),
        InterpreterEvent::Activity(crate::interpreter::InterpreterActivity {
            kind: crate::interpreter::ActivityKind::Running,
            elapsed_millis: 1_000,
        }),
        InterpreterEvent::AssistantDelta(String::from("I'll check ")),
        InterpreterEvent::AssistantDelta(String::from("the length.")),
        InterpreterEvent::ShellCommand(String::from("wc summary.md")),
        InterpreterEvent::AssistantText(String::from("Final artifact")),
    ] {
        output.render(&event).unwrap();
    }
    output.finish_turn(TurnOutcome::Succeeded).unwrap();
    let (trace, artifact) = output.into_inner().unwrap();
    let trace = String::from_utf8(trace).unwrap();
    assert_eq!(artifact, b"Final artifact");
    assert!(!trace.contains("I'll inspect it."), "{trace:?}");
    assert!(!trace.contains("I'll check"), "{trace:?}");
    assert!(!trace.contains("the length."), "{trace:?}");
    assert!(trace.contains("$ cat summary.md"), "{trace:?}");
    assert!(trace.contains("$ wc summary.md"), "{trace:?}");
    assert!(trace.contains("\r\x1b[2K"), "{trace:?}");
    assert!(!trace.contains("Final artifact"), "{trace:?}");
}

#[test]
fn shell_streams_style_activity_but_not_artifacts() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Ansi,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    output
        .render(&InterpreterEvent::Activity(
            crate::interpreter::InterpreterActivity {
                kind: crate::interpreter::ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            },
        ))
        .unwrap();
    output
        .render(&InterpreterEvent::AssistantText(String::from(
            "Checking the file.",
        )))
        .unwrap();
    output
        .render(&InterpreterEvent::ShellCommand(String::from("cat file")))
        .unwrap();
    output
        .render(&InterpreterEvent::AssistantText(String::from("answer")))
        .unwrap();
    output.finish_turn(TurnOutcome::Succeeded).unwrap();
    let (trace, artifact) = output.into_inner().unwrap();
    let trace = String::from_utf8(trace).unwrap();
    assert!(trace.contains("thinking"), "{trace:?}");
    assert!(trace.contains('\u{1b}'), "{trace:?}");
    assert!(!trace.contains("Checking the file."), "{trace:?}");
    assert!(trace.contains("$ cat file"), "{trace:?}");
    assert!(trace.ends_with("\n\n"), "{trace:?}");
    assert!(!trace.contains("for details"), "{trace:?}");
    assert_eq!(artifact, b"answer");
}

#[test]
fn shell_artifacts_keep_exact_bytes_without_completion_bookkeeping() {
    for artifact in ["no-newline", "", "line one\nline two\n"] {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            crate::ui::OutputStyle::Plain,
            AnswerPlacement::Stream,
        );
        output.begin_submission(1).unwrap();
        output
            .render(&InterpreterEvent::AssistantText(artifact.to_owned()))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, answer) = output.into_inner().unwrap();
        assert_eq!(answer, artifact.as_bytes());
        let trace = String::from_utf8(trace).unwrap();
        assert!(!trace.contains("completed:"));
        assert!(!trace.contains("Artifacts:"));
        assert!(!trace.contains("Verification"));
        assert!(trace.ends_with("\n\n"));
    }
}

#[test]
fn final_shell_answer_uses_indented_stderr_only_when_both_streams_are_terminals() {
    for (stdout_terminal, stderr_terminal, stderr_style) in [
        (true, true, crate::ui::OutputStyle::Ansi),
        (true, true, crate::ui::OutputStyle::Plain),
        (true, false, crate::ui::OutputStyle::Plain),
        (false, true, crate::ui::OutputStyle::Ansi),
        (false, false, crate::ui::OutputStyle::Plain),
    ] {
        let mut output = ShellOutput::new(
            Vec::new(),
            Vec::new(),
            1,
            stderr_style,
            AnswerPlacement::for_streams(stdout_terminal, stderr_terminal),
        );
        output.begin_submission(1).unwrap();
        let answer = "First line\n\nDeuxième line";
        output
            .render(&InterpreterEvent::AssistantText(String::from(
                "I'll inspect it.",
            )))
            .unwrap();
        output
            .render(&InterpreterEvent::ShellCommand(String::from("cat file")))
            .unwrap();
        output
            .render(&InterpreterEvent::AssistantText(answer.to_owned()))
            .unwrap();
        output.finish_turn(TurnOutcome::Succeeded).unwrap();
        let (trace, artifact) = output.into_inner().unwrap();
        let trace = String::from_utf8(trace).unwrap();
        assert!(!trace.contains("I'll inspect it."), "{trace:?}");
        if stdout_terminal && stderr_terminal {
            assert!(artifact.is_empty());
            assert!(
                trace.contains("    First line\n    \n    Deuxième line\n"),
                "{trace:?}"
            );
            assert_eq!(trace.matches("First line").count(), 1);
        } else {
            assert_eq!(artifact, answer.as_bytes());
            assert!(!trace.contains("First line"), "{trace:?}");
        }
        assert!(!trace.contains("completed:"));
        assert!(!trace.contains("Verification"));
        assert!(trace.ends_with("\n\n"));
    }
}

#[test]
fn failed_shell_turn_drops_unfinished_answer_and_keeps_the_error() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Plain,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    output
        .render(&InterpreterEvent::AssistantDelta(String::from(
            "unfinished",
        )))
        .unwrap();
    output
        .render(&InterpreterEvent::Error(String::from(
            "provider disconnected",
        )))
        .unwrap();
    output.finish_turn(TurnOutcome::Failed).unwrap();
    let (trace, artifact) = output.into_inner().unwrap();
    let trace = String::from_utf8(trace).unwrap();
    assert!(!trace.contains("unfinished"));
    assert!(trace.contains("provider disconnected"));
    assert!(artifact.is_empty());
}

#[test]
fn blocked_shell_turn_reports_the_reason_without_an_artifact_or_failed_status() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Plain,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    output
        .render(&InterpreterEvent::Notice(String::from(
            "An external decision is needed.",
        )))
        .unwrap();
    output.finish_turn(TurnOutcome::Blocked).unwrap();
    let (trace, artifact) = output.into_inner().unwrap();
    let trace = String::from_utf8(trace).unwrap();
    assert!(trace.contains("An external decision is needed."));
    assert!(!trace.contains("Verification"));
    assert!(trace.contains("○ blocked after "));
    assert!(!trace.contains('✗'));
    assert!(trace.ends_with("\n\n"));
    assert!(artifact.is_empty());
}

#[test]
fn shell_streams_reject_oversized_artifacts_without_truncating() {
    let mut output = ShellOutput::new(
        Vec::new(),
        Vec::new(),
        1,
        crate::ui::OutputStyle::Plain,
        AnswerPlacement::Stream,
    );
    output.begin_submission(1).unwrap();
    let error = output
        .render(&InterpreterEvent::AssistantDelta(
            "x".repeat(MAX_ASSISTANT_BYTES + 1),
        ))
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    let (_trace, artifact) = output.into_inner().unwrap();
    assert!(artifact.is_empty());
}
