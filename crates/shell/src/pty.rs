//! The pseudo-terminal a persistent shell runs on, switched between a quiet
//! agent mode for framed commands and the cooked human mode for attachment.

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::termios::{self, LocalFlags, OutputFlags, SetArg, SpecialCharacterIndices, Termios};
use std::io;
use std::os::fd::OwnedFd;
use tokio::io::unix::AsyncFd;

pub(crate) struct Terminal {
    master: AsyncFd<OwnedFd>,
    cooked: Termios,
}

impl Terminal {
    pub(crate) fn new(master: OwnedFd) -> io::Result<Self> {
        let cooked = termios::tcgetattr(&master)?;
        let flags = OFlag::from_bits_retain(fcntl(&master, FcntlArg::F_GETFL)?);
        fcntl(&master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        // SAFETY: `master` is an `OwnedFd` moved into `AsyncFd`, so the file
        // descriptor remains open, valid, and unclosed for the lifetime of the
        // registration.
        #[allow(unsafe_code)]
        let master = unsafe { AsyncFd::register(master) }?;
        let terminal = Self { master, cooked };
        terminal.agent_mode()?;
        Ok(terminal)
    }
    pub(crate) fn agent_mode(&self) -> io::Result<()> {
        let mut mode = self.cooked.clone();
        mode.local_flags
            .remove(LocalFlags::ECHO | LocalFlags::ICANON);
        mode.output_flags.remove(OutputFlags::OPOST);
        mode.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        mode.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        termios::tcsetattr(self.master.get_ref(), SetArg::TCSANOW, &mode)?;
        Ok(())
    }
    pub(crate) fn human_mode(&self, rows: u16, columns: u16) -> io::Result<()> {
        termios::tcsetattr(self.master.get_ref(), SetArg::TCSANOW, &self.cooked)?;
        self.resize(rows, columns)
    }
    pub(crate) fn resize(&self, rows: u16, columns: u16) -> io::Result<()> {
        let size = rustix::termios::Winsize {
            ws_row: rows.max(1),
            ws_col: columns.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        rustix::termios::tcsetwinsize(self.master.get_ref(), size)?;
        Ok(())
    }
    pub(crate) async fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.master.readable().await?;
            let result = ready.try_io(|fd| {
                match nix::unistd::read(fd.get_ref(), bytes) {
                    Ok(count) => Ok(count),
                    // The PTY reports EIO once the shell side has closed.
                    Err(Errno::EIO) => Ok(0),
                    Err(error) => Err(error.into()),
                }
            });
            if let Ok(result) = result {
                return result;
            }
        }
    }
    pub(crate) async fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut ready = self.master.writable().await?;
            let result = ready.try_io(|fd| Ok(nix::unistd::write(fd.get_ref(), bytes)?));
            if let Ok(result) = result {
                let count = result?;
                if count == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                bytes = &bytes[count..];
            }
        }
        Ok(())
    }
}
