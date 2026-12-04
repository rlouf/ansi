#![warn(missing_docs)]
//! Pure-Rust OCI Registry v2 image puller and content-addressed layer cache.
//!
//! Fetches standard OCI / Docker images (Docker Hub, GHCR, Quay, local
//! registries) over HTTPS without requiring Docker Desktop, verifies every
//! downloaded layer blob with streaming SHA-256 (`sha2`), and stages a
//! read-only directory (`layers.txt`, `env`, and hard-linked layer blobs) that
//! the Linux VM mounts and unpacks into its read-only `bwrap` rootfs.

mod cache;
mod reference;
mod registry;
#[cfg(test)]
mod tests;

use std::fmt;

pub use cache::{OciCache, PreparedOciImage};
pub use reference::ImageReference;

/// Errors returned while parsing, pulling, or staging an OCI image.
#[derive(Debug)]
pub struct OciError(String);

impl OciError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for OciError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OciError {}
