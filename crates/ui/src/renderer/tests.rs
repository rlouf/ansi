use std::ffi::OsStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::pty::{Winsize, openpty};
use unicode_width::UnicodeWidthStr as _;

use super::{InterpreterEvent, OutputStyle, ReplRenderer, command_preview};
use ansi_interpreter::{ActivityKind, InterpreterActivity};

#[test]
fn intermediate_text_has_a_blank_line_before_activity() {
    for style in [OutputStyle::Ansi, OutputStyle::Monochrome] {
        for text in ["I will inspect this.", "I will inspect this.\n"] {
            let mut renderer = ReplRenderer::new(Vec::new(), 1, style);
            renderer
                .render(&InterpreterEvent::AssistantDelta(text.into()))
                .unwrap();
            renderer
                .render_transient_stack(&["◌ thinking".into()])
                .unwrap();
            renderer
                .render_transient_stack(&["◌ running · $ ls".into()])
                .unwrap();
            let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
            assert!(
                output.contains("I will inspect this.\n\n\r\x1b[2K"),
                "{output:?}"
            );
            assert!(!output.contains("\n\n\n"), "{output:?}");
        }
    }
}

#[test]
fn terminal_style_separates_color_from_cursor_controls() {
    for (terminal, term, no_color, expected) in [
        (true, Some("xterm-256color"), None, OutputStyle::Ansi),
        (true, None, None, OutputStyle::Ansi),
        (true, Some("xterm"), Some(""), OutputStyle::Ansi),
        (true, Some("xterm"), Some("1"), OutputStyle::Monochrome),
        (true, Some("xterm"), Some("0"), OutputStyle::Monochrome),
        (true, Some("dumb"), None, OutputStyle::Plain),
        (true, Some("dumb"), Some("1"), OutputStyle::Plain),
        (false, Some("xterm"), None, OutputStyle::Plain),
        (false, Some("xterm"), Some("1"), OutputStyle::Plain),
    ] {
        let style =
            OutputStyle::for_terminal(terminal, term.map(OsStr::new), no_color.map(OsStr::new));
        assert_eq!(style, expected, "{terminal} {term:?} {no_color:?}");
    }
}

#[test]
fn monochrome_redraws_activity_without_coloring_notices_or_errors() {
    let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Monochrome);
    renderer
        .render_transient_stack(&[String::from("✓ ran · $ true"), String::from("◌ thinking")])
        .unwrap();
    renderer
        .render(&InterpreterEvent::Notice(String::from("notice")))
        .unwrap();
    renderer
        .render(&InterpreterEvent::Error(String::from("failure")))
        .unwrap();
    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert!(output.contains("\x1b[1A"), "{output:?}");
    assert!(output.contains("\x1b[2m"), "{output:?}");
    assert!(!output.contains("\x1b[36m"), "{output:?}");
    assert!(!output.contains("\x1b[31m"), "{output:?}");
    assert!(output.contains("notice"));
    assert!(output.contains("failure"));
}

