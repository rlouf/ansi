//! Pure-Rust OCI Registry v2 image puller and content-addressed layer cache.
//!
//! Fetches standard OCI / Docker images (Docker Hub, GHCR, Quay, local
//! registries) over HTTPS without requiring Docker Desktop, verifies every
//! downloaded layer blob with streaming FIPS 180-4 SHA-256, and stages a
//! read-only directory (`layers.txt`, `env`, and hard-linked layer blobs) that
//! the Linux VM mounts and unpacks into its read-only `bwrap` rootfs.

use std::fmt;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, WWW_AUTHENTICATE};
use serde_json::{Value, json};

const DOCKER_HUB_REGISTRY: &str = "registry-1.docker.io";
const MANIFEST_ACCEPT: &str = concat!(
    "application/vnd.oci.image.index.v1+json, ",
    "application/vnd.docker.distribution.manifest.list.v2+json, ",
    "application/vnd.oci.image.manifest.v1+json, ",
    "application/vnd.docker.distribution.manifest.v2+json"
);

/// Errors returned while parsing, pulling, or staging an OCI image.
#[derive(Debug)]
pub struct OciError(String);

impl OciError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for OciError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for OciError {}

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

/// Output of [`OciCache::pull`]: the staged read-only directory mounted into the VM.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedOciImage {
    /// Original parsed image reference.
    pub image: ImageReference,
    /// Resolved Linux architecture (`"arm64"` or `"amd64"`).
    pub arch: String,
    /// Verified manifest digest (`"sha256:..."`).
    pub digest: String,
    /// Directory containing `layers.txt`, `env`, `meta.json`, and ordered layer files.
    pub staged_dir: PathBuf,
    /// Number of layers in the image.
    pub layer_count: usize,
    /// Number of layer blobs newly downloaded (0 on full cache hit).
    pub downloaded_layers: usize,
}

/// Content-addressed local cache for OCI image blobs and staged VM rootfs inputs.
#[derive(Clone, Debug)]
pub struct OciCache {
    root: PathBuf,
}

