use super::*;
use ansi_interpreter::{ActionSummary, CommandResult, InterpreterActivity, InterpreterEvent};

#[test]
fn subagent_counts_share_the_activity_stack_with_the_running_command() {
    use ansi_interpreter::SubagentActivity;
    let counts = SubagentActivity {
        running: 2,
        completed: 1,
        ..SubagentActivity::default()
    };
    assert_eq!(
        subagent_line(counts).as_deref(),
        Some("◌ 3 subagents · 2 running · 1 completed")
    );
    assert_eq!(subagent_line(SubagentActivity::default()), None);
    let mut stack = ActivityStack::new();
    stack.start_command("ansi wait child".to_owned());
    stack.subagents = subagent_line(counts);
    let lines = stack.rendered();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0], "◌ 3 subagents · 2 running · 1 completed");
    assert!(lines[1].contains("ansi wait child"));
    stack.observe(InterpreterActivity {
        kind: ActivityKind::Running,
        elapsed_millis: 1000,
    });
    assert_eq!(stack.rendered()[0], lines[0]);
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
    presenter
        .begin_submission(1, PresentationMode::CompactAgentTurn)
        .unwrap();
    presenter
        .render(&InterpreterEvent::ShellCommand("ansi wait child".into()))
        .unwrap();
    presenter
        .render(&InterpreterEvent::Subagents(counts))
        .unwrap();
    presenter
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 1000,
        }))
        .unwrap();
    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(output.contains("◌ 3 subagents · 2 running · 1 completed"));
    assert!(output.contains("running · $ ansi wait child"));
    assert_eq!(
        subagent_line(SubagentActivity {
            queued: 1,
            failed: 1,
            cancelled: 1,
            ..SubagentActivity::default()
        })
        .as_deref(),
        Some("◌ 3 subagents · 1 queued · 1 failed · 1 cancelled")
    );
}

#[test]
fn expansion_reveals_each_active_command_once_without_truncation() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Plain);
    presenter
        .begin_submission(1, PresentationMode::CompactAgentTurn)
        .unwrap();
    presenter.expand_command().unwrap();
    let command = format!("printf '{}'\nprintf second", "x".repeat(200));
    presenter
        .render(&InterpreterEvent::ShellCommand(command.clone()))
        .unwrap();
    presenter.expand_command().unwrap();
    presenter.expand_command().unwrap();
    presenter
        .render(&InterpreterEvent::CommandResult(command_result(
            CommandOutcome::Succeeded,
        )))
        .unwrap();
    presenter.expand_command().unwrap();
    presenter
        .render(&InterpreterEvent::ShellCommand("printf third".into()))
        .unwrap();
    presenter.expand_command().unwrap();
    presenter.finish_turn(TurnOutcome::Succeeded).unwrap();
    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(output.contains(&format!("$ printf '{}'", "x".repeat(200))));
    assert_eq!(output.matches("printf second").count(), 1);
    assert_eq!(output.matches("printf third").count(), 1);
}

fn command_result(outcome: CommandOutcome) -> CommandResult {
    CommandResult {
        outcome,
        exit_code: match outcome {
            CommandOutcome::Succeeded => Some(0),
            CommandOutcome::Failed => Some(1),
            CommandOutcome::TimedOut | CommandOutcome::Signalled => None,
        },
        duration_millis: 20,
        captured_lines: 1,
        capture_truncated: false,
        excerpt: vec![String::from("result")],
    }
}

#[test]
fn shell_activity_falls_back_to_durable_output_when_terminal_geometry_is_unknown() {
    for terminal_first in [false, true] {
        let file = tempfile::tempfile().unwrap();
        let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
        if terminal_first {
            presenter = presenter
                .with_terminal(&file, Arc::new(AtomicBool::new(false)))
                .with_durable_plain_activity();
        } else {
            presenter = presenter
                .with_durable_plain_activity()
                .with_terminal(&file, Arc::new(AtomicBool::new(false)));
        }
        presenter
            .begin_submission(1, PresentationMode::CompactAgentTurn)
            .unwrap();
        presenter
            .render(&InterpreterEvent::ShellCommand(String::from("cargo test")))
            .unwrap();
        presenter
            .render(&InterpreterEvent::CommandResult(command_result(
                CommandOutcome::Failed,
            )))
            .unwrap();
        presenter.retain_completed_activity().unwrap();
        presenter.finish_turn(TurnOutcome::Failed).unwrap();
        let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
        assert_eq!(output.matches("$ cargo test").count(), 1, "{output:?}");
        assert!(output.contains("failed · exit 1"), "{output:?}");
        assert!(!output.contains("\x1b[1A"), "{output:?}");
        assert!(!output.contains("\x1b[2K"), "{output:?}");
        assert!(!output.contains("result"), "{output:?}");
    }
}

