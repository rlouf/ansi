use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Read, Write};
use std::sync::Arc;

use crate::{Exchange, Limits, Service};

/// Composes the operation capabilities visible to one invocation.
#[derive(Default)]
pub struct Namespace {
    mounts: BTreeMap<String, Arc<dyn Service>>,
}

impl Namespace {
    /// Mounts an operation under an absolute, canonical virtual path.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid paths, duplicate mounts, or nested mounts.
    pub fn mount(&mut self, path: &str, service: Arc<dyn Service>) -> io::Result<()> {
        validate_path(path)?;
        if path == "/" {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for mounted in self.mounts.keys() {
            if mounted == path
                || mounted.starts_with(&format!("{path}/"))
                || path.starts_with(&format!("{mounted}/"))
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "overlapping mount",
                ));
            }
        }
        self.mounts.insert(path.to_owned(), service);
        Ok(())
    }

    /// Lists immediate children of a virtual directory in lexical order.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid paths or absent directories.
    pub fn list(&self, path: &str) -> io::Result<Vec<String>> {
        validate_path(path)?;
        if self.mounts.contains_key(path) {
            return Ok(vec!["help".to_owned(), "rpc".to_owned()]);
        }
        let prefix = if path == "/" {
            "/".to_owned()
        } else {
            format!("{path}/")
        };
        let mut children = BTreeSet::new();
        for mounted in self.mounts.keys() {
            let Some(relative) = mounted.strip_prefix(&prefix) else {
                continue;
            };
            let Some(child) = relative.split('/').next() else {
                continue;
            };
            children.insert(child.to_owned());
        }
        if children.is_empty() && path != "/" {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Vec::from_iter(children))
    }

    /// Opens an operation's `help` or `rpc` file without submitting work.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid paths or files outside mounted operations.
    pub fn open(&self, path: &str, limits: Limits) -> io::Result<File> {
        validate_path(path)?;
        let Some((parent, name)) = path.rsplit_once('/') else {
            return Err(io::ErrorKind::NotFound.into());
        };
        let Some(service) = self.mounts.get(parent) else {
            return Err(io::ErrorKind::NotFound.into());
        };
        if name == "help" {
            return Ok(File::Help(Cursor::new(service.help().as_bytes().to_vec())));
        }
        if name == "rpc" {
            return Ok(File::Rpc(Exchange::new(Arc::clone(service), limits)));
        }
        Err(io::ErrorKind::NotFound.into())
    }
}

/// Represents an open documentation file or private request/reply exchange.
pub enum File {
    /// Reads immutable documentation with its own cursor.
    Help(Cursor<Vec<u8>>),
    /// Exchanges requests with a mounted operation.
    Rpc(Exchange),
}

impl Read for File {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Help(cursor) => cursor.read(output),
            Self::Rpc(exchange) => exchange.read(output),
        }
    }
}

impl Write for File {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        match self {
            Self::Help(_) => Err(io::ErrorKind::PermissionDenied.into()),
            Self::Rpc(exchange) => exchange.write(input),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Help(_) => Ok(()),
            Self::Rpc(exchange) => exchange.flush(),
        }
    }
}

fn validate_path(path: &str) -> io::Result<()> {
    if path == "/" {
        return Ok(());
    }
    if !path.starts_with('/') || path.contains('\0') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for part in path[1..].split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    Ok(())
}
