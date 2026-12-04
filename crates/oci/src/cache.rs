//! Content-addressed local OCI blob cache and atomic VM rootfs staging.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_temp_suffix() -> String {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{seq}", std::process::id())
}

use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::OciError;
use crate::reference::ImageReference;
use crate::registry::{
    encode_hex, fetch_manifest, parse_sha256_hex, send_authenticated, sha256_digest,
};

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
            let actual_digest = sha256_digest(&bytes);
            if actual_digest != child_digest {
                return Err(OciError::new(format!(
                    "OCI platform manifest digest mismatch: expected {child_digest}, got {actual_digest}"
                )));
            }
            manifest_bytes = bytes;
            manifest_digest = resolved_digest
                .filter(|digest| digest == child_digest)
                .or(Some(actual_digest));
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
            let tmp_dir = staged_root.join(format!(".staging-{digest_hex}-{}", next_temp_suffix()));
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
        let tmp_path = blobs_dir.join(format!(".tmp-{hex}-{}", next_temp_suffix()));
        let mut file = File::create(&tmp_path)
            .map_err(|error| OciError::new(format!("cannot create temp blob file: {error}")))?;
        let mut hasher = Sha256::new();

        while let Some(chunk) = match response.chunk().await {
            Ok(chunk) => chunk,
            Err(error) => {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                return Err(OciError::new(format!(
                    "failed reading OCI blob {digest}: {error}"
                )));
            }
        } {
            hasher.update(&chunk);
            if let Err(error) = file.write_all(&chunk) {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                return Err(OciError::new(format!(
                    "failed writing OCI blob {digest}: {error}"
                )));
            }
        }
        if let Err(error) = file.flush() {
            drop(file);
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
        if let Err(error) = fs::rename(&tmp_path, &target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(OciError::new(format!(
                "cannot commit OCI blob {digest}: {error}"
            )));
        }
        Ok((target, true))
    }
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
        "BASH_ENV",
        "ENV",
        "PROMPT_COMMAND",
        "CDPATH",
        "IFS",
        "GLOBIGNORE",
        "ZDOTDIR",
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
            || key.starts_with("LD_")
            || BLOCKED_KEYS.contains(&key)
        {
            continue;
        }
        out.push(line.to_owned());
    }
    out
}