impl OciCache {
    /// Creates an [`OciCache`] rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Returns the OCI Linux architecture string for the current host (`"arm64"` or `"amd64"`).
    #[must_use]
    pub const fn host_linux_arch() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "amd64"
        }
    }

    /// Pulls `reference` for `linux/<arch>` (reusing cached verified blobs) and
    /// prepares a staged read-only directory suitable for `MINIMAL_VM_OCI_DIR`.
    ///
    /// # Errors
    ///
    /// Returns [`OciError`] on network, auth, manifest, digest, or I/O failures.
    pub async fn pull(
        &self,
        reference: &ImageReference,
        arch: &str,
    ) -> Result<PreparedOciImage, OciError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(600))
            .user_agent("ansi-oci/0.1")
            .build()
            .map_err(|error| OciError::new(format!("cannot initialize HTTP client: {error}")))?;

        let blobs_dir = self.root.join("blobs/sha256");
        let staged_root = self.root.join("staged");
        fs::create_dir_all(&blobs_dir)
            .map_err(|error| OciError::new(format!("cannot create OCI blob cache: {error}")))?;
        fs::create_dir_all(&staged_root)
            .map_err(|error| OciError::new(format!("cannot create OCI staged cache: {error}")))?;

        let mut token: Option<String> = None;

        // 1. Fetch top-level manifest (or multi-arch image index).
        let manifest_url = format!(
            "{}/v2/{}/manifests/{}",
            reference.base_url(),
            reference.repository,
            reference.reference
        );
        let (mut manifest_bytes, mut manifest_digest) =
            fetch_manifest(&client, &manifest_url, &mut token).await?;
        let mut manifest: Value = serde_json::from_slice(&manifest_bytes)
            .map_err(|error| OciError::new(format!("invalid OCI manifest JSON: {error}")))?;

        // 2. If this is an OCI Image Index / Docker Manifest List, resolve linux/<arch>.
        if let Some(manifests) = manifest.get("manifests").and_then(Value::as_array) {
            let selected = select_platform_manifest(manifests, arch).ok_or_else(|| {
                OciError::new(format!(
                    "image {}/{}:{} has no linux/{arch} manifest",
                    reference.registry, reference.repository, reference.reference
                ))
            })?;
            let child_digest = selected
                .get("digest")
                .and_then(Value::as_str)
                .ok_or_else(|| OciError::new("platform manifest entry missing digest"))?;
            let child_url = format!(
                "{}/v2/{}/manifests/{}",
                reference.base_url(),
                reference.repository,
                child_digest
            );
            let (bytes, resolved_digest) = fetch_manifest(&client, &child_url, &mut token).await?;
            manifest_bytes = bytes;
            manifest_digest = resolved_digest.or_else(|| Some(child_digest.to_owned()));
            manifest = serde_json::from_slice(&manifest_bytes).map_err(|error| {
                OciError::new(format!("invalid platform OCI manifest JSON: {error}"))
            })?;
        }

        let final_digest = manifest_digest.unwrap_or_else(|| sha256_digest(&manifest_bytes));
        let digest_hex = parse_sha256_hex(&final_digest)?;

        // 3. Fetch image config JSON to inherit safe toolchain ENV (PATH, CARGO_HOME, GOPATH, etc.).
        let config_digest = manifest
            .get("config")
            .and_then(|cfg| cfg.get("digest"))
            .and_then(Value::as_str)
            .ok_or_else(|| OciError::new("OCI manifest missing config.digest"))?;
        let config_path = self
            .ensure_blob(&client, reference, config_digest, &blobs_dir, &mut token)
            .await?
            .0;
        let config_bytes = fs::read(&config_path)
            .map_err(|error| OciError::new(format!("cannot read OCI config blob: {error}")))?;
        let config_json: Value = serde_json::from_slice(&config_bytes)
            .map_err(|error| OciError::new(format!("invalid OCI config JSON: {error}")))?;
        let env_lines = extract_safe_env(&config_json);

        // 4. Download & verify all layer blobs.
        let layers = manifest
            .get("layers")
            .and_then(Value::as_array)
            .ok_or_else(|| OciError::new("OCI manifest missing layers array"))?;
        if layers.is_empty() {
            return Err(OciError::new("OCI manifest has no layers"));
        }

        let mut downloaded_layers = 0usize;
        let mut layer_entries = Vec::with_capacity(layers.len());
        for (index, layer) in layers.iter().enumerate() {
            let digest = layer
                .get("digest")
                .and_then(Value::as_str)
                .ok_or_else(|| OciError::new(format!("OCI layer {index} missing digest")))?;
            let media_type = layer
                .get("mediaType")
                .and_then(Value::as_str)
                .unwrap_or("application/vnd.oci.image.layer.v1.tar+gzip");
            let compression = layer_compression(media_type);
            let (blob_path, newly_downloaded) = self
                .ensure_blob(&client, reference, digest, &blobs_dir, &mut token)
                .await?;
            if newly_downloaded {
                downloaded_layers += 1;
            }
            layer_entries.push((format!("{index:03}.layer"), compression, blob_path));
        }

        // 5. Stage read-only directory atomically (reuse if already staged).
        let staged_dir = staged_root.join(&digest_hex);
        let ready_marker = staged_dir.join("meta.json");
        if !ready_marker.is_file() {
            let tmp_dir = staged_root.join(format!(".staging-{digest_hex}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp_dir);
            fs::create_dir_all(&tmp_dir).map_err(|error| {
                OciError::new(format!("cannot create OCI staging directory: {error}"))
            })?;

            let mut layers_txt = String::new();
            for (filename, compression, blob_path) in &layer_entries {
                let target = tmp_dir.join(filename);
                if fs::hard_link(blob_path, &target).is_err() {
                    fs::copy(blob_path, &target).map_err(|error| {
                        OciError::new(format!("cannot stage OCI layer {filename}: {error}"))
                    })?;
                }
                layers_txt.push_str(filename);
                layers_txt.push(' ');
                layers_txt.push_str(compression);
                layers_txt.push('\n');
            }
            fs::write(tmp_dir.join("layers.txt"), layers_txt)
                .map_err(|error| OciError::new(format!("cannot write layers.txt: {error}")))?;

            let env_content = if env_lines.is_empty() {
                String::new()
            } else {
                format!("{}\n", env_lines.join("\n"))
            };
            fs::write(tmp_dir.join("env"), env_content)
                .map_err(|error| OciError::new(format!("cannot write OCI env file: {error}")))?;

            let meta = serde_json::to_vec_pretty(&json!({
                "registry": reference.registry,
                "repository": reference.repository,
                "reference": reference.reference,
                "arch": arch,
                "digest": final_digest,
                "layers": layer_entries.len(),
            }))
            .map_err(|error| OciError::new(format!("cannot serialize OCI metadata: {error}")))?;
            fs::write(tmp_dir.join("meta.json"), meta)
                .map_err(|error| OciError::new(format!("cannot write meta.json: {error}")))?;

            match fs::rename(&tmp_dir, &staged_dir) {
                Ok(()) => {}
                Err(_already) if ready_marker.is_file() => {
                    let _ = fs::remove_dir_all(&tmp_dir);
                }
                Err(error) => {
                    let _ = fs::remove_dir_all(&tmp_dir);
                    return Err(OciError::new(format!(
                        "cannot finalize OCI staged directory: {error}"
                    )));
                }
            }
        }

        Ok(PreparedOciImage {
            image: reference.clone(),
            arch: arch.to_owned(),
            digest: final_digest,
            staged_dir,
            layer_count: layer_entries.len(),
            downloaded_layers,
        })
    }

    async fn ensure_blob(
        &self,
        client: &reqwest::Client,
        reference: &ImageReference,
        digest: &str,
        blobs_dir: &Path,
        token: &mut Option<String>,
    ) -> Result<(PathBuf, bool), OciError> {
        let hex = parse_sha256_hex(digest)?;
        let target = blobs_dir.join(&hex);
        if target.is_file() {
            return Ok((target, false));
        }

        let url = format!(
            "{}/v2/{}/blobs/{}",
            reference.base_url(),
            reference.repository,
            digest
        );
        let mut response = send_authenticated(client, &url, HeaderMap::new(), token).await?;
        let tmp_path = blobs_dir.join(format!(".tmp-{hex}-{}", std::process::id()));
        let mut file = File::create(&tmp_path)
            .map_err(|error| OciError::new(format!("cannot create temp blob file: {error}")))?;
        let mut hasher = Sha256Hasher::new();

        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| OciError::new(format!("failed reading OCI blob {digest}: {error}")))?
        {
            hasher.update(&chunk);
            if let Err(error) = file.write_all(&chunk) {
                let _ = fs::remove_file(&tmp_path);
                return Err(OciError::new(format!(
                    "failed writing OCI blob {digest}: {error}"
                )));
            }
        }
        if let Err(error) = file.flush() {
            let _ = fs::remove_file(&tmp_path);
            return Err(OciError::new(format!(
                "failed flushing OCI blob {digest}: {error}"
            )));
        }
        drop(file);

        let actual_hex = encode_hex(&hasher.finalize());
        if actual_hex != hex {
            let _ = fs::remove_file(&tmp_path);
            return Err(OciError::new(format!(
                "OCI blob digest mismatch for {digest}: got sha256:{actual_hex}"
            )));
        }
        fs::rename(&tmp_path, &target)
            .map_err(|error| OciError::new(format!("cannot commit OCI blob {digest}: {error}")))?;
        Ok((target, true))
    }
}

