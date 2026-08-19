use std::path::PathBuf;

use ansi::repl::{
    InterruptContext, MagicCommand, OutputStyle, ReplEvent, ReplInput, ReplOutput, ReplRenderer,
    UserShellCommand, interrupt_event, parse_event, parse_input,
};
use ansi::runtime::agent::UserShellInvocation;

#[test]
fn parses_text_shell_and_magic_commands() {
    assert_eq!(
        parse_input("Fix the parser tests.").unwrap(),
        Some(ReplInput::Text("Fix the parser tests.".into()))
    );
    assert_eq!(
        parse_input("!cargo test parser").unwrap(),
        Some(ReplInput::Shell(UserShellCommand::Inherited(
            UserShellInvocation::Command("cargo test parser".into())
        )))
    );
    assert_eq!(
        parse_input("!!cargo test parser").unwrap(),
        Some(ReplInput::Shell(UserShellCommand::Captured(
            "cargo test parser".into()
        )))
    );
    assert_eq!(
        parse_input("!").unwrap(),
        Some(ReplInput::Shell(UserShellCommand::Inherited(
            UserShellInvocation::Interactive
        )))
    );

    let cases = [
        ("%help", MagicCommand::Help),
        ("%history", MagicCommand::History),
        ("%show 12", MagicCommand::Show(12)),
        ("%fork 12", MagicCommand::Fork(12)),
        ("%sessions", MagicCommand::Sessions),
        (
            "%switch experiment",
            MagicCommand::Switch("experiment".into()),
        ),
        ("%context", MagicCommand::Context),
        ("%diff", MagicCommand::Diff),
        ("%quit", MagicCommand::Quit),
    ];
    for (input, expected) in cases {
        assert_eq!(
            parse_input(input).unwrap(),
            Some(ReplInput::Magic(expected))
        );
    }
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
        ("%", "magic command cannot be empty"),
        ("%wat", "unknown magic command `%wat`"),
        ("%help now", "`%help` does not accept arguments"),
        ("%show", "`%show` requires one turn number"),
        ("%show 1 2", "`%show` requires one turn number"),
        ("%fork nope", "invalid turn number `nope` for `%fork`"),
        ("%switch", "`%switch` requires one session name"),
        ("%switch one two", "`%switch` requires one session name"),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_input(input).unwrap_err().to_string(), expected);
    }
}

#[test]
fn captured_shell_input_accepts_the_version_two_string_encoding() {
    let encoded = serde_cbor::to_vec(&"cargo test").unwrap();
    let command: UserShellCommand = serde_cbor::from_slice(&encoded).unwrap();

    assert_eq!(command, UserShellCommand::Captured("cargo test".to_owned()));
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

    let Some(ReplEvent::Submitted(magic)) = parse_event("%history", 12).unwrap() else {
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
        .render(&ReplOutput::AssistantText("first\nsecond\n\nlast".into()))
        .unwrap();
    renderer
        .render(&ReplOutput::CommandOutput("line one\nline two".into()))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        "\n   first\n   second\n   \n   last\n     line one\n     line two\n"
    );
}

#[test]
fn streamed_text_keeps_one_continuous_indentation_state() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    for delta in ["Fixed ", "empty alternatives", "\nand added ", "a test."] {
        renderer
            .render(&ReplOutput::AssistantDelta(delta.into()))
            .unwrap();
    }

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        "\n   Fixed empty alternatives\n   and added a test.\n"
    );
}

#[test]
fn plain_mode_has_no_ansi_and_tty_mode_styles_tool_activity() {
    let events = [
        ReplOutput::ShellCommand("cargo test".into()),
        ReplOutput::Error("failed".into()),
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
fn example_transcript_snapshot() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    let events = [
        ReplOutput::ShellCommand("cargo test parser".into()),
        ReplOutput::CommandOutput("2 failed".into()),
        ReplOutput::FileEdited(PathBuf::from("src/parser.rs")),
        ReplOutput::FileEdited(PathBuf::from("tests/parser.rs")),
        ReplOutput::ShellCommand("cargo test parser".into()),
        ReplOutput::CommandOutput("✓ 18 passed".into()),
        ReplOutput::AssistantDelta("Fixed empty ".into()),
        ReplOutput::AssistantDelta("alternatives and added the regression test.".into()),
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
            "     2 failed\n",
            "   > edited src/parser.rs\n",
            "   > edited tests/parser.rs\n",
            "   $ cargo test parser\n",
            "     ✓ 18 passed\n",
            "\n   Fixed empty alternatives and added the regression test.\n",
            "\n",
            "13 │ ",
        )
    );
}
