//! What the process can learn from its terminal and streams: whether it runs
//! in the foreground, whether stdout still has a reader, what stdin is
//! connected to, and how to nudge the line editor.
//!
//! Every presentation concern that touches a file descriptor lives here, so
//! the presenters in the parent module stay generic over [`Write`](std::io::Write).

mod input;
mod oneshot;
mod picker;
mod prompt_link;
mod question;
mod shell;
pub(crate) mod zsh;

pub(crate) use input::{MAX_STDIN_BYTES, read_prompt_input};
pub(crate) use oneshot::{TurnHeader, print_resume_guidance, print_turn_opening};
pub(crate) use picker::{SessionChoice, SessionRow, prompt_for_session, session_line};
pub(crate) use prompt_link::{ControlLine, PromptLink, control_lines, parse_control, parse_follow};
pub(crate) use question::TerminalQuestion;
pub(crate) use shell::{AnswerPlacement, JobOutput, PipeOutput, ShellOutput};

use std::io::{self, IsTerminal};
use std::os::fd::AsFd;

use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::stat::{SFlag, fstat};

/// Reports whether stderr reaches a person rather than a file or pipe.
pub(crate) fn stderr_is_terminal() -> bool {
    io::stderr().is_terminal()
}

/// Reports whether another job owns the foreground of the controlling terminal.
///
/// A backgrounded process must not write to the terminal or claim its input.
pub(crate) fn background_process() -> bool {
    let Ok(terminal) = std::fs::File::open("/dev/tty") else {
        return false;
    };
    nix::unistd::tcgetpgrp(&terminal).is_ok_and(|foreground| foreground != nix::unistd::getpgrp())
}

/// Reports whether the process runs as a filter: stdout is redirected and
/// stdin is fed from a pipe or a regular file.
pub(crate) fn runs_as_filter() -> bool {
    let Ok(input) = fstat(io::stdin()) else {
        return false;
    };
    let kind = SFlag::from_bits_truncate(input.st_mode & SFlag::S_IFMT.bits());
    !io::stdout().is_terminal() && (kind == SFlag::S_IFIFO || kind == SFlag::S_IFREG)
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
pub(crate) fn require_open_output(stream: &impl AsFd) -> io::Result<()> {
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

/// Types one byte into the controlling terminal's input queue so the line
/// editor's key loop runs once the current widget returns: a carriage return
/// accepts the buffer the widget filled, and a byte bound to a no-op widget
/// makes the editor redraw through its hooks, so syntax highlighting sees a
/// staged command before the person touches a key.
///
/// # Errors
///
/// Returns an error when there is no controlling terminal or the injection
/// ioctl is refused.
pub(crate) fn kick_terminal(byte: u8) -> io::Result<()> {
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")?;
    ansi_executor::inject_terminal_input(&terminal, byte)?;
    Ok(())
}

#[cfg(test)]
mod tests {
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
}
