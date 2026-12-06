//! Serves actor views and host-provided actions over 9P2000.L.
//!
//! The host supplies actor identities and content. This transport does not
//! authenticate actors from pathnames or own runtime state. The host provides
//! action execution and persistence, and decides which subtree each client
//! may see; the shared attachment is not an authentication boundary.
//!
//! Two kinds of socket serve one tree. The private socket attaches at the
//! root, and a client walks to an actor whose unguessable name it was given:
//! that is the guest's door, and the name is its credential. A named socket
//! attaches straight at an actor by a name the host resolves, a session id
//! for instance: that is the door for clients the host already trusts.

#![warn(missing_docs)]

pub mod action;
pub use action::{
    ACTION_SPEC_VERSION, Action, ActionError, ActionErrorCode, ActionId, ActionIdError,
    ActionOutcome, ActionReply, ActionRequest, ActionSpec, CompiledSchema, InvocationState,
    action_entry, validate_input,
};
pub use ansi_transport::{Client, Endpoint, Fid, Interrupter, invoke};
mod filesystem;

mod server;
mod service;
pub use service::{
    Control, Entry, Invocation, Listing, MutableDirectory, MutableFile, Reader, Stream, View, Wake,
};

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

/// Maps the name a client attaches with on a named socket to an actor.
pub type Resolver = Arc<dyn Fn(&str) -> io::Result<String> + Send + Sync>;

/// Owns a filesystem provider and its serving thread.
pub struct Server {
    tree: Arc<Mutex<filesystem::Tree>>,
    filesystem: filesystem::ActorFilesystem,
    handle: tokio::runtime::Handle,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
}

/// A named socket, unbound and removed when dropped.
pub struct Listener {
    path: PathBuf,
    task: tokio::task::AbortHandle,
    filesystem: filesystem::ActorFilesystem,
    handle: tokio::runtime::Handle,
}

/// A named TCP listener; dropping it closes the listener and connections.
pub struct TcpService {
    address: std::net::SocketAddr,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

impl TcpService {
    /// The actual bound address.
    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.address
    }

    /// Waits until the listener stops accepting.
    pub async fn wait(&mut self) -> io::Result<()> {
        (&mut self.task).await.map_err(io::Error::other)?
    }
}

impl Drop for TcpService {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Listener {
    /// Serves the identical trusted actor resolver over an additional TCP socket.
    pub fn serve_tcp(&self, address: std::net::SocketAddr) -> io::Result<TcpService> {
        let listener = std::net::TcpListener::bind(address)?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let _context = self.handle.enter();
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let task = self
            .handle
            .spawn(server::serve_tcp(self.filesystem.clone(), listener));
        Ok(TcpService { address, task })
    }

    /// Returns the socket's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the listener stopped accepting, which it does only on an
    /// accept error.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        let _removed = std::fs::remove_file(&self.path);
    }
}

impl Server {
    /// Binds a Unix socket in a caller-owned private directory.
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
        let filesystem = filesystem::ActorFilesystem {
            tree: Arc::clone(&tree),
            admissions: Arc::new(tokio::sync::Semaphore::new(32)),
            resolver: None,
        };
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let (ready, readiness) = mpsc::sync_channel(1);
        let socket = path.clone();
        let served = filesystem.clone();
        let thread = std::thread::Builder::new().name("ansi-ninep".into()).spawn(move || {
            // Construct and drop the runtime on the serving thread. If spawning fails,
            // the caller may itself be inside an async runtime.
            let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _sent = ready.send(Err(error));
                    return;
                }
            };
            runtime.block_on(async move {
                let serving = server::serve(served, &socket);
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
                    result = startup => { if let Err(error) = result { let _sent = ready.send(Err(error)); return; } }
                }
                let _sent = ready.send(Ok(tokio::runtime::Handle::current()));
                tokio::select! { _result = &mut serving => {}, _result = stopped => {} }
            });
        })?;
        let startup = readiness.recv().map_err(io::Error::other)?;
        let handle = match startup {
            Ok(handle) => handle,
            Err(error) => {
                let _joined = thread.join();
                return Err(error);
            }
        };
        Ok(Self {
            tree,
            filesystem,
            handle,
            stop: Some(stop),
            thread: Some(thread),
            path,
        })
    }

    /// Binds a second socket on which a client attaches straight at an actor
    /// by a name `resolver` maps to one, creating it on the way if the host
    /// so decides. The socket lives as long as the returned [`Listener`].
    ///
    /// # Errors
    ///
    /// Returns an error when the socket cannot be bound.
    pub fn serve_named(&self, path: impl AsRef<Path>, resolver: Resolver) -> io::Result<Listener> {
        let path = path.as_ref().to_path_buf();
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        // Attaching by name is the trusted client's privilege: the owner's.
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let _context = self.handle.enter();
        let listener = tokio::net::UnixListener::from_std(listener)?;
        let filesystem = filesystem::ActorFilesystem {
            resolver: Some(resolver),
            ..self.filesystem.clone()
        };
        let task = self
            .handle
            .spawn(server::serve_listener(filesystem.clone(), listener))
            .abort_handle();
        Ok(Listener {
            path,
            task,
            filesystem,
            handle: self.handle.clone(),
        })
    }

    /// Adds an actor's immutable help, identity, and empty discovery indexes.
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

    /// Gives an actor a second name at the root, so a client holding that
    /// name reaches the actor the way one holding the actor's own name does.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid or taken name, or a missing actor.
    pub fn link_actor(&self, alias: &str, actor: &str) -> io::Result<()> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .link_actor(alias, actor)
    }

    /// Takes a second name away; a client holding it reaches nothing.
    pub fn unlink_actor(&self, alias: &str) {
        if let Ok(mut tree) = self.tree.lock() {
            tree.unlink_actor(alias);
        }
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

    /// Mounts a dynamic entry at `/ACTOR/NAME`, replacing any existing entry
    /// of the same name in the actor's root.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid names or missing actors.
    pub fn mount_replace(&self, actor: &str, name: &str, entry: Entry) -> io::Result<()> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .mount_replace(actor, name, entry)
    }

    /// Removes a top-level entry at `/ACTOR/NAME` when present, returning
    /// whether an entry was removed.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid names or missing actors.
    pub fn unmount(&self, actor: &str, name: &str) -> io::Result<bool> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .unmount(actor, name)
    }

    /// Mounts an entry at the root of the tree for clients attached through
    /// a named socket: what the host offers a trusted client beside the
    /// actors, such as its journal. A mount of the same name is replaced.
    /// Private connections can neither walk to it nor list the root.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid name or one an actor already has.
    pub fn mount_root(&self, name: &str, entry: Entry) -> io::Result<()> {
        self.tree
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .mount_root(name, entry)
    }

    /// Returns the provider's Unix socket path.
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
