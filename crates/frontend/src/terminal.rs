//! Resolves the private terminal socket and writes terminal frames.
use std::{
    io::{self, BufReader, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
};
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

/// Writes one JSON-line terminal frame to a socket connection and flushes it.
pub fn send(connection: &mut BufReader<UnixStream>, value: &serde_json::Value) -> io::Result<()> {
    serde_json::to_writer(connection.get_mut(), value)?;
    connection.get_mut().write_all(b"\n")?;
    connection.get_mut().flush()
}
