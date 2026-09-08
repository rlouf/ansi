use ansi::interpreter::ActionSummary;
use std::path::PathBuf;

use ansi::interpreter::UserShellInvocation;
use ansi::interpreter::{
    InterpreterCommand, InterpreterInspection, InterpreterRequest, RecordedOutput, TurnInspection,
};
use ansi::ui::line::{
    ActivityKind, CommandOutcome, CommandResult, InterpreterActivity, InterpreterEvent,
    InterruptContext, LineAction, MagicCommand, MagicCommandName, OutputStyle, ReplEvent,
    ReplInput, ReplRenderer, ShellInput, interrupt_event, magic_command_completions,
    magic_command_help, parse_event, parse_input, render_inspection,
};
use unicode_width::UnicodeWidthStr as _;

#[test]
fn parses_text_shell_and_magic_commands() {
    assert_eq!(
        parse_input("Fix the parser tests.").unwrap(),
        Some(ReplInput::Text("Fix the parser tests.".into()))
    );
    assert_eq!(
        parse_input("!cargo test parser").unwrap(),
        Some(ReplInput::Shell(ShellInput::Inherited(
            UserShellInvocation::Command("cargo test parser".into())
        )))
    );
    assert_eq!(
        parse_input("!!cargo test parser").unwrap(),
        Some(ReplInput::Shell(ShellInput::Captured(
            "cargo test parser".into()
        )))
    );
    assert_eq!(
        parse_input("!").unwrap(),
        Some(ReplInput::Shell(ShellInput::Inherited(
            UserShellInvocation::Interactive
        )))
    );

    let cases = [
        ("/help", MagicCommand::Help(None)),
        (
            "/help request",
            MagicCommand::Help(Some(MagicCommandName::Request)),
        ),
        (
            "/history",
            MagicCommand::Interpreter(InterpreterCommand::History),
        ),
        (
            "/show 12",
            MagicCommand::Interpreter(InterpreterCommand::Show(12)),
        ),
        (
            "/output 12",
            MagicCommand::Interpreter(InterpreterCommand::Output(12)),
        ),
        (
            "/fork 12",
            MagicCommand::Interpreter(InterpreterCommand::Fork(12)),
        ),
        (
            "/sessions",
            MagicCommand::Interpreter(InterpreterCommand::Sessions),
        ),
        (
            "/switch experiment",
            MagicCommand::Interpreter(InterpreterCommand::Switch("experiment".into())),
        ),
        (
            "/name auth fix",
            MagicCommand::Interpreter(InterpreterCommand::Name(Some("auth fix".into()))),
        ),
        (
            "/name",
            MagicCommand::Interpreter(InterpreterCommand::Name(None)),
        ),
        (
            "/context",
            MagicCommand::Interpreter(InterpreterCommand::Context),
        ),
        (
            "/skills",
            MagicCommand::Interpreter(InterpreterCommand::Skills),
        ),
        (
            "/request",
            MagicCommand::Interpreter(InterpreterCommand::Request(None)),
        ),
        (
            "/request 4",
            MagicCommand::Interpreter(InterpreterCommand::Request(Some(4))),
        ),
        (
            "/request diff 2 4",
            MagicCommand::Interpreter(InterpreterCommand::RequestDiff {
                before: 2,
                after: 4,
            }),
        ),
        ("/diff", MagicCommand::Interpreter(InterpreterCommand::Diff)),
        ("/quit", MagicCommand::Quit),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_input(input).unwrap(),
            Some(ReplInput::Magic(expected))
        );
    }
}

#[test]
fn unknown_slash_and_percent_prefixed_input_remains_model_text() {
    let cases = [
        "/",
        "/tmp/output is malformed",
        "/unknown do something",
        "  /var/log contains the evidence",
        "%history",
    ];
    for input in cases {
        assert_eq!(
            parse_input(input).unwrap(),
            Some(ReplInput::Text(input.to_owned()))
        );
    }
}