#[test]
fn terminal_resize_abandons_old_rows_before_drawing_at_the_new_width() {
    let terminal = openpty(
        Some(&Winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }),
        None,
    )
    .unwrap();
    let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
        .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
    renderer
        .render(&InterpreterEvent::Notice(String::from(
            "PRECEDING SHELL TEXT",
        )))
        .unwrap();
    renderer
        .render_transient_stack(&[
            String::from("✓ ran · $ printf '界界界界界界界界界界界界界界'"),
            String::from("◌ thinking"),
        ])
        .unwrap();
    let offset = renderer.writer.len();
    rustix::termios::tcsetwinsize(
        &terminal.slave,
        rustix::termios::Winsize {
            ws_row: 24,
            ws_col: 20,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    renderer
        .render_transient_stack(&[
            String::from("✓ ran · $ printf '界界界界界界界界界界界界界界'"),
            String::from("◌ thinking"),
        ])
        .unwrap();
    let redraw = String::from_utf8(renderer.writer[offset..].to_vec()).unwrap();
    assert!(redraw.starts_with("\r\n"), "{redraw:?}");
    assert!(!redraw.contains("\x1b[1A"), "{redraw:?}");
    assert_eq!(renderer.command_columns(), 20);
    for line in redraw.lines() {
        let line = line
            .replace("\x1b[2K", "")
            .replace("\x1b[2m", "")
            .replace("\x1b[0m", "");
        assert!(line.width() < 20, "{line:?}");
    }
    let offset = renderer.writer.len();
    renderer
        .render_transient_stack(&[String::from("✓ ran · $ true")])
        .unwrap();
    assert!(String::from_utf8_lossy(&renderer.writer[offset..]).contains("\x1b[1A"));
}

#[test]
fn invalidated_terminal_region_is_not_erased_by_flush_or_retention() {
    for retain in [false, true] {
        let terminal = openpty(
            Some(&Winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let invalidated = Arc::new(AtomicBool::new(false));
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
            .with_terminal(&terminal.slave, Arc::clone(&invalidated));
        renderer
            .render_transient_stack(&[String::from("✓ ran · $ true"), String::from("◌ thinking")])
            .unwrap();
        renderer.writer.extend_from_slice(b"\r\nHUMAN PROMPT");
        invalidated.store(true, Ordering::SeqCst);
        let offset = renderer.writer.len();
        if retain {
            renderer
                .retain_activity_stack(&[String::from("✓ ran · $ true")])
                .unwrap();
        } else {
            renderer.flush().unwrap();
        }
        let redraw = String::from_utf8(renderer.writer[offset..].to_vec()).unwrap();
        assert!(!redraw.contains("\x1b[1A"), "{redraw:?}");
        assert!(
            redraw.is_empty() || redraw.starts_with("\r\n"),
            "{redraw:?}"
        );
        assert!(!invalidated.load(Ordering::SeqCst));
        renderer.render_shell_answer("Done.").unwrap();
        assert_eq!(renderer.transient_rows, 0);
    }
}

#[test]
fn unknown_and_tiny_terminal_sizes_never_paint_an_erasable_stack() {
    for (columns, rows) in [(0, 0), (2, 24), (80, 1)] {
        let terminal = openpty(
            Some(&Winsize {
                ws_row: rows,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            }),
            None,
        )
        .unwrap();
        let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
            .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
        renderer
            .render_transient_stack(&[String::from("◌ thinking")])
            .unwrap();
        assert_eq!(renderer.transient_rows, 0, "{columns}x{rows}");
        assert!(renderer.into_inner().unwrap().is_empty());
    }
    let file = tempfile::tempfile().unwrap();
    let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
        .with_terminal(&file, Arc::new(AtomicBool::new(false)));
    renderer
        .render_transient_stack(&[String::from("◌ thinking")])
        .unwrap();
    assert!(renderer.into_inner().unwrap().is_empty());
}

#[test]
fn terminal_height_caps_the_painted_region_before_it_scrolls_out_of_view() {
    let terminal = openpty(
        Some(&Winsize {
            ws_row: 3,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }),
        None,
    )
    .unwrap();
    let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
        .with_terminal(&terminal.slave, Arc::new(AtomicBool::new(false)));
    renderer
        .render_transient_stack(&[
            String::from("✓ ran · $ one"),
            String::from("✓ ran · $ two"),
            String::from("✓ ran · $ three"),
            String::from("◌ thinking"),
        ])
        .unwrap();
    assert_eq!(renderer.transient_rows, 2);
    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert!(!output.contains("$ one"));
    assert!(!output.contains("$ two"));
    assert!(output.contains("$ three"));
    assert!(output.contains("thinking"));
}

#[test]
fn terminal_descriptor_and_signal_registrations_follow_renderer_lifetime() {
    let terminal = openpty(
        Some(&Winsize {
            ws_row: 24,
            ws_col: 47,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }),
        None,
    )
    .unwrap();
    let invalidated = Arc::new(AtomicBool::new(false));
    let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi)
        .with_terminal(&terminal.slave, Arc::clone(&invalidated));
    drop(terminal.slave);
    renderer
        .render_transient_stack(&[String::from("◌ thinking")])
        .unwrap();
    assert_eq!(renderer.command_columns(), 47);
    assert!(Arc::strong_count(&invalidated) > 1);
    drop(renderer);
    assert_eq!(Arc::strong_count(&invalidated), 1);
}

#[test]
fn multiline_transient_stack_redraws_and_clears_every_row() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
    renderer
        .render_transient_stack(&[
            String::from("✓ read src/parser.rs"),
            String::from("◌ thinking"),
        ])
        .unwrap();
    renderer
        .render_transient_stack(&[
            String::from("✓ read src/parser.rs"),
            String::from("✓ searched for parse_error"),
            String::from("◌ editing src/parser.rs"),
        ])
        .unwrap();
    renderer
        .render(&InterpreterEvent::AssistantDelta(String::from("Done.")))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert_eq!(
        output,
        concat!(
            "\n",
            "\r\x1b[2K\x1b[2m   ✓ read src/parser.rs\x1b[0m",
            "\r\n\r\x1b[2K\x1b[2m   ◌ thinking\x1b[0m",
            "\r\x1b[2K\x1b[1A\r\x1b[2K",
            "\x1b[2m   ✓ read src/parser.rs\x1b[0m",
            "\r\n\r\x1b[2K\x1b[2m   ✓ searched for parse_error\x1b[0m",
            "\r\n\r\x1b[2K\x1b[2m   ◌ editing src/parser.rs\x1b[0m",
            "\r\x1b[2K\x1b[1A\r\x1b[2K\x1b[1A\r\x1b[2K",
            "   Done.\n",
        )
    );
}

#[test]
fn plain_multiline_transient_stack_is_silent() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Plain);
    renderer
        .render_transient_stack(&[
            String::from("✓ read src/parser.rs"),
            String::from("◌ thinking"),
        ])
        .unwrap();

    assert_eq!(renderer.into_inner().unwrap(), Vec::<u8>::new());
}

