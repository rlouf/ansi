//! What the process can learn from its terminal and streams: whether it runs
//! in the foreground, whether stdout still has a reader, what stdin is
//! connected to, and how to nudge the line editor.
//!
//! Every presentation concern that touches a file descriptor lives here, so
//! the presenters in the parent module stay generic over [`Write`](std::io::Write).

mod checklist;
mod input;
mod oneshot;
mod picker;
mod prompt;
mod shell;
pub mod zsh;

pub use checklist::{BadgeTone, ChecklistCommand, ChecklistRow, run_checklist};
pub use input::{MAX_STDIN_BYTES, read_prompt_input};
pub use oneshot::TurnHeader;
pub use picker::{SessionRow, SessionTableRow, format_session_table};
pub use prompt::{
    PromptOutcome, SelectItem, is_interactive_tty, prompt_confirm, prompt_secret, prompt_text,
    select_filterable, select_option, terminal_size,
};
pub use shell::{AnswerPlacement, BackgroundSafeWriter, PipeOutput, ShellOutput};

use std::io::{self, IsTerminal};
use std::os::fd::AsFd;

use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::stat::{SFlag, fstat};

/// Reports whether stderr reaches a person rather than a file or pipe.
pub fn stderr_is_terminal() -> bool {
    io::stderr().is_terminal()
}

/// Reports whether another child owns the foreground of the controlling terminal.
///
/// A backgrounded process must not write to the terminal or claim its input.
pub fn background_process() -> bool {
    let Ok(terminal) = std::fs::File::open("/dev/tty") else {
        return false;
    };
    nix::unistd::tcgetpgrp(&terminal).is_ok_and(|foreground| foreground != nix::unistd::getpgrp())
}

/// Fails with [`io::ErrorKind::BrokenPipe`] when a pipe or socket has lost its
/// reader, so a presenter can stop before writing an answer nobody receives.
///
/// Files, terminals, and the null device are always open.
///
/// # Errors
///
/// Returns [`io::ErrorKind::BrokenPipe`] for a closed pipe or socket, and the
/// operating system's error when the descriptor cannot be inspected.
pub fn require_open_output(stream: &impl AsFd) -> io::Result<()> {
    let metadata = fstat(stream).map_err(|error| match error {
        nix::errno::Errno::EBADF => {
            io::Error::new(io::ErrorKind::BrokenPipe, "output stream closed")
        }
        error => io::Error::from_raw_os_error(error as i32),
    })?;
    let kind = SFlag::from_bits_truncate(metadata.st_mode & SFlag::S_IFMT.bits());
    if kind != SFlag::S_IFIFO && kind != SFlag::S_IFSOCK {
        return Ok(());
    }
    let mut descriptors = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
    match poll(&mut descriptors, 0_u8) {
        Ok(_ready) => {}
        Err(nix::errno::Errno::EINTR) => return Ok(()),
        Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
    }
    let flags = descriptors[0].revents().unwrap_or_else(PollFlags::empty);
    if flags.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL) {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "output stream closed",
        ));
    }
    Ok(())
}

/// Strips ANSI escape sequences, flattens whitespace (`\r`, `\n`, `\t` to `' '`),
/// and drops remaining control characters so untrusted strings (such as remote
/// tool descriptions) cannot inject escape codes or corrupt single-line terminal
/// layouts.
pub(super) fn sanitize_single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI sequence: ESC [ ... <0x40..=0x7E>
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC sequence: ESC ] ... (BEL | ESC \)
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Two-character ESC sequence.
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if matches!(ch, '\n' | '\r' | '\t') {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

/// Sanitizes `text` to a single line and truncates it to at most `max_cols`
/// terminal display columns (appending `…` when truncated).
pub(super) fn truncate_display_width(text: &str, max_cols: usize) -> String {
    use unicode_width::{UnicodeWidthChar as _, UnicodeWidthStr as _};

    if max_cols == 0 {
        return String::new();
    }
    let clean = sanitize_single_line(text);
    if clean.width() <= max_cols {
        return clean;
    }
    if max_cols == 1 {
        return "…".to_owned();
    }
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in clean.chars() {
        let width = ch.width().unwrap_or(0);
        if used + width > budget {
            break;
        }
        out.push(ch);
        used += width;
    }
    out.push('…');
    out
}

/// Truncates `text` to `target_cols` display columns and pads with ASCII spaces
/// to reach exactly `target_cols` columns.
pub(super) fn pad_display_width(text: &str, target_cols: usize) -> String {
    use unicode_width::UnicodeWidthStr as _;

    let shown = truncate_display_width(text, target_cols);
    let pad = target_cols.saturating_sub(shown.width());
    if pad == 0 {
        shown
    } else {
        format!("{shown}{}", " ".repeat(pad))
    }
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr as _;

    #[test]
    fn null_device_and_regular_file_are_valid_output_streams() {
        let null = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        super::require_open_output(&null).unwrap();
        let file = tempfile::tempfile().unwrap();
        super::require_open_output(&file).unwrap();
    }

    #[test]
    fn disconnected_output_is_detected_before_writing_an_answer() {
        let (consumer, output) = nix::unistd::pipe().unwrap();
        super::require_open_output(&output).unwrap();
        drop(consumer);
        assert_eq!(
            super::require_open_output(&output).unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn sanitize_and_truncate_respect_display_width_and_strip_escapes() {
        assert_eq!(
            super::sanitize_single_line("\x1b[31mred\x1b[0m\tline1\r\nline2\x07\x1b]0;title\x07"),
            "red line1  line2"
        );
        // CJK wide characters take 2 columns each.
        let truncated = super::truncate_display_width("你好世界", 5);
        assert_eq!(truncated, "你好…");
        assert!(truncated.width() <= 5);
        let padded = super::pad_display_width("你好", 6);
        assert_eq!(padded, "你好  ");
        assert_eq!(padded.width(), 6);
    }
}