#[test]
fn final_activity_keeps_the_last_visible_boundary_on_short_terminals_and_errors() {
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    for (rows, completion, grow) in [
        (3, TurnOutcome::Succeeded, false),
        (3, TurnOutcome::Succeeded, true),
        (24, TurnOutcome::Failed, false),
    ] {
        let terminal = nix::pty::openpty(
            Some(&nix::pty::Winsize {
                ws_row: rows,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut presenter =
            HumanTurnPresenter::new(Captured(Arc::clone(&bytes)), 1, OutputStyle::Ansi)
                .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
        presenter
            .begin_submission(1, PresentationMode::CompactAgentTurn)
            .unwrap();
        for command in ["one", "two", "three"] {
            presenter
                .render(&InterpreterEvent::ShellCommand(command.into()))
                .unwrap();
            presenter
                .render(&InterpreterEvent::CommandResult(command_result(
                    CommandOutcome::Succeeded,
                )))
                .unwrap();
        }
        presenter
            .render(&InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis: 0,
            }))
            .unwrap();
        if completion == TurnOutcome::Failed {
            presenter
                .render(&InterpreterEvent::Error(String::from(
                    "model connection failed",
                )))
                .unwrap();
        }
        if grow {
            rustix::termios::tcsetwinsize(
                &terminal.slave,
                rustix::termios::Winsize {
                    ws_row: 24,
                    ws_col: 80,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                },
            )
            .unwrap();
            presenter
                .render(&InterpreterEvent::TurnFinished {
                    turn: 1,
                    outcome: completion,
                    steps: 1,
                    elapsed_millis: 1,
                })
                .unwrap();
        }
        let offset = bytes.lock().unwrap().len();
        presenter.retain_completed_activity().unwrap();
        presenter.finish_turn(completion).unwrap();
        let output = String::from_utf8(bytes.lock().unwrap()[offset..].to_vec()).unwrap();
        assert_eq!(output.matches("✓ ran · $ three").count(), 1, "{output:?}");
        assert!(!output.contains("thinking"), "{output:?}");
        if rows == 3 {
            assert!(!output.contains("✓ ran · $ one"), "{output:?}");
            assert!(!output.contains("✓ ran · $ two"), "{output:?}");
        } else {
            assert_eq!(output.matches("✓ ran · $ one").count(), 1, "{output:?}");
            assert_eq!(output.matches("✓ ran · $ two").count(), 1, "{output:?}");
        }
    }
}

#[test]
fn compact_turn_keeps_the_answer_and_one_summary() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
    presenter
        .begin_submission(12, PresentationMode::CompactAgentTurn)
        .unwrap();
    let events = [
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }),
        InterpreterEvent::ActionStarted(ActionSummary::Read {
            path: String::from("src/parser.rs"),
        }),
        InterpreterEvent::ShellCommand(String::from("cargo test parser")),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 1_200,
        }),
        InterpreterEvent::CommandResult(command_result(CommandOutcome::Succeeded)),
        InterpreterEvent::FileEdited(PathBuf::from("src/parser.rs")),
        InterpreterEvent::AssistantDelta(String::from("Fixed it.")),
        InterpreterEvent::TurnFinished {
            turn: 12,
            outcome: TurnOutcome::Succeeded,
            steps: 1,
            elapsed_millis: 14,
        },
    ];
    for event in &events {
        presenter.render(event).unwrap();
    }
    presenter.finish_turn(TurnOutcome::Succeeded).unwrap();

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(output.contains("Fixed it."));
    assert!(
        output.contains("✓ 1 step · 1 file edited · 1 command passed"),
        "{output:?}"
    );
    assert!(output.contains("· /show 12 for details"), "{output:?}");
    let answer = output.find("Fixed it.").unwrap();
    let summary = output.find("✓ 1 step").unwrap();
    assert!(answer < summary);
    assert!(!output.contains("succeeded"));
    assert!(!output.contains("  > edited"));
}