async fn fetch_manifest(
    client: &reqwest::Client,
    url: &str,
    token: &mut Option<String>,
) -> Result<(Vec<u8>, Option<String>), OciError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(MANIFEST_ACCEPT));
    let response = send_authenticated(client, url, headers, token).await?;
    let digest = response
        .headers()
        .get("docker-content-digest")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .bytes()
        .await
        .map_err(|error| OciError::new(format!("failed reading OCI manifest: {error}")))?;
    Ok((bytes.to_vec(), digest))
}

async fn send_authenticated(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
    token: &mut Option<String>,
) -> Result<reqwest::Response, OciError> {
    let mut req = client.get(url).headers(headers.clone());
    if let Some(bearer) = token.as_deref() {
        req = req.header(AUTHORIZATION, format!("Bearer {bearer}"));
    }
    let response = req
        .send()
        .await
        .map_err(|error| OciError::new(format!("OCI registry request failed ({url}): {error}")))?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        && let Some(challenge) = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
    {
        let fresh_token = fetch_bearer_token(client, challenge).await?;
        *token = Some(fresh_token.clone());
        let retry = client
            .get(url)
            .headers(headers)
            .header(AUTHORIZATION, format!("Bearer {fresh_token}"))
            .send()
            .await
            .map_err(|error| {
                OciError::new(format!("authenticated OCI request failed ({url}): {error}"))
            })?;
        if !retry.status().is_success() {
            return Err(OciError::new(format!(
                "OCI registry returned {} for {url}",
                retry.status()
            )));
        }
        return Ok(retry);
    }

    if !response.status().is_success() {
        return Err(OciError::new(format!(
            "OCI registry returned {} for {url}",
            response.status()
        )));
    }
    Ok(response)
}

