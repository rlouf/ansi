//! The runtime's wire-level client. No dependency on the host, its store,
//! or its execution machinery: all effects pass through the namespace.

use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

pub use ansi_transport::Endpoint;
use ansi_transport::{Client, Interrupter};
use serde_json::Value;

/// A serialized connection to an actor's namespace.
pub struct Namespace(Mutex<Client>);

impl Namespace {
    /// Attaches to a named actor (empty for the runtime root).
    pub fn attach(socket: &Path, name: &str) -> io::Result<Self> {
        Self::connect(&Endpoint::Unix(socket.to_path_buf()), name)
    }

    /// Connects over either native transport.
    pub fn connect(endpoint: &Endpoint, name: &str) -> io::Result<Self> {
        Ok(Self(Mutex::new(Client::attach_endpoint(endpoint, name)?)))
    }

    /// Attaches with bounded socket reply waits.
    pub fn attach_with_timeout(socket: &Path, name: &str, timeout: Duration) -> io::Result<Self> {
        Ok(Self(Mutex::new(Client::attach_with_timeout(
            socket, name, timeout,
        )?)))
    }

    fn client(&self) -> MutexGuard<'_, Client> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads a namespace file.
    pub fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.client().read(path)
    }

    /// Lists a namespace directory.
    pub fn list(&self, path: &str) -> io::Result<Vec<String>> {
        self.client().list(path)
    }

    /// Submits one JSON control record and reads its response on the same fid.
    pub fn call(&self, path: &str, record: &Value) -> io::Result<Vec<u8>> {
        self.client().call(path, format!("{record}\n").as_bytes())
    }
}

/// A growing file read on its own connection. Dropping this handle interrupts
/// a parked read without cancelling work on the runtime.
pub struct Follower<T> {
    /// Records parsed by the caller's decoder.
    pub items: mpsc::Receiver<T>,
    interrupt: Interrupter,
}

impl<T> Drop for Follower<T> {
    fn drop(&mut self) {
        self.interrupt.interrupt();
    }
}

/// Follows newline-delimited records from the supplied initial offset.
pub fn follow<T: Send + 'static>(
    socket: &Path,
    name: &str,
    path: &str,
    offset: u64,
    parse: impl Fn(&[u8]) -> Option<T> + Send + 'static,
) -> io::Result<Follower<T>> {
    follow_endpoint(
        &Endpoint::Unix(socket.to_path_buf()),
        name,
        path,
        offset,
        parse,
    )
}

/// Follows records over either native transport.
pub fn follow_endpoint<T: Send + 'static>(
    endpoint: &Endpoint,
    name: &str,
    path: &str,
    mut offset: u64,
    parse: impl Fn(&[u8]) -> Option<T> + Send + 'static,
) -> io::Result<Follower<T>> {
    let mut client = Client::attach_endpoint(endpoint, name)?;
    let interrupt = client.interrupter()?;
    let fid = client.open_for_reading(path)?;
    let (sender, items) = mpsc::channel();
    thread::Builder::new()
        .name(format!(
            "ansi-follow-{}",
            path.rsplit('/').next().unwrap_or(path)
        ))
        .spawn(move || {
            let mut partial = Vec::new();
            while let Ok(bytes) = client.read_fid_at(&fid, offset) {
                if bytes.is_empty() {
                    return;
                }
                offset += bytes.len() as u64;
                partial.extend_from_slice(&bytes);
                while let Some(end) = partial.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = partial.drain(..=end).collect();
                    if let Some(item) = parse(&line)
                        && sender.send(item).is_err()
                    {
                        return;
                    }
                }
            }
        })?;
    Ok(Follower { items, interrupt })
}