#[test]
fn compact_turn_keeps_completed_actions_above_the_current_activity() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
    presenter
        .begin_submission(12, PresentationMode::CompactAgentTurn)
        .unwrap();
    let events = [
        InterpreterEvent::ActionStarted(ActionSummary::Read {
            path: String::from("src/parser.rs"),
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 0,
        }),
        InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 40,
        }),
        InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: String::from("parse_error"),
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 0,
        }),
        InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 80,
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 2_000,
        }),
    ];
    for event in &events {
        presenter.render(event).unwrap();
    }

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(
        output.contains(concat!(
            "✓ read src/parser.rs\x1b[0m\r\n",
            "\r\x1b[2K\x1b[2m   ✓ searched for parse_error\x1b[0m\r\n",
            "\r\x1b[2K\x1b[2m   ◌ thinking · 2s"
        )),
        "{output:?}"
    );
}

#[test]
fn compact_turn_caps_the_transient_stack_at_five_rows() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
    presenter
        .begin_submission(12, PresentationMode::CompactAgentTurn)
        .unwrap();
    for index in 1..=6 {
        presenter
            .render(&InterpreterEvent::ActionStarted(ActionSummary::Read {
                path: format!("src/file_{index}.rs"),
            }))
            .unwrap();
        presenter
            .render(&InterpreterEvent::ActivityFinished(InterpreterActivity {
                kind: ActivityKind::Running,
                elapsed_millis: 20,
            }))
            .unwrap();
    }
    presenter
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }))
        .unwrap();

    let digest = presenter.digest.as_ref().unwrap();
    assert_eq!(digest.activities.completed.len(), 5);
    assert_eq!(digest.activities.hidden, 1);

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    let collapsed = output.rfind("… 3 earlier actions").unwrap();
    let visible = &output[collapsed..];
    assert!(!visible.contains("file_1.rs"));
    assert!(!visible.contains("file_2.rs"));
    assert!(!visible.contains("file_3.rs"));
    assert!(visible.contains("file_4.rs"));
    assert!(visible.contains("file_5.rs"));
    assert!(visible.contains("file_6.rs"));
    assert!(visible.contains("◌ thinking"));
}

#[test]
fn compact_turn_retains_a_timed_capability_above_thinking() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
    presenter
        .begin_submission(12, PresentationMode::CompactAgentTurn)
        .unwrap();
    let events = [
        InterpreterEvent::ActionStarted(ActionSummary::Capability {
            tool: String::from("project.lookup_ticket"),
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 0,
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 2_000,
        }),
        InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 2_200,
        }),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }),
    ];
    for event in &events {
        presenter.render(event).unwrap();
    }

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(
        output.contains(concat!(
            "✓ used capability project.lookup_ticket · 2s\x1b[0m\r\n",
            "\r\x1b[2K\x1b[2m   ◌ thinking"
        )),
        "{output:?}"
    );
}

