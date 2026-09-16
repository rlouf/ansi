//! A question asked on the controlling terminal while a child runs.

use std::io::{self, BufRead as _, Write as _};
use std::sync::mpsc;

use super::background_process;

/// One question printed on the terminal, with its answer read on a
/// background thread so the caller can keep polling the runtime.
pub(crate) struct TerminalQuestion {
    text: String,
    answer: mpsc::Receiver<io::Result<String>>,
    shown: bool,
}

impl TerminalQuestion {
    /// Opens the controlling terminal and starts reading one line from it.
    ///
    /// The question is not printed until [`Self::show`] finds the process
    /// in the foreground.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no controlling terminal or the reader
    /// thread cannot start.
    pub(crate) fn open(text: String) -> io::Result<Self> {
        let terminal = std::fs::File::open("/dev/tty")?;
        let (sender, answer) = mpsc::channel();
        std::thread::Builder::new()
            .name("ansi-question".to_owned())
            .spawn(move || {
                let _sent = sender.send(read_answer(terminal));
            })?;
        Ok(Self {
            text,
            answer,
            shown: false,
        })
    }

    /// Prints the question once, the first time the process owns the
    /// terminal's foreground.
    ///
    /// # Errors
    ///
    /// Returns the terminal's write error.
    pub(crate) fn show(&mut self) -> io::Result<()> {
        if self.shown || background_process() {
            return Ok(());
        }
        let mut terminal = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
        writeln!(terminal, "\n✦ {}", self.text)?;
        terminal.flush()?;
        self.shown = true;
        Ok(())
    }

    /// Returns the typed answer once there is one.
    ///
    /// # Errors
    ///
    /// Returns the reader's error, or [`io::ErrorKind::BrokenPipe`] when
    /// the reader thread stopped without an answer.
    pub(crate) fn try_answer(&mut self) -> io::Result<Option<String>> {
        match self.answer.try_recv() {
            Ok(answer) => answer.map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the terminal input reader stopped",
            )),
        }
    }
}

fn read_answer(terminal: std::fs::File) -> io::Result<String> {
    let mut line = String::new();
    let count = io::BufReader::new(terminal).read_line(&mut line)?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "terminal input closed",
        ));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}