#[test]
fn lone_unknown_slash_word_is_flagged_before_being_sent() {
    assert_eq!(
        parse_input("/nosuch").unwrap(),
        Some(ReplInput::UnknownCommand("/nosuch".into()))
    );
    assert_eq!(
        parse_input("/nosuch ").unwrap(),
        Some(ReplInput::UnknownCommand("/nosuch ".into()))
    );
    assert_eq!(
        ReplInput::UnknownCommand("/nosuch".into()).into_action(),
        LineAction::NoticeAndSubmit {
            notice: "unknown command /nosuch sent as prompt; /help lists commands".into(),
            request: InterpreterRequest::Text("/nosuch".into()),
        }
    );
}

#[test]
fn replayed_turn_joins_streamed_deltas() {
    let turn = TurnInspection {
        turn: 1,
        input: "Inspect".into(),
        output: vec![
            RecordedOutput::ActionStarted(ActionSummary::Read {
                path: "README.md".into(),
            }),
            RecordedOutput::AssistantDelta("The workspace has ".into()),
            RecordedOutput::AssistantDelta("main.rs and README.md.\n".into()),
            RecordedOutput::AssistantDelta("Done.".into()),
            RecordedOutput::Status("✓ 1 step".into()),
        ],
    };

    let rendered = render_inspection(&InterpreterInspection::Turn(Box::new(turn)));

    assert_eq!(
        rendered,
        "1 │ Inspect\nreading README.md\nThe workspace has main.rs and README.md.\nDone.\n✓ 1 step"
    );
}

#[test]
fn command_catalog_drives_help_and_completion() {
    assert_eq!(
        magic_command_completions(),
        vec![
            "/history",
            "/show",
            "/output",
            "/context",
            "/skills",
            "/request",
            "/diff",
            "/fork",
            "/sessions",
            "/switch",
            "/name",
            "/help",
            "/quit",
        ]
    );
    let help = magic_command_help(None);
    for command in magic_command_completions() {
        assert!(help.contains(&command), "help omitted {command}");
    }
    let request = magic_command_help(Some(MagicCommandName::Request));
    assert!(request.contains("/request [TURN]"));
    assert!(request.contains("/request diff BEFORE AFTER"));
}

#[test]
fn ignores_blank_input() {
    assert_eq!(parse_input("").unwrap(), None);
    assert_eq!(parse_input("  \n\t ").unwrap(), None);
}

#[test]
fn rejects_malformed_commands_and_arguments() {
    let cases = [
        ("!!", "captured shell command after `!!` cannot be empty"),
        (
            "/help now later",
            "`/help` accepts at most one command name",
        ),
        (
            "/help wat",
            "unknown help topic `wat`; use `/help` to list commands",
        ),
        ("/show", "`/show` requires one turn number"),
        ("/show 1 2", "`/show` requires one turn number"),
        ("/output", "`/output` requires one turn number"),
        ("/fork nope", "invalid turn number `nope` for `/fork`"),
        (
            "/request diff 1",
            "`/request` accepts no arguments, one turn, or `diff BEFORE AFTER`",
        ),
        ("/request nope", "invalid turn number `nope` for `/request`"),
        ("/switch", "`/switch` requires one session name or ID"),
        (
            "/switch one two",
            "`/switch` requires one session name or ID",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_input(input).unwrap_err().to_string(), expected);
    }
}

#[test]
fn assigns_turns_only_to_text_and_shell_submissions() {
    let Some(ReplEvent::Submitted(text)) = parse_event("hello", 12).unwrap() else {
        panic!("expected text submission");
    };
    assert_eq!(text.turn(), Some(12));

    let Some(ReplEvent::Submitted(shell)) = parse_event("!cargo test", 12).unwrap() else {
        panic!("expected shell submission");
    };
    assert_eq!(shell.turn(), Some(12));

    let Some(ReplEvent::Submitted(magic)) = parse_event("/history", 12).unwrap() else {
        panic!("expected magic submission");
    };
    assert_eq!(magic.turn(), None);
}

