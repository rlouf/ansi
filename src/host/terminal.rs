//! Connects a local terminal to an existing VM Bash session.

use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Deserialize, Serialize)]
pub(crate) struct Frame {
    pub(crate) action: String,
    #[serde(default)]
    pub(crate) generation: Option<u64>,
    #[serde(default)]
    pub(crate) session: String,
    #[serde(default)]
    pub(crate) data: Vec<u8>,
    #[serde(default = "rows")]
    pub(crate) rows: u16,
    #[serde(default = "columns")]
    pub(crate) columns: u16,
}
fn rows() -> u16 {
    24
}
fn columns() -> u16 {
    80
}

pub(crate) fn socket_path(database: &Path) -> io::Result<PathBuf> {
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
}
impl Server {
    pub(super) fn start(
        environment: Weak<super::environment::Environment>,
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
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _address)) => {
                        let environment = environment.clone();
                        std::thread::spawn(move || {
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
        })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
        let _removed = std::fs::remove_file(&self.path);
    }
}
fn serve(
    environment: &Weak<super::environment::Environment>,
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
    if frame.action != "attach" {
        return Err(io::Error::other("expected attach request"));
    }
    let environment = environment
        .upgrade()
        .ok_or_else(|| io::Error::other("runtime stopped"))?;
    let (shell, binding) = environment.terminal_binding(&frame.session)?;
    drop(environment);
    shell.attach(&binding, frame, connection)
}
pub(crate) fn receive(connection: &mut impl BufRead) -> io::Result<Frame> {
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
pub(crate) fn send(
    connection: &mut BufReader<UnixStream>,
    value: &serde_json::Value,
) -> io::Result<()> {
    serde_json::to_writer(connection.get_mut(), value)?;
    connection.get_mut().write_all(b"\n")?;
    connection.get_mut().flush()
}
