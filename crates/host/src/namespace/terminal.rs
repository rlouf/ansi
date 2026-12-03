//! Connects a local terminal to an existing VM Bash session.

use crate::shell_backend::terminal::{Action, Connection, Input, Reply, Request};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

/// Wire frame exchanged between a local terminal client and the host's
/// terminal forwarding socket.
#[derive(Deserialize, Serialize)]
pub struct Frame {
    /// Terminal lifecycle or I/O action requested by the client.
    pub action: Action,
    /// Optional ownership generation fence echoed on attach/input/detach.
    #[serde(default)]
    pub generation: Option<u64>,
    /// Target session identifier.
    #[serde(default)]
    pub session: String,
    /// Raw terminal byte payload for input/output frames.
    #[serde(default)]
    pub data: Vec<u8>,
    /// Terminal viewport height in rows.
    #[serde(default = "rows")]
    pub rows: u16,
    /// Terminal viewport width in columns.
    #[serde(default = "columns")]
    pub columns: u16,
    /// Optional host workspace directory for launching a direct PTY session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Optional direct command argv to launch in the VM PTY instead of
    /// attaching to an already-open persistent Bash session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Optional extra environment variables injected into a direct PTY session.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}
fn rows() -> u16 {
    24
}
fn columns() -> u16 {
    80
}

/// Returns the private per-database Unix socket path used for terminal attachment.
pub fn socket_path(database: &Path) -> io::Result<PathBuf> {
    let database = match database.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let absolute = std::path::absolute(database)?;
            let parent = absolute
                .parent()
                .ok_or_else(|| io::Error::other("journal has no parent"))?;
            parent.canonicalize()?.join(
                absolute
                    .file_name()
                    .ok_or_else(|| io::Error::other("journal has no filename"))?,
            )
        }
        Err(error) => return Err(error),
    };
    let directory = PathBuf::from(format!("/tmp/ansi-terminal-{}", nix::unistd::geteuid()));
    match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = std::fs::symlink_metadata(&directory)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "terminal socket directory is not private",
        ));
    }
    use std::os::unix::ffi::OsStrExt;
    Ok(directory.join(format!(
        "{}.sock",
        &blake3::hash(database.as_os_str().as_bytes()).to_hex()[..32]
    )))
}

pub(crate) struct Server {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    path: PathBuf,
    connections: Arc<Mutex<Vec<Weak<UnixStream>>>>,
}
impl Server {
    pub(crate) fn start(
        environment: Weak<crate::environment::Environment>,
        database: &Path,
    ) -> io::Result<Self> {
        let path = socket_path(database)?;
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "terminal server is already running",
                ));
            }
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let connections: Arc<Mutex<Vec<Weak<UnixStream>>>> = Arc::default();
        let connected = Arc::clone(&connections);
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _address)) => {
                        let shutdown = match stream.try_clone() {
                            Ok(stream) => Arc::new(stream),
                            Err(_error) => continue,
                        };
                        if let Ok(mut connections) = connected.lock() {
                            connections.retain(|connection| connection.strong_count() > 0);
                            connections.push(Arc::downgrade(&shutdown));
                        }
                        let environment = environment.clone();
                        std::thread::spawn(move || {
                            let _shutdown = shutdown;
                            let mut connection = BufReader::new(stream);
                            if let Err(error) = serve(&environment, &mut connection) {
                                let _sent = send(
                                    &mut connection,
                                    &serde_json::json!({"error":error.to_string()}),
                                );
                            }
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20))
                    }
                    Err(_error) => break,
                }
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
            path,
            connections,
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
        if let Ok(connections) = self.connections.lock() {
            for connection in connections.iter() {
                if let Some(connection) = connection.upgrade() {
                    let _closed = connection.shutdown(std::net::Shutdown::Both);
                }
            }
        }
        let _removed = std::fs::remove_file(&self.path);
    }
}
fn serve(
    environment: &Weak<crate::environment::Environment>,
    connection: &mut BufReader<UnixStream>,
) -> io::Result<()> {
    connection.get_mut().set_nonblocking(false)?;
    connection
        .get_mut()
        .set_read_timeout(Some(Duration::from_secs(10)))?;
    connection
        .get_mut()
        .set_write_timeout(Some(Duration::from_secs(5)))?;
    let frame = receive(connection)?;
    if frame.action != Action::Attach {
        return Err(io::Error::other("expected attach request"));
    }
    let environment = environment
        .upgrade()
        .ok_or_else(|| io::Error::other("runtime stopped"))?;
    let input = frame.input()?;
    if !frame.command.is_empty() {
        let workspace_str = frame
            .workspace
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| io::Error::other("direct PTY launch requires a workspace path"))?;
        let workspace = Path::new(workspace_str);
        environment.prepare_direct_session(&frame.session, workspace)?;
        let binding = environment.open_pty(
            &frame.session,
            workspace,
            crate::shell_backend::PtyLaunch {
                command: frame.command.clone(),
                env: frame.env.clone(),
            },
        )?;
        let (shell, _) = environment.terminal_binding(&frame.session)?;
        let result = shell.attach(&binding, input, &mut SocketConnection(connection));
        let _closed = environment.close_pty(&frame.session);
        return result;
    }
    let (shell, binding) = environment.terminal_binding(&frame.session)?;
    shell.attach(&binding, input, &mut SocketConnection(connection))
}
/// Reads one JSON-line terminal frame from a socket connection.
pub fn receive(connection: &mut impl BufRead) -> io::Result<Frame> {
    let mut line = String::new();
    let count = std::io::Read::take(connection, 65537).read_line(&mut line)?;
    if count == 0 || count > 65536 || !line.ends_with('\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "terminal connection closed or invalid frame",
        ));
    }
    serde_json::from_str(&line).map_err(io::Error::other)
}
/// Writes one JSON-line terminal frame to a socket connection and flushes it.
pub fn send(connection: &mut BufReader<UnixStream>, value: &serde_json::Value) -> io::Result<()> {
    serde_json::to_writer(connection.get_mut(), value)?;
    connection.get_mut().write_all(b"\n")?;
    connection.get_mut().flush()
}