#[test]
fn compact_command_failures_join_the_stack_and_retain_evidence_for_details() {
    for (outcome, expected) in [
        (
            CommandOutcome::Failed,
            "failed · exit 1 · 140ms · 30 lines captured",
        ),
        (
            CommandOutcome::TimedOut,
            "timed out · 140ms · 30 lines captured",
        ),
        (
            CommandOutcome::Signalled,
            "terminated by signal · 140ms · 30 lines captured",
        ),
    ] {
        for (style, durable_plain) in [
            (OutputStyle::Ansi, false),
            (OutputStyle::Monochrome, false),
            (OutputStyle::Monochrome, true),
            (OutputStyle::Plain, false),
            (OutputStyle::Plain, true),
        ] {
            let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, style);
            if durable_plain {
                presenter = presenter.with_durable_plain_activity();
            }
            presenter
                .begin_submission(1, PresentationMode::CompactAgentTurn)
                .unwrap();
            presenter
                .render(&InterpreterEvent::ShellCommand(String::from("cargo test")))
                .unwrap();
            let mut result = command_result(outcome);
            result.duration_millis = 140;
            result.captured_lines = 30;
            result.excerpt = vec![String::from("Retained failure evidence")];
            let event = InterpreterEvent::CommandResult(result);
            presenter.render(&event).unwrap();
            presenter
                .render(&InterpreterEvent::Activity(InterpreterActivity {
                    kind: ActivityKind::Thinking { attempt: 1 },
                    elapsed_millis: 0,
                }))
                .unwrap();
            presenter.finish_turn(TurnOutcome::Failed).unwrap();

            let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
            assert!(output.contains("$ cargo test"), "{output:?}");
            match style {
                OutputStyle::Ansi | OutputStyle::Monochrome => {
                    assert!(!output.contains(expected), "{output:?}");
                    let start = output.rfind("✗ failed · $ cargo test").unwrap();
                    let mut rows = output[start..].split("\r\n");
                    assert!(rows.next().unwrap().contains("✗ failed · $ cargo test"));
                    assert!(rows.next().unwrap().contains("◌ thinking"), "{output:?}");
                    assert!(!output.contains("$ cargo test\x1b[0m\n"), "{output:?}");
                }
                OutputStyle::Plain => {
                    assert!(output.contains(expected), "{output:?}");
                    assert_eq!(output.matches(expected).count(), 1, "{output:?}");
                    assert!(!output.contains("✗ failed · $ cargo test"), "{output:?}");
                }
            }
            assert!(!output.contains("Retained failure evidence"), "{output:?}");
            assert!(output.contains("✗ 1 command failed"), "{output:?}");
            assert!(output.contains("· /show 1 for details"), "{output:?}");
            assert!(!output.contains("✓ ran · $ cargo test"));

            let mut details = HumanTurnPresenter::new(Vec::new(), 1, style);
            details
                .begin_submission(1, PresentationMode::Detailed)
                .unwrap();
            details.render(&event).unwrap();
            let details = String::from_utf8(details.into_inner().unwrap()).unwrap();
            assert!(details.contains(expected), "{details:?}");
            assert!(details.contains("Retained failure evidence"), "{details:?}");
        }
    }
}

#[test]
fn compact_turn_preserves_successful_work_after_a_failed_command() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
    presenter
        .begin_submission(12, PresentationMode::CompactAgentTurn)
        .unwrap();
    let events = [
        InterpreterEvent::ActionStarted(ActionSummary::Read {
            path: String::from("src/parser.rs"),
        }),
        InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 20,
        }),
        InterpreterEvent::ShellCommand(String::from("cargo test parser")),
        InterpreterEvent::CommandResult(command_result(CommandOutcome::Failed)),
        InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }),
    ];
    for event in &events {
        presenter.render(event).unwrap();
    }

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    let retained = output.rfind("✓ read src/parser.rs").unwrap();
    let mut rows = output[retained..].split("\r\n");
    assert!(rows.next().unwrap().contains("✓ read src/parser.rs"));
    assert!(
        rows.next()
            .unwrap()
            .contains("✗ failed · $ cargo test parser"),
        "{output:?}"
    );
    assert!(rows.next().unwrap().contains("◌ thinking"), "{output:?}");
    assert!(!output.contains("failed · exit 1"), "{output:?}");
}

#[test]
fn compact_turn_keeps_failed_tool_identity_with_its_error() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 12, OutputStyle::Ansi);
    presenter
        .begin_submission(12, PresentationMode::CompactAgentTurn)
        .unwrap();
    presenter
        .render(&InterpreterEvent::ActionStarted(
            ActionSummary::Capability {
                tool: String::from("project.lookup_ticket"),
            },
        ))
        .unwrap();
    presenter
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 0,
        }))
        .unwrap();
    presenter
        .render(&InterpreterEvent::Error(String::from(
            "capability failed (Io)",
        )))
        .unwrap();
    presenter
        .render(&InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: ActivityKind::Running,
            elapsed_millis: 20,
        }))
        .unwrap();

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    let transient = output
        .find("using capability project.lookup_ticket")
        .unwrap();
    let durable = output
        .rfind("using capability project.lookup_ticket")
        .unwrap();
    let error = output.find("error: capability failed (Io)").unwrap();
    assert!(transient < durable, "{output:?}");
    assert!(durable < error, "{output:?}");
    assert!(
        !output.contains("✓ used capability project.lookup_ticket"),
        "{output:?}"
    );
}

