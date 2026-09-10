//! Terminal primitives the safe crates cannot express without `unsafe`.

use std::io;
use std::os::fd::AsRawFd;

/// Queues one byte in the input of the terminal `terminal` refers to, as if
/// it had been typed.
///
/// The caller must be in the terminal's session; a background process group
/// should call [`ignore_terminal_stop_signals`] first or the kernel stops it.
///
/// # Errors
///
/// Returns [`io::Error`] when the descriptor is not a terminal the process
/// may control or the platform refuses the injection.
pub fn inject_terminal_input(terminal: &impl AsRawFd, byte: u8) -> io::Result<()> {
    let key = byte as libc::c_char;
    // SAFETY: TIOCSTI reads exactly one byte through the pointer for the
    // duration of the call, and `key` outlives it.
    let result = unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSTI as _, &key) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