impl Frame {
    fn input(&self) -> io::Result<Input> {
        if self.data.len() > 8192 {
            return Err(io::Error::other("invalid terminal input"));
        }
        Ok(Input {
            data: self.data.clone(),
            rows: self.rows,
            columns: self.columns,
        })
    }

    fn request(&self) -> io::Result<Request> {
        let action = match self.action {
            Action::Poll | Action::Detach => self.action,
            Action::Attach => {
                return Err(io::Error::other(
                    "attach opens a connection; it is not a request",
                ));
            }
        };
        let generation = self
            .generation
            .ok_or_else(|| io::Error::other("missing shell ownership generation"))?;
        Ok(Request {
            action,
            generation,
            input: self.input()?,
        })
    }
}

struct SocketConnection<'a>(&'a mut BufReader<UnixStream>);

impl Connection for SocketConnection<'_> {
    fn check_connected(&mut self) -> io::Result<()> {
        use std::os::fd::AsFd;
        let mut descriptors = [nix::poll::PollFd::new(
            self.0.get_ref().as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        nix::poll::poll(&mut descriptors, 0_u16).map_err(io::Error::from)?;
        if descriptors[0].revents().is_some_and(|flags| {
            flags.intersects(nix::poll::PollFlags::POLLHUP | nix::poll::PollFlags::POLLERR)
        }) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }

    fn receive(&mut self) -> io::Result<Request> {
        receive(self.0)?.request()
    }

    fn send(&mut self, reply: Reply) -> io::Result<()> {
        let value = match reply {
            Reply::Attached {
                data,
                generation,
                frontend,
            } => {
                serde_json::json!({"data":data,"generation":generation,"frontend":frontend,"attached":true})
            }
            Reply::Progress { data, detaching } => {
                serde_json::json!({"data":data,"detaching":detaching})
            }
            Reply::Detached { data } => serde_json::json!({"data":data,"detached":true}),
        };
        send(self.0, &value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_shutdown_disconnects_clients_waiting_for_input() {
        use std::io::Read;
        let directory = tempfile::tempdir().unwrap();
        let server = Server::start(Weak::new(), &directory.path().join("journal")).unwrap();
        let mut client = UnixStream::connect(&server.path).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while server.connections.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(server);
        let mut byte = [0];
        assert_eq!(client.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn malformed_commands_are_rejected_before_shell_dispatch() {
        for value in [
            serde_json::json!({"action":"poll"}),
            serde_json::json!({"action":"attach","generation":1}),
            serde_json::json!({"action":"unknown","generation":1}),
            serde_json::json!({"action":"poll","generation":1,"data":vec![0;8193]}),
        ] {
            let frame = serde_json::from_value::<Frame>(value);
            assert!(frame.is_err() || frame.unwrap().request().is_err());
        }
    }

    #[test]
    fn typed_replies_preserve_the_existing_wire_protocol() {
        let (server, client) = UnixStream::pair().unwrap();
        let mut server = BufReader::new(server);
        let mut client = BufReader::new(client);
        SocketConnection(&mut server)
            .send(Reply::Attached {
                data: vec![65],
                generation: 4,
                frontend: "one".into(),
            })
            .unwrap();
        let mut line = String::new();
        client.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            serde_json::json!({"attached":true,"generation":4,"frontend":"one","data":[65]})
        );
    }

    #[test]
    fn frame_supports_direct_pty_launch_fields_and_legacy_attach() {
        let legacy: Frame = serde_json::from_value(serde_json::json!({
            "action": "attach",
            "session": "sess-1",
            "rows": 30,
            "columns": 120
        }))
        .unwrap();
        assert_eq!(legacy.session, "sess-1");
        assert!(legacy.workspace.is_none());
        assert!(legacy.command.is_empty());
        assert!(legacy.env.is_empty());

        let direct: Frame = serde_json::from_value(serde_json::json!({
            "action": "attach",
            "session": "run-1",
            "workspace": "/tmp/ws",
            "command": ["claude", "--dangerously-skip-permissions"],
            "env": {
                "ANTHROPIC_BASE_URL": "{llm_proxy}/anthropic"
            }
        }))
        .unwrap();
        assert_eq!(direct.workspace.as_deref(), Some("/tmp/ws"));
        assert_eq!(
            direct.command,
            vec!["claude", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            direct.env.get("ANTHROPIC_BASE_URL").map(String::as_str),
            Some("{llm_proxy}/anthropic")
        );
    }
}