#[test]
fn ctrl_c_intent_depends_on_runtime_activity() {
    assert_eq!(
        interrupt_event(InterruptContext::Editing),
        ReplEvent::InputCancelled
    );
    assert_eq!(
        interrupt_event(InterruptContext::RuntimeOutput),
        ReplEvent::CancelRequested
    );
}

#[test]
fn indents_multiline_output_beneath_the_turn() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    renderer
        .render(&InterpreterEvent::AssistantText(
            "first\nsecond\n\nlast".into(),
        ))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(output, "\n   first\n   second\n   \n   last\n");
}

#[test]
fn streamed_text_keeps_one_continuous_indentation_state() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    for delta in ["Fixed ", "empty alternatives", "\nand added ", "a test."] {
        renderer
            .render(&InterpreterEvent::AssistantDelta(delta.into()))
            .unwrap();
    }

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        "\n   Fixed empty alternatives\n   and added a test.\n"
    );
}

#[test]
fn detailed_shell_commands_start_separate_trace_groups() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    let result = CommandResult {
        outcome: CommandOutcome::Succeeded,
        exit_code: Some(0),
        duration_millis: 20,
        captured_lines: 0,
        capture_truncated: false,
        excerpt: Vec::new(),
    };
    let events = [
        InterpreterEvent::ActionStarted(ActionSummary::Read {
            path: String::from("src/parser.rs"),
        }),
        InterpreterEvent::ActionStarted(ActionSummary::Search {
            pattern: String::from("parse_error"),
        }),
        InterpreterEvent::ShellCommand(String::from("cargo test parser")),
        InterpreterEvent::CommandResult(result),
        InterpreterEvent::ActionStarted(ActionSummary::Edit {
            path: String::from("src/parser.rs"),
        }),
        InterpreterEvent::ShellCommand(String::from("cargo fmt --check")),
    ];
    for event in &events {
        renderer.render(event).unwrap();
    }

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        concat!(
            "\n",
            "   reading src/parser.rs\n",
            "   searching for parse_error\n",
            "\n",
            "   $ cargo test parser\n",
            "     succeeded · 20ms\n",
            "   editing src/parser.rs\n",
            "\n",
            "   $ cargo fmt --check\n",
        )
    );
}

#[test]
fn plain_mode_has_no_ansi_and_tty_mode_styles_tool_activity() {
    let events = [
        InterpreterEvent::ShellCommand("cargo test".into()),
        InterpreterEvent::Error("failed".into()),
    ];

    let mut plain = ReplRenderer::new(Vec::new(), 7, OutputStyle::Plain);
    let mut ansi = ReplRenderer::new(Vec::new(), 7, OutputStyle::Ansi);
    for event in &events {
        plain.render(event).unwrap();
        ansi.render(event).unwrap();
    }

    let plain = String::from_utf8(plain.into_inner().unwrap()).unwrap();
    let ansi = String::from_utf8(ansi.into_inner().unwrap()).unwrap();
    assert_eq!(plain, "\n  $ cargo test\n  error: failed\n");
    assert!(!plain.contains('\u{1b}'));
    assert_eq!(
        ansi,
        "\n\u{1b}[2m  $ cargo test\u{1b}[0m\n\u{1b}[31m  error: failed\u{1b}[0m\n"
    );
}

#[test]
fn long_shell_commands_fit_the_rendering_width() {
    let command = format!(
        "cargo test {}--test repl_backend -- --nocapture",
        "--all-features ".repeat(12)
    );
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    renderer
        .render(&InterpreterEvent::ShellCommand(command.clone()))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    let Some((_blank, rendered)) = output.split_once('\n') else {
        panic!("the command preview should render on the second line");
    };
    let rendered = rendered.trim_end();
    assert!(rendered.width() <= 120);
    assert!(rendered.contains("cargo test"));
    assert!(rendered.contains("--nocapture"));
    assert!(rendered.ends_with("--nocapture"));
    assert!(!rendered.contains("characters"));
    assert!(!rendered.contains(&command));
}

