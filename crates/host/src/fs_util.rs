//! Shared atomic filesystem helpers used across project, auth, and namespace
//! persistence in `ansi-host`.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

/// Atomically writes `bytes` to `path` with Unix `mode` (masked to `0o777`),
/// syncing the temporary sibling file before renaming it into place.
///
/// When `create_parents` is `true`, missing parent directories are created
/// first.
///
/// # Errors
///
/// Returns [`io::Error`] when `path` has no parent directory or when creating,
/// writing, syncing, setting permissions on, or renaming the temporary file
/// fails.
pub(crate) fn atomic_write(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    create_parents: bool,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("path has no parent directory"))?;
    if create_parents {
        fs::create_dir_all(parent)?;
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
    }
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}
