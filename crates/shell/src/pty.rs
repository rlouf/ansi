use nix::sys::termios::{self, LocalFlags, OutputFlags, SetArg, SpecialCharacterIndices, Termios};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use tokio::io::unix::AsyncFd;

pub(crate) struct Terminal {
    master: AsyncFd<OwnedFd>,
    cooked: Termios,
}

impl Terminal {
    pub(crate) fn new(master: OwnedFd) -> io::Result<Self> {
        let cooked = termios::tcgetattr(&master)?;
        let flags = unsafe { nix::libc::fcntl(master.as_raw_fd(), nix::libc::F_GETFL) };
        if flags < 0
            || unsafe {
                nix::libc::fcntl(
                    master.as_raw_fd(),
                    nix::libc::F_SETFL,
                    flags | nix::libc::O_NONBLOCK,
                )
            } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let terminal = Self {
            master: AsyncFd::new(master)?,
            cooked,
        };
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
        let size = nix::libc::winsize {
            ws_row: rows.max(1),
            ws_col: columns.max(1),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe {
            nix::libc::ioctl(
                self.master.get_ref().as_raw_fd(),
                nix::libc::TIOCSWINSZ,
                &size,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    pub(crate) async fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            let mut ready = self.master.readable().await?;
            let result = ready.try_io(|fd| {
                let count = unsafe {
                    nix::libc::read(
                        fd.get_ref().as_raw_fd(),
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                    )
                };
                if count >= 0 {
                    return Ok(count as usize);
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(nix::libc::EIO) {
                    return Ok(0);
                }
                Err(error)
            });
            if let Ok(result) = result {
                return result;
            }
        }
    }
    pub(crate) async fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let mut ready = self.master.writable().await?;
            let result = ready.try_io(|fd| {
                let count = unsafe {
                    nix::libc::write(fd.get_ref().as_raw_fd(), bytes.as_ptr().cast(), bytes.len())
                };
                if count < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(count as usize)
            });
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