#[test]
fn multiline_transient_stack_shrinks_before_durable_output() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
    renderer
        .render_transient_stack(&[
            String::from("✓ read one"),
            String::from("✓ read two"),
            String::from("✓ read three"),
            String::from("◌ thinking"),
        ])
        .unwrap();
    renderer
        .render_transient_stack(&[String::from("✓ read three"), String::from("◌ thinking")])
        .unwrap();
    renderer
        .render(&InterpreterEvent::AssistantDelta(String::from("Done.")))
        .unwrap();

    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert!(output.contains(concat!(
        "\r\x1b[2K\x1b[1A\r\x1b[2K\x1b[1A",
        "\r\x1b[2K\x1b[1A\r\x1b[2K",
        "\x1b[2m   ✓ read three\x1b[0m",
    )));
    assert!(output.ends_with(concat!("\r\x1b[2K\x1b[1A\r\x1b[2K", "   Done.\n",)));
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
fn ansi_activity_updates_in_place_and_is_replaced_by_durable_output() {
    let mut renderer = ReplRenderer::new(Vec::new(), 12, OutputStyle::Ansi);
    for elapsed_millis in [0, 1_200] {
        renderer
            .render(&InterpreterEvent::Activity(InterpreterActivity {
                kind: ActivityKind::Thinking { attempt: 1 },
                elapsed_millis,
            }))
            .unwrap();
    }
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
fn command_preview_handles_length_newlines_and_unicode_width() {
    assert_eq!(command_preview("cargo test", 80), "cargo test");
    assert_eq!(command_preview("cargo test\n", 80), "cargo test");
    assert_eq!(
        command_preview("python - <<'PY'\nprint('long script')\nPY", 80),
        "python - <<'PY' … · 3 lines"
    );

    let long =
        "cargo test --workspace --all-features --package ansi --test repl_backend -- --nocapture";
    let preview = command_preview(long, 60);
    assert!(preview.width() <= 60);
    assert!(preview.starts_with("cargo test"));
    assert!(preview.ends_with("--nocapture"));
    assert!(!preview.contains("--package ansi"));

    let wide = "printf '界界界界界界界界界界界界界界界界界界界界'";
    let wide_preview = command_preview(wide, 32);
    assert!(wide_preview.width() <= 32);
    assert!(wide_preview.starts_with("printf"));
    assert!(wide_preview.contains('…'));
    assert!(wide_preview.contains('界'));
    assert!(wide_preview.ends_with('\''));
}

#[test]
fn markdown_and_diff_styling_respects_ansi_monochrome_and_plain_modes() {
    let markdown = "## Summary\nUse `ansi init` to **connect**.\n```rust\nfn main() {}\n```\n```diff\n@@ -1 +1 @@\n-old\n+new\n```\n";

    let mut ansi = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi);
    ansi.render(&InterpreterEvent::AssistantText(markdown.into()))
        .unwrap();
    let ansi_out = String::from_utf8(ansi.into_inner().unwrap()).unwrap();
    assert!(
        ansi_out.contains("\x1b[1;36m## Summary\x1b[0m"),
        "{ansi_out:?}"
    );
    assert!(
        ansi_out.contains("\x1b[36mansi init\x1b[0m"),
        "{ansi_out:?}"
    );
    assert!(ansi_out.contains("\x1b[1mconnect\x1b[0m"), "{ansi_out:?}");
    assert!(
        ansi_out.contains("\x1b[36mfn main() {}\x1b[0m"),
        "{ansi_out:?}"
    );
    assert!(ansi_out.contains("\x1b[31m-old\x1b[0m"), "{ansi_out:?}");
    assert!(ansi_out.contains("\x1b[32m+new\x1b[0m"), "{ansi_out:?}");

    let mut mono = ReplRenderer::new(Vec::new(), 1, OutputStyle::Monochrome);
    mono.render(&InterpreterEvent::AssistantText(markdown.into()))
        .unwrap();
    let mono_out = String::from_utf8(mono.into_inner().unwrap()).unwrap();
    assert!(
        mono_out.contains("\x1b[1m## Summary\x1b[0m"),
        "{mono_out:?}"
    );
    assert!(mono_out.contains("\x1b[1mconnect\x1b[0m"), "{mono_out:?}");
    assert!(!mono_out.contains("\x1b[36m"), "{mono_out:?}");
    assert!(!mono_out.contains("\x1b[32m"), "{mono_out:?}");
    assert!(!mono_out.contains("\x1b[31m"), "{mono_out:?}");

    let mut plain = ReplRenderer::new(Vec::new(), 1, OutputStyle::Plain);
    plain
        .render(&InterpreterEvent::AssistantText(markdown.into()))
        .unwrap();
    let plain_out = String::from_utf8(plain.into_inner().unwrap()).unwrap();
    assert!(!plain_out.contains('\x1b'), "{plain_out:?}");
    assert!(plain_out.contains("## Summary"));
    assert!(plain_out.contains("`ansi init`"));
    assert!(plain_out.contains("**connect**"));
}