async fn fetch_bearer_token(client: &reqwest::Client, header: &str) -> Result<String, OciError> {
    let params = parse_www_authenticate(header).ok_or_else(|| {
        OciError::new(format!(
            "unsupported OCI WWW-Authenticate challenge: {header:?}"
        ))
    })?;
    let mut token_url = params.realm.clone();
    let mut sep = if token_url.contains('?') { '&' } else { '?' };
    if let Some(service) = params.service.as_deref() {
        token_url.push(sep);
        token_url.push_str("service=");
        token_url.push_str(&percent_encode(service));
        sep = '&';
    }
    if let Some(scope) = params.scope.as_deref() {
        token_url.push(sep);
        token_url.push_str("scope=");
        token_url.push_str(&percent_encode(scope));
    }
    let response = client
        .get(&token_url)
        .send()
        .await
        .map_err(|error| OciError::new(format!("OCI token request failed: {error}")))?;
    if !response.status().is_success() {
        return Err(OciError::new(format!(
            "OCI token server returned {}",
            response.status()
        )));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|error| OciError::new(format!("invalid OCI token response JSON: {error}")))?;
    body.get("token")
        .or_else(|| body.get("access_token"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| OciError::new("OCI token response missing 'token' field"))
}

#[derive(Debug, Eq, PartialEq)]
struct BearerChallenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

fn parse_www_authenticate(header: &str) -> Option<BearerChallenge> {
    let rest = header
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| header.trim().strip_prefix("bearer "))?;
    let mut realm = None;
    let mut service = None;
    let mut scope = None;
    let mut cursor = rest.trim();
    while !cursor.is_empty() {
        let (key, after_eq) = cursor.split_once('=')?;
        let key = key.trim().trim_start_matches(',').trim();
        let after_eq = after_eq.trim_start();
        let (value, next) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let end = quoted.find('"')?;
            (&quoted[..end], &quoted[end + 1..])
        } else if let Some((val, tail)) = after_eq.split_once(',') {
            (val.trim(), tail)
        } else {
            (after_eq.trim(), "")
        };
        match key {
            "realm" => realm = Some(value.to_owned()),
            "service" => service = Some(value.to_owned()),
            "scope" => scope = Some(value.to_owned()),
            _ => {}
        }
        cursor = next.trim_start().trim_start_matches(',').trim_start();
    }
    Some(BearerChallenge {
        realm: realm?,
        service,
        scope,
    })
}

fn select_platform_manifest<'a>(manifests: &'a [Value], target_arch: &str) -> Option<&'a Value> {
    manifests.iter().find(|entry| {
        let Some(platform) = entry.get("platform") else {
            return false;
        };
        let os = platform.get("os").and_then(Value::as_str);
        let arch = platform.get("architecture").and_then(Value::as_str);
        // Skip attestation manifests ("unknown"/"unknown").
        os == Some("linux") && arch == Some(target_arch)
    })
}

fn layer_compression(media_type: &str) -> &'static str {
    if media_type.contains("zstd") {
        "zstd"
    } else if media_type.contains("gzip") || media_type.ends_with(".gzip") {
        "gzip"
    } else {
        "tar"
    }
}