#[test]
fn ansi_activity_updates_in_place_and_is_replaced_by_durable_output() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
    renderer
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 0,
        }))
        .unwrap();
    renderer
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 1_200,
        }))
        .unwrap();
    renderer
        .render(&InterpreterEvent::ShellCommand("cargo test".into()))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        concat!(
            "\n",
            "\r\x1b[2K\x1b[2m   ◌ thinking…\x1b[0m",
            "\r\x1b[2K\x1b[2m   ◌ thinking · 1s\x1b[0m",
            "\r\x1b[2K",
            "\x1b[2m   $ cargo test\x1b[0m\n",
        )
    );
}

#[test]
fn completed_activity_is_replaced_by_the_next_output() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
    renderer
        .render(&InterpreterEvent::ShellCommand("cargo test".into()))
        .unwrap();
    renderer
        .render(&InterpreterEvent::Activity(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 1_000,
        }))
        .unwrap();
    renderer
        .render(&InterpreterEvent::ActivityFinished(InterpreterActivity {
            kind: ActivityKind::Thinking { attempt: 1 },
            elapsed_millis: 2_100,
        }))
        .unwrap();
    renderer
        .render(&InterpreterEvent::AssistantDelta("Done.".into()))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        concat!(
            "\n\x1b[2m   $ cargo test\x1b[0m\n",
            "\n",
            "\r\x1b[2K\x1b[2m   ◌ thinking · 1s\x1b[0m",
            "\r\x1b[2K\x1b[2m   ◌ thinking · 2s\x1b[0m",
            "\r\x1b[2K",
            "   Done.\n",
        )
    );
}

#[test]
fn example_transcript_snapshot() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    let events = [
        InterpreterEvent::ShellCommand("cargo test parser".into()),
        InterpreterEvent::CommandResult(CommandResult {
            outcome: CommandOutcome::Failed,
            exit_code: Some(101),
            duration_millis: 2_000,
            captured_lines: 186,
            capture_truncated: false,
            excerpt: vec![String::from("error: 2 tests failed")],
        }),
        InterpreterEvent::FileEdited(PathBuf::from("src/parser.rs")),
        InterpreterEvent::FileEdited(PathBuf::from("tests/parser.rs")),
        InterpreterEvent::ShellCommand("cargo test parser".into()),
        InterpreterEvent::CommandResult(CommandResult {
            outcome: CommandOutcome::Succeeded,
            exit_code: Some(0),
            duration_millis: 900,
            captured_lines: 18,
            capture_truncated: false,
            excerpt: vec![String::from("✓ 18 passed")],
        }),
        InterpreterEvent::AssistantDelta("Fixed empty ".into()),
        InterpreterEvent::AssistantDelta("alternatives and added the regression test.".into()),
    ];
    for event in &events {
        renderer.render(event).unwrap();
    }
    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    let transcript =
        format!("~/src/harness · mock · main\n\n12 │ Fix the parser tests.\n{output}\n13 │ ");

    assert_eq!(
        transcript,
        concat!(
            "~/src/harness · mock · main\n\n",
            "12 │ Fix the parser tests.\n",
            "\n   $ cargo test parser\n",
            "     failed · exit 101 · 2s · 186 lines captured\n",
            "     error: 2 tests failed\n",
            "   > edited src/parser.rs\n",
            "   > edited tests/parser.rs\n",
            "\n",
            "   $ cargo test parser\n",
            "     succeeded · 900ms · 18 lines captured\n",
            "     ✓ 18 passed\n",
            "\n   Fixed empty alternatives and added the regression test.\n",
            "\n",
            "13 │ ",
        )
    );
}
