use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::{Request, RequestId, Service};

/// Bounds per-open buffering independently of service execution limits.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Limits prepared request bytes.
    pub request_bytes: usize,
    /// Limits a reply retained by this handle.
    pub reply_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_bytes: 64 * 1024,
            reply_bytes: 16 * 1024 * 1024,
        }
    }
}

enum State {
    Preparing(Vec<u8>),
    Pending(Box<dyn Request>),
    Reply {
        bytes: Arc<[u8]>,
        position: usize,
    },
    Eof,
    Failed {
        kind: io::ErrorKind,
        message: String,
    },
}

/// Owns one open `rpc` handle's buffered exchange.
///
/// Writes prepare input. The first nonempty read submits it exactly once.
/// Pending reads return [`io::ErrorKind::WouldBlock`]; a transport must wait
/// outside its connection-wide lock. Reply reads use their own position,
/// independent of input bytes written. Only a read returning EOF enables a
/// new exchange on this handle. Failure is sticky until close.
pub struct Exchange {
    service: Arc<dyn Service>,
    limits: Limits,
    state: State,
    request_id: Option<RequestId>,
}

impl Exchange {
    /// Opens a private request buffer for an already-authorized operation.
    pub fn new(service: Arc<dyn Service>, limits: Limits) -> Self {
        Self {
            service,
            limits,
            state: State::Preparing(Vec::new()),
            request_id: None,
        }
    }

    /// Returns the current exchange's identity once acceptance succeeds.
    pub fn request_id(&self) -> Option<&RequestId> {
        self.request_id.as_ref()
    }

    fn fail(&mut self, error: io::Error) -> io::Error {
        self.state = State::Failed {
            kind: error.kind(),
            message: error.to_string(),
        };
        error
    }
}

impl Read for Exchange {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            match &mut self.state {
                State::Preparing(input) => {
                    let request = match self.service.submit(input) {
                        Ok(request) => request,
                        Err(error) => return Err(self.fail(error)),
                    };
                    self.request_id = Some(request.id().clone());
                    self.state = State::Pending(request);
                }
                State::Pending(request) => {
                    let bytes = match request.poll() {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => return Err(io::ErrorKind::WouldBlock.into()),
                        Err(error) => return Err(self.fail(error)),
                    };
                    if bytes.len() > self.limits.reply_bytes {
                        return Err(self.fail(io::Error::new(
                            io::ErrorKind::FileTooLarge,
                            "reply exceeds this handle's buffer limit; recover it through the service",
                        )));
                    }
                    self.state = State::Reply { bytes, position: 0 };
                }
                State::Reply { bytes, position } => {
                    let count = output.len().min(bytes.len() - *position);
                    if count == 0 {
                        self.state = State::Eof;
                        return Ok(0);
                    }
                    output[..count].copy_from_slice(&bytes[*position..*position + count]);
                    *position += count;
                    return Ok(count);
                }
                State::Eof => return Ok(0),
                State::Failed { kind, message } => {
                    return Err(io::Error::new(*kind, message.clone()));
                }
            }
        }
    }
}

impl Write for Exchange {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        if input.len() > self.limits.request_bytes {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        match &mut self.state {
            State::Preparing(bytes) => {
                if input.len() > self.limits.request_bytes.saturating_sub(bytes.len()) {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
                bytes.extend_from_slice(input);
            }
            State::Eof => {
                self.state = State::Preparing(input.to_vec());
                self.request_id = None;
            }
            State::Pending(_)
            | State::Reply {
                bytes: _,
                position: _,
            } => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "consume reply EOF before writing",
                ));
            }
            State::Failed { kind, message } => {
                return Err(io::Error::new(*kind, message.clone()));
            }
        }
        Ok(input.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