fn extract_safe_env(config_json: &Value) -> Vec<String> {
    const BLOCKED_KEYS: &[&str] = &[
        "HOME",
        "TMPDIR",
        "USER",
        "LOGNAME",
        "SHELL",
        "HISTFILE",
        "TERM",
        "CARGO_TARGET_DIR",
        "GOCACHE",
        "GOMODCACHE",
        "PIP_CACHE_DIR",
        "UV_CACHE_DIR",
        "NPM_CONFIG_CACHE",
        "PYTHONPYCACHEPREFIX",
    ];
    let mut out = Vec::new();
    let Some(entries) = config_json
        .get("config")
        .and_then(|cfg| cfg.get("Env"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for entry in entries {
        let Some(line) = entry.as_str() else {
            continue;
        };
        if line.contains('\n') || line.contains('\r') || line.contains('\0') {
            continue;
        }
        let Some((key, _value)) = line.split_once('=') else {
            continue;
        };
        if key.is_empty()
            || !key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            || BLOCKED_KEYS.contains(&key)
        {
            continue;
        }
        out.push(line.to_owned());
    }
    out
}

fn parse_sha256_hex(digest: &str) -> Result<String, OciError> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return Err(OciError::new(format!(
            "unsupported OCI digest algorithm (expected sha256): {digest:?}"
        )));
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(OciError::new(format!(
            "invalid sha256 OCI digest: {digest:?}"
        )));
    }
    Ok(hex.to_ascii_lowercase())
}

fn sha256_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(bytes);
    format!("sha256:{}", encode_hex(&hasher.finalize()))
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher (O(1) memory for large OCI blobs).
struct Sha256Hasher {
    state: [u32; 8],
    buffer: [u8; 64],
    buffered: usize,
    total_bytes: u64,
}