#[test]
fn streamed_markdown_deltas_handle_split_tokens_and_unclosed_markers() {
    let mut renderer = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi);
    for chunk in [
        "## ",
        "Plan\n",
        "Run `cargo ",
        "test` for **all",
        " crates**.\n",
        "Unclosed *star and `tick",
    ] {
        renderer
            .render(&InterpreterEvent::AssistantDelta(chunk.into()))
            .unwrap();
    }
    let output = String::from_utf8(renderer.into_inner().unwrap()).unwrap();
    assert!(output.contains("\x1b[1;36m## Plan\x1b[0m\n"), "{output:?}");
    assert!(output.contains("\x1b[36mcargo test\x1b[0m"), "{output:?}");
    assert!(output.contains("\x1b[1mall crates\x1b[0m"), "{output:?}");
    assert!(output.contains("Unclosed *star and `tick\n"), "{output:?}");
}

#[test]
fn diff_inspections_highlight_added_removed_and_hunk_lines() {
    use ansi_interpreter::{DiffInspection, InterpreterInspection};

    let diff =
        InterpreterEvent::Inspection(InterpreterInspection::Diff(Box::new(DiffInspection {
            status: " M src/lib.rs".into(),
            stat: String::new(),
            patch: "diff --git a/src/lib.rs b/src/lib.rs\n@@ -1,2 +1,2 @@\n-old()\n+new()\n ctx()"
                .into(),
            truncated_lines: 0,
        })));

    let mut ansi = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi);
    ansi.render(&diff).unwrap();
    let ansi_out = String::from_utf8(ansi.into_inner().unwrap()).unwrap();
    assert!(
        ansi_out.contains("\x1b[1;36mstatus:\x1b[0m"),
        "{ansi_out:?}"
    );
    assert!(ansi_out.contains("\x1b[1mdiff --git"), "{ansi_out:?}");
    assert!(
        ansi_out.contains("\x1b[36m@@ -1,2 +1,2 @@\x1b[0m"),
        "{ansi_out:?}"
    );
    assert!(ansi_out.contains("\x1b[31m-old()\x1b[0m"), "{ansi_out:?}");
    assert!(ansi_out.contains("\x1b[32m+new()\x1b[0m"), "{ansi_out:?}");
    assert!(ansi_out.contains("   ctx()\n"), "{ansi_out:?}");

    let mut plain = ReplRenderer::new(Vec::new(), 1, OutputStyle::Plain);
    plain.render(&diff).unwrap();
    let plain_out = String::from_utf8(plain.into_inner().unwrap()).unwrap();
    assert!(!plain_out.contains('\x1b'), "{plain_out:?}");
    assert!(plain_out.contains("+new()"));

    // Plain notices stay plain notices even if they mention diff-like text.
    let mut notice = ReplRenderer::new(Vec::new(), 1, OutputStyle::Ansi);
    notice
        .render(&InterpreterEvent::Notice("status:\n+not-a-diff".into()))
        .unwrap();
    let notice_out = String::from_utf8(notice.into_inner().unwrap()).unwrap();
    assert!(
        !notice_out.contains("\x1b[32m+not-a-diff"),
        "{notice_out:?}"
    );
    assert!(notice_out.contains("\x1b[36m"), "{notice_out:?}");
}
