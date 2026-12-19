//! Reads the policies kept in `agents/`: one for the whole project, and
//! one in each agent's directory. A policy says what an agent may do with
//! the tools it is granted, so it lives with the agent and plugins stay
//! plain connectors.
//!
//! The text is kept in the revision. A session is judged by the policies
//! it started with, and an edit on disk applies only when a new revision
//! is loaded. ansi does not read a policy's language: the runtime's guard
//! does.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::ProjectError;

/// The file that makes a directory carry a policy.
pub const POLICY_FILE: &str = "policy.rbr";
/// The directory beside it that holds the libraries it imports.
const LIBRARIES: &str = "lib";
const MAX_FILES: usize = 128;
const MAX_BYTES: usize = 4 * 1024 * 1024;

/// One policy as it was loaded.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySources {
    /// Where the policy was read from, for messages: `agents/policy.rbr`.
    pub name: String,
    /// The policy's files by their path from its directory: `policy.rbr`,
    /// every other file named `policy.*` beside it, and the files under
    /// `lib/`.
    pub files: BTreeMap<String, String>,
}

/// Loads the policy of `directory`, when it has one. `name` is how the
/// directory is shown, such as `agents` or `agents/liaison`.
pub(super) fn load_policy(
    directory: &Path,
    name: &str,
) -> Result<Option<PolicySources>, ProjectError> {
    if !is_regular_file(&directory.join(POLICY_FILE))? {
        return Ok(None);
    }
    let mut files = BTreeMap::new();
    for entry in entries(directory)? {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if file_name.starts_with("policy.") && is_regular_file(&entry.path())? {
            files.insert(file_name.to_owned(), read(&entry.path())?);
        }
    }
    let libraries = directory.join(LIBRARIES);
    match fs::symlink_metadata(&libraries) {
        Ok(metadata) if metadata.is_dir() => collect(&libraries, LIBRARIES, &mut files)?,
        Ok(_) => return Err(not_plain(&libraries)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(unreadable(&libraries, &error)),
    }
    let bytes: usize = files.values().map(String::len).sum();
    if files.len() > MAX_FILES || bytes > MAX_BYTES {
        return Err(ProjectError::new(format!(
            "the policy in '{}' has more than {MAX_FILES} files or {MAX_BYTES} bytes",
            directory.display()
        )));
    }
    Ok(Some(PolicySources {
        name: format!("{name}/{POLICY_FILE}"),
        files,
    }))
}

/// Adds every file under `directory`, keyed by its path from the policy.
fn collect(
    directory: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, String>,
) -> Result<(), ProjectError> {
    for entry in entries(directory)? {
        let path = entry.path();
        let Some(file_name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(not_plain(&path));
        };
        let key = format!("{prefix}/{file_name}");
        let metadata = fs::symlink_metadata(&path).map_err(|error| unreadable(&path, &error))?;
        if metadata.is_dir() {
            collect(&path, &key, files)?;
        } else if metadata.is_file() {
            files.insert(key, read(&path)?);
        } else {
            return Err(not_plain(&path));
        }
        if files.len() > MAX_FILES {
            return Ok(());
        }
    }
    Ok(())
}

fn entries(directory: &Path) -> Result<Vec<fs::DirEntry>, ProjectError> {
    let mut entries = fs::read_dir(directory)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| unreadable(directory, &error))?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

/// Whether `path` is a regular file. A link is refused: what it points at
/// could be changed from outside the directory the sandbox protects.
fn is_regular_file(path: &Path) -> Result<bool, ProjectError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(not_plain(path)),
        Ok(_) => Ok(false),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(unreadable(path, &error)),
    }
}

fn read(path: &Path) -> Result<String, ProjectError> {
    fs::read_to_string(path).map_err(|error| unreadable(path, &error))
}

fn unreadable(path: &Path, error: &std::io::Error) -> ProjectError {
    ProjectError::new(format!(
        "cannot read policy file '{}': {error}",
        path.display()
    ))
}

fn not_plain(path: &Path) -> ProjectError {
    ProjectError::new(format!(
        "policy file is not a regular file or directory: {}",
        path.display()
    ))
}