impl Sha256Hasher {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            buffered: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buffered > 0 {
            let need = 64 - self.buffered;
            let take = need.min(data.len());
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffered = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buffer[self.buffered] = 0x80;
        self.buffered += 1;
        if self.buffered > 56 {
            self.buffer[self.buffered..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffered = 0;
        }
        self.buffer[self.buffered..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let offset = i * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (i, &word) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_standard_docker_and_oci_image_references() {
        assert_eq!(
            ImageReference::parse("rust:1.86-slim").unwrap(),
            ImageReference {
                registry: "registry-1.docker.io".into(),
                repository: "library/rust".into(),
                reference: "1.86-slim".into(),
            }
        );
        assert_eq!(
            ImageReference::parse("python").unwrap(),
            ImageReference {
                registry: "registry-1.docker.io".into(),
                repository: "library/python".into(),
                reference: "latest".into(),
            }
        );
        assert_eq!(
            ImageReference::parse("ghcr.io/org/dev:v2").unwrap(),
            ImageReference {
                registry: "ghcr.io".into(),
                repository: "org/dev".into(),
                reference: "v2".into(),
            }
        );
        assert_eq!(
            ImageReference::parse("localhost:5000/team/app:dev")
                .unwrap()
                .scheme(),
            "http"
        );
        assert_eq!(
            ImageReference::parse("ghcr.io/org/dev:v2")
                .unwrap()
                .scheme(),
            "https"
        );
        assert!(ImageReference::parse("").is_err());
        assert!(ImageReference::parse("rust:").is_err());
        assert!(ImageReference::parse("rust@bad").is_err());
    }

    #[test]
    fn parses_bearer_www_authenticate_header() {
        let parsed = parse_www_authenticate(
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/rust:pull""#,
        )
        .unwrap();
        assert_eq!(parsed.realm, "https://auth.docker.io/token");
        assert_eq!(parsed.service.as_deref(), Some("registry.docker.io"));
        assert_eq!(
            parsed.scope.as_deref(),
            Some("repository:library/rust:pull")
        );
    }

    #[test]
    fn streaming_sha256_matches_nist_test_vector() {
        let mut h = Sha256Hasher::new();
        h.update(b"a");
        h.update(b"bc");
        assert_eq!(
            encode_hex(&h.finalize()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[tokio::test]
    async fn pulls_multi_arch_oci_image_verifies_sha256_and_caches_layers() {
        let layer_bytes = b"fake-gzip-layer-payload-for-test".to_vec();
        let layer_digest = sha256_digest(&layer_bytes);
        let config_bytes = serde_json::to_vec(&json!({
            "config": {
                "Env": [
                    "PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin",
                    "CARGO_HOME=/usr/local/cargo",
                    "HOME=/root",
                    "CARGO_TARGET_DIR=/bad"
                ]
            }
        }))
        .unwrap();
        let config_digest = sha256_digest(&config_bytes);
        let arm64_manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "digest": config_digest },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                "digest": layer_digest
            }]
        }))
        .unwrap();
        let arm64_digest = sha256_digest(&arm64_manifest);
        let index_bytes = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {
                    "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                    "platform": { "os": "linux", "architecture": "amd64" }
                },
                {
                    "digest": arm64_digest,
                    "platform": { "os": "linux", "architecture": "arm64" }
                }
            ]
        }))
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let server_layer = layer_bytes.clone();
        let server_config = config_bytes.clone();
        let server_arm64 = arm64_manifest.clone();
        let server_index = index_bytes.clone();
        let server_arm64_digest = arm64_digest.clone();
        let server_config_digest = config_digest.clone();
        let server_layer_digest = layer_digest.clone();

        let server = tokio::spawn(async move {
            for _ in 0..20 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("");
                let has_auth = req
                    .to_ascii_lowercase()
                    .contains("authorization: bearer test-token");

                let (status, extra_headers, body): (&str, String, Vec<u8>) = if path
                    .starts_with("/token")
                {
                    (
                        "200 OK",
                        "Content-Type: application/json\r\n".to_owned(),
                        br#"{"token":"test-token"}"#.to_vec(),
                    )
                } else if !has_auth {
                    (
                        "401 Unauthorized",
                        format!(
                            "WWW-Authenticate: Bearer realm=\"{base_url}/token\",service=\"test\"\r\n"
                        ),
                        Vec::new(),
                    )
                } else if path == "/v2/team/rust/manifests/1.86" {
                    ("200 OK", String::new(), server_index.clone())
                } else if path == format!("/v2/team/rust/manifests/{server_arm64_digest}") {
                    (
                        "200 OK",
                        format!("Docker-Content-Digest: {server_arm64_digest}\r\n"),
                        server_arm64.clone(),
                    )
                } else if path == format!("/v2/team/rust/blobs/{server_config_digest}") {
                    ("200 OK", String::new(), server_config.clone())
                } else if path == format!("/v2/team/rust/blobs/{server_layer_digest}") {
                    ("200 OK", String::new(), server_layer.clone())
                } else {
                    ("404 Not Found", String::new(), Vec::new())
                };

                let head = format!(
                    "HTTP/1.1 {status}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let cache_dir = tempfile::tempdir().unwrap();
        let cache = OciCache::new(cache_dir.path());
        let image = ImageReference::parse(&format!("{addr}/team/rust:1.86")).unwrap();

        let first = cache.pull(&image, "arm64").await.unwrap();
        assert_eq!(first.digest, arm64_digest);
        assert_eq!(first.layer_count, 1);
        assert_eq!(first.downloaded_layers, 1);
        assert_eq!(
            fs::read_to_string(first.staged_dir.join("layers.txt")).unwrap(),
            "000.layer gzip\n"
        );
        let env_text = fs::read_to_string(first.staged_dir.join("env")).unwrap();
        assert!(
            env_text.contains("CARGO_HOME=/usr/local/cargo"),
            "{env_text}"
        );
        assert!(env_text.contains("PATH=/usr/local/cargo/bin"), "{env_text}");
        assert!(!env_text.contains("HOME=/root"), "{env_text}");
        assert!(!env_text.contains("CARGO_TARGET_DIR"), "{env_text}");

        // Second pull hits the verified blob & staged cache with 0 downloaded layers.
        let second = cache.pull(&image, "arm64").await.unwrap();
        assert_eq!(second.downloaded_layers, 0);
        assert_eq!(second.staged_dir, first.staged_dir);

        server.abort();
    }
}