#[test]
fn detailed_submission_retains_the_complete_trace() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
    presenter
        .begin_submission(1, PresentationMode::Detailed)
        .unwrap();
    presenter
        .render(&InterpreterEvent::ShellCommand(String::from("cargo test")))
        .unwrap();
    presenter
        .render(&InterpreterEvent::CommandResult(command_result(
            CommandOutcome::Succeeded,
        )))
        .unwrap();
    presenter.finish_turn(TurnOutcome::Succeeded).unwrap();

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(output.contains("$ cargo test"));
    assert!(output.contains("succeeded"));
    assert!(!output.contains("✓ "));
}

#[test]
fn turn_digest_formats_outcomes_and_detail_hints() {
    let mut cancelled = TurnDigest::new(12);
    cancelled.model_steps = 4;
    assert_eq!(
        cancelled.summary(TurnOutcome::Cancelled, 11_000, &DetailHint::ReplShow),
        "○ cancelled after 4 steps · 11s · /show 12 for details"
    );

    let mut blocked = TurnDigest::new(1);
    blocked.model_steps = 2;
    assert_eq!(
        blocked.summary(TurnOutcome::Blocked, 1_000, &DetailHint::Omitted),
        "○ blocked after 2 steps · 1s"
    );

    let mut one_shot = TurnDigest::new(1);
    one_shot.model_steps = 3;
    one_shot.commands_run = 1;
    assert_eq!(
        one_shot.summary(
            TurnOutcome::Succeeded,
            19,
            &DetailHint::SessionsShow {
                session: String::from("auth-fix"),
            },
        ),
        "✓ 3 steps · 1 command passed · 19ms · ansi show auth-fix --turn 1 for details"
    );
    assert_eq!(
        one_shot.summary(TurnOutcome::Succeeded, 19, &DetailHint::Omitted),
        "✓ 3 steps · 1 command passed · 19ms"
    );

    one_shot.usage = Some(TurnUsage {
        input_tokens: 18_400,
        output_tokens: 1_250,
        total_tokens: 19_650,
        cached_tokens: 0,
        context_window_tokens: Some(200_000),
    });
    assert_eq!(
        one_shot.summary(TurnOutcome::Succeeded, 19, &DetailHint::ReplShow),
        "✓ 3 steps · 1 command passed · 19ms · 18k/200k ctx · /show 1 for details"
    );

    one_shot.usage = Some(TurnUsage {
        input_tokens: 1_500,
        output_tokens: 340,
        total_tokens: 1_840,
        cached_tokens: 0,
        context_window_tokens: None,
    });
    assert_eq!(
        one_shot.summary(TurnOutcome::Succeeded, 19, &DetailHint::Omitted),
        "✓ 3 steps · 1 command passed · 19ms · 1.5k in / 340 out"
    );
}

#[test]
fn reasoning_peek_shows_hint_when_closed_and_streams_lines_when_toggled_open() {
    let mut presenter = HumanTurnPresenter::new(Vec::new(), 1, OutputStyle::Ansi);
    presenter
        .begin_submission(1, PresentationMode::CompactAgentTurn)
        .unwrap();
    presenter
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 2_000,
        }))
        .unwrap();
    presenter
        .render(&InterpreterEvent::ReasoningDelta(
            "Checking parser edge cases\nComparing delimiter escapes".into(),
        ))
        .unwrap();
    // Toggle open via Tab while thinking (no active command), then stream more reasoning.
    presenter.expand_command().unwrap();
    presenter
        .render(&InterpreterEvent::ReasoningDelta("\nFound the bug".into()))
        .unwrap();
    presenter
        .render(&InterpreterEvent::TurnUsage(TurnUsage {
            input_tokens: 2_400,
            output_tokens: 120,
            total_tokens: 2_520,
            cached_tokens: 0,
            context_window_tokens: None,
        }))
        .unwrap();
    presenter
        .render(&InterpreterEvent::AssistantText("Fixed.".into()))
        .unwrap();
    presenter.finish_turn(TurnOutcome::Succeeded).unwrap();

    let output = String::from_utf8(presenter.into_inner().unwrap()).unwrap();
    assert!(output.contains("Ctrl-T to peek"), "{output:?}");
    assert!(
        output.contains("  │ Checking parser edge cases"),
        "{output:?}"
    );
    assert!(output.contains("  │ Found the bug"), "{output:?}");
    assert!(output.contains("2.4k in / 120 out"), "{output:?}");
}
