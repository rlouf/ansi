//! Parses Docker and OCI image references into registry, repository, and tag/digest parts.

use crate::OciError;

const DOCKER_HUB_REGISTRY: &str = "registry-1.docker.io";

/// A parsed OCI image reference (`<registry>/<repository>:<tag>` or `@<digest>`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageReference {
    /// Registry host (and optional `:port`), for example `"registry-1.docker.io"` or `"ghcr.io"`.
    pub registry: String,
    /// Repository path, for example `"library/rust"` or `"org/dev"`.
    pub repository: String,
    /// Tag or digest reference, for example `"1.86-slim"` or `"sha256:..."`.
    pub reference: String,
}

impl ImageReference {
    /// Parses a Docker/OCI image reference into its canonical components.
    ///
    /// # Errors
    ///
    /// Returns [`OciError`] if the reference is empty, contains whitespace, or
    /// has an empty repository or tag/digest component.
    pub fn parse(raw: &str) -> Result<Self, OciError> {
        let raw = raw.trim();
        if raw.is_empty() || raw.chars().any(char::is_whitespace) {
            return Err(OciError::new(format!(
                "invalid OCI image reference {raw:?}"
            )));
        }
        let (name_part, reference) = if let Some((name, digest)) = raw.split_once('@') {
            if digest.is_empty() || !digest.contains(':') {
                return Err(OciError::new(format!(
                    "invalid OCI digest in image reference {raw:?}"
                )));
            }
            (name, digest.to_owned())
        } else {
            let last_slash = raw.rfind('/');
            let last_colon = raw.rfind(':');
            match (last_slash, last_colon) {
                (Some(slash), Some(colon)) if colon > slash => {
                    let tag = &raw[colon + 1..];
                    if tag.is_empty() {
                        return Err(OciError::new(format!(
                            "empty tag in OCI image reference {raw:?}"
                        )));
                    }
                    (&raw[..colon], tag.to_owned())
                }
                (None, Some(colon)) => {
                    let tag = &raw[colon + 1..];
                    if tag.is_empty() {
                        return Err(OciError::new(format!(
                            "empty tag in OCI image reference {raw:?}"
                        )));
                    }
                    (&raw[..colon], tag.to_owned())
                }
                _ => (raw, "latest".to_owned()),
            }
        };

        if name_part.is_empty() {
            return Err(OciError::new(format!(
                "missing repository in OCI image reference {raw:?}"
            )));
        }

        let (registry, repository) = match name_part.split_once('/') {
            Some((first, rest)) if is_registry_host(first) => {
                if rest.is_empty() {
                    return Err(OciError::new(format!(
                        "missing repository in OCI image reference {raw:?}"
                    )));
                }
                let registry = if first == "docker.io" || first == "index.docker.io" {
                    DOCKER_HUB_REGISTRY.to_owned()
                } else {
                    first.to_owned()
                };
                let repository = if registry == DOCKER_HUB_REGISTRY && !rest.contains('/') {
                    format!("library/{rest}")
                } else {
                    rest.to_owned()
                };
                (registry, repository)
            }
            Some((org, repo)) => {
                if org.is_empty() || repo.is_empty() {
                    return Err(OciError::new(format!(
                        "invalid repository in OCI image reference {raw:?}"
                    )));
                }
                (DOCKER_HUB_REGISTRY.to_owned(), name_part.to_owned())
            }
            None => (
                DOCKER_HUB_REGISTRY.to_owned(),
                format!("library/{name_part}"),
            ),
        };

        Ok(Self {
            registry,
            repository,
            reference,
        })
    }

    /// Returns `"http"` for loopback registries (`127.0.0.1`, `localhost`, `[::1]`)
    /// and `"https"` for all remote registries.
    #[must_use]
    pub fn scheme(&self) -> &'static str {
        let host = self
            .registry
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']').map(|(h, _)| h))
            .unwrap_or_else(|| self.registry.split(':').next().unwrap_or(&self.registry));
        if host == "localhost" || host == "127.0.0.1" || host == "::1" {
            "http"
        } else {
            "https"
        }
    }

    /// Returns the base registry API URL (`<scheme>://<registry>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("{}://{}", self.scheme(), self.registry)
    }
}

fn is_registry_host(segment: &str) -> bool {
    segment.contains('.') || segment.contains(':') || segment == "localhost"
}
