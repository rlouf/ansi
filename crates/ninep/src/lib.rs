//! Serves actor views and host-provided services over 9P2000.L.
//!
//! The host supplies actor identities and content. This transport does not
//! authenticate actors from pathnames or own runtime state. The host provides
//! service execution and persistence. A trusted broker must expose only the
//! appropriate actor subtree; the shared attachment is not an authentication boundary.

#![warn(missing_docs)]

mod client;
pub use client::Client;
mod filesystem;
mod server;
mod service;
pub use service::{Control, Entry, Invocation, Listing, Reader, Service, Stream, View, Wake};

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// Owns a filesystem provider and its serving thread.
///
/// # Examples
///
/// ```no_run
/// let server = ansi_ninep::Server::bind("/tmp/ansi-private/view.sock")?;
/// server.add_actor("p-42", "Read /workspace to inspect the project.\n")?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct Server {
    tree: Arc<Mutex<filesystem::Tree>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
}

impl Server {
    /// Binds a Unix socket in a caller-owned private directory.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let server = ansi_ninep::Server::bind("/tmp/ansi-private/view.sock")?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the socket or serving thread cannot start.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        match std::fs::symlink_metadata(&path) {
            Ok(_metadata) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let tree = Arc::new(Mutex::new(filesystem::Tree::new()));
        let filesystem = filesystem::ActorFilesystem(
            Arc::clone(&tree),
            Arc::new(tokio::sync::Semaphore::new(32)),
        );
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (ready, readiness) = mpsc::sync_channel(1);
        let socket = path.clone();
        let thread = std::thread::Builder::new().name("ansi-ninep".into()).spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => { let _sent = ready.send(Err(error)); return; }
            };
            runtime.block_on(async move {
                let serving = server::serve(filesystem, &socket);
                tokio::pin!(serving);
                let startup = async {
                    for _attempt in 0..200 {
                        if socket.exists() { return Ok(()); }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(io::Error::new(io::ErrorKind::TimedOut, "9P socket did not become ready"))
                };
                tokio::select! {
                    result = &mut serving => { let _sent = ready.send(Err(io::Error::other(format!("9P server stopped: {result:?}")))); return; }
                    result = startup => { if result.is_err() { let _sent = ready.send(result); return; } }
                }
                let _sent = ready.send(Ok(()));
                tokio::select! { _result = &mut serving => {}, _result = stopped => {} }
            });
        })?;
        let startup = readiness.recv().map_err(io::Error::other)?;
        if let Err(error) = startup {
            let _joined = thread.join();
            return Err(error);
        }
        Ok(Self {
            tree,
            stop: Some(stop),
            thread: Some(thread),
            path,
        })
    }

    /// Adds an actor's immutable help, identity, and empty discovery indexes.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # let server = ansi_ninep::Server::bind("/tmp/ansi-private/view.sock")?;
    /// server.add_actor("p-42", "Inspect /workspace.\n")?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error for invalid or duplicate actor names.
    pub fn add_actor(&self, actor: &str, help: &str) -> io::Result<()> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .add_actor(actor, help)
    }

    /// Mounts a host-authorized service in one actor's tool namespace.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid names, missing actors, or duplicate mounts.
    pub fn add_service(
        &self,
        actor: &str,
        server: &str,
        tool: &str,
        service: Arc<dyn Service>,
    ) -> io::Result<()> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .add_service(actor, server, tool, service)
    }

    /// Mounts a dynamic entry at `/ACTOR/NAME`: a directory whose children the
    /// host names on demand, a view computed on open, or a control file.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid names, missing actors, or a name already
    /// taken in the actor's root.
    pub fn mount(&self, actor: &str, name: &str, entry: Entry) -> io::Result<()> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .mount(actor, name, entry)
    }

    /// Returns the provider's Unix socket path.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let server = ansi_ninep::Server::bind("/tmp/ansi-private/view.sock")?;
    /// assert!(server.socket().is_absolute());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn socket(&self) -> &Path {
        &self.path
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _sent = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}
