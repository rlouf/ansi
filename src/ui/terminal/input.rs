//! Collects redirected standard input as a prompt or as evidence.

use std::io::{self, Read};
use std::os::fd::AsFd;
use std::sync::atomic::{AtomicBool, Ordering};

use nix::poll::{PollFd, PollFlags, poll};

/// The most redirected input one run collects.
pub(crate) const MAX_STDIN_BYTES: usize = 1024 * 1024;

/// Reads `reader` to its end, checking `cancelled` between polls so an
/// interrupt ends collection even while the writer keeps the pipe open.
///
/// # Errors
///
/// Returns [`io::ErrorKind::Interrupted`] once `cancelled` is set,
/// [`io::ErrorKind::InvalidData`] when the input exceeds [`MAX_STDIN_BYTES`]
/// or is not UTF-8, and the reader's own error otherwise.
pub(crate) fn read_prompt_input(
    reader: &mut (impl Read + AsFd),
    cancelled: &AtomicBool,
) -> io::Result<String> {
    let mut input = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "input collection cancelled",
            ));
        }
        let mut descriptors = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        match poll(&mut descriptors, 50_u16) {
            Ok(0) => continue,
            Ok(_ready) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(io::Error::from_raw_os_error(error as i32)),
        }
        let length = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if input.len().saturating_add(length) > MAX_STDIN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stdin exceeds the 1 MiB input limit",
            ));
        }
        input.extend_from_slice(&buffer[..length]);
    }
    String::from_utf8(input).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write as _};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{MAX_STDIN_BYTES, read_prompt_input};

    #[test]
    fn bounded_input_keeps_complete_unicode_and_rejects_excess() {
        let input = "é".repeat(MAX_STDIN_BYTES / 2);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(input.as_bytes()).unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        let cancelled = AtomicBool::new(false);
        assert_eq!(read_prompt_input(&mut file, &cancelled).unwrap(), input);
        file.write_all(b"x").unwrap();
        std::io::Seek::rewind(&mut file).unwrap();
        assert_eq!(
            read_prompt_input(&mut file, &cancelled).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn open_input_pipe_can_be_cancelled_before_eof() {
        let (mut reader, _writer) = UnixStream::pair().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::clone(&cancelled);
        let worker = std::thread::spawn(move || read_prompt_input(&mut reader, &cancellation));
        std::thread::sleep(Duration::from_millis(80));
        cancelled.store(true, Ordering::SeqCst);
        assert_eq!(
            worker.join().unwrap().unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
