//! Relative-path hygiene. Every path in a manifest or changeset is a
//! unix-style relative path. Changesets may be produced by untrusted agents,
//! so validation on ingest is a safety boundary, not pedantry.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};

/// Validate a manifest/changeset relative path: non-empty, relative, no
/// aliases, no reserved state components, no backslashes, and no NUL.
pub fn validate_rel(rel: &str) -> Result<()> {
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return Err(Error::InvalidPath(rel.to_string()));
    }
    for component in rel.split('/') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.starts_with(crate::STATE_DIR)
        {
            return Err(Error::InvalidPath(rel.to_string()));
        }
    }
    let p = Path::new(rel);
    for c in p.components() {
        match c {
            Component::Normal(_) => {}
            _ => return Err(Error::InvalidPath(rel.to_string())),
        }
    }
    Ok(())
}

/// Join a validated relative path onto a root.
pub fn join(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_rel(rel)?;
    Ok(root.join(rel))
}

/// Joins a relative path without following an existing ancestor symlink.
///
/// The final component is not inspected because callers may replace or remove
/// a symlink at that exact path.
///
/// # Errors
///
/// Returns an error when the path is invalid, an ancestor cannot be inspected,
/// or an existing ancestor is not a directory.
pub fn join_confined(root: &Path, rel: &str) -> Result<PathBuf> {
    validate_rel(rel)?;
    let rel_path = Path::new(rel);
    let mut current = root.to_path_buf();
    let Some(parent) = rel_path.parent() else {
        return Ok(root.join(rel_path));
    };
    for component in parent.components() {
        let Component::Normal(component) = component else {
            return Err(Error::InvalidPath(rel.to_string()));
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return Err(Error::UnsafePath(rel.to_string())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(Error::io(&current, error)),
        }
    }
    Ok(root.join(rel_path))
}

/// Compute the unix-style relative string of `path` under `root`.
pub fn rel_of(root: &Path, path: &Path) -> Result<String> {
    let rel = path
        .strip_prefix(root)
        .map_err(|_| Error::InvalidPath(path.display().to_string()))?;
    let s = rel
        .to_str()
        .ok_or_else(|| Error::NonUtf8Path(rel.to_path_buf()))?;
    // Normalize separators for Windows callers; on unix this is a no-op.
    Ok(s.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escapes() {
        for bad in [
            "",
            "..",
            "a/../b",
            "/etc/passwd",
            "a\\b",
            "./a",
            "a//b",
            "a/./b",
            "a/b/",
            ".stagefs",
            "a/.stagefs.tmp/b",
        ] {
            assert!(validate_rel(bad).is_err(), "{bad} should be rejected");
        }
        assert!(validate_rel("a/b/c.txt").is_ok());
    }
}
