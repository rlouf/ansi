//! Loads workspace-level configuration sections from `ansi.toml`: optional
//! `[http]` ingress/SSE bridge, `[ninep]` remote namespace, `[vm]` image and
//! `[sandbox]` settings.
//!
//! Model profiles (`[[models]]` and `[models.headers]`) remain owned by
//! `model.rs`; each parser ignores sections belonging to the other so one
//! `ansi.toml` stays clean and self-contained.

use std::fs;
use std::net::SocketAddr;
use std::path::Path;

use super::toml::{
    TableHeader, parse_string, parse_string_array, parse_table_header, parse_u64, parse_usize,
    split_key_value, strip_comment,
};

const PROJECT_CONFIG_FILE: &str = "ansi.toml";

/// Default maximum HTTP request body size (`2 MiB`).
pub const DEFAULT_HTTP_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Default per-request HTTP timeout (`15s`).
pub const DEFAULT_HTTP_REQUEST_TIMEOUT_MS: u64 = 15_000;

/// Optional `[http]` bridge settings in `ansi.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpConfig {
    /// Socket address to bind (for example `"127.0.0.1:8787"`).
    pub bind: String,
    /// Optional environment variable holding the bearer token for `/events/*`
    /// and `/consumers/*` routes.
    pub token_env: Option<String>,
    /// Maximum allowed HTTP request body size in bytes.
    pub max_body_bytes: usize,
    /// Per-request read/proxy timeout in milliseconds.
    pub request_timeout_ms: u64,
}

impl HttpConfig {
    /// Creates an [`HttpConfig`] with default body limit and timeout.
    pub fn new(bind: impl Into<String>) -> Self {
        Self {
            bind: bind.into(),
            token_env: None,
            max_body_bytes: DEFAULT_HTTP_MAX_BODY_BYTES,
            request_timeout_ms: DEFAULT_HTTP_REQUEST_TIMEOUT_MS,
        }
    }
}

/// Default OCI base image used when `[vm]` declares `packages` or `setup`
/// without naming an explicit `image`.
pub const DEFAULT_OCI_IMAGE: &str = "debian:trixie-slim";

/// Optional `[vm]` settings in `ansi.toml` controlling the Plan 9 VM's
/// OCI rootfs preset and compute sizing.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VmConfig {
    /// Optional OCI image reference (for example `"rust:1.86-slim"` or
    /// `"ghcr.io/org/dev:latest"`) unpacked read-only as the VM sandbox rootfs.
    pub image: Option<String>,
    /// Optional OS packages (installed via `apt-get` or `apk`) baked once into
    /// the cached read-only ext4 rootfs.
    pub packages: Vec<String>,
    /// Optional external agent harnesses (`"claude"`, `"codex"`) baked once
    /// into the cached read-only ext4 rootfs.
    pub runners: Vec<String>,
    /// Optional shell setup command run once inside the rootfs chroot when
    /// building the cached read-only ext4 disk.
    pub setup: Option<String>,
    /// Optional vCPU count override (`1..=64`, default `4`).
    pub cpus: Option<u32>,
    /// Optional memory override in MiB (`256..=65536`, default `4096`).
    pub memory_mib: Option<u32>,
}

impl VmConfig {
    /// Reports whether this config requests an OCI rootfs (either explicitly
    /// via `image` or implicitly via `packages`, `runners`, or `setup`).
    #[must_use]
    pub fn uses_oci(&self) -> bool {
        self.image.is_some()
            || !self.packages.is_empty()
            || !self.runners.is_empty()
            || self.setup.is_some()
    }
}

/// The workspace paths a session cannot write unless `ansi.toml` says
/// otherwise: what the runtime loads as the organization. A trailing `/`
/// marks a directory, which matters when the path is missing and the
/// sandbox creates it empty.
pub const DEFAULT_READ_ONLY_PATHS: [&str; 5] =
    ["agents/", "skills/", "events/", "plugins/", "ansi.toml"];

/// The definition directories, which a `read_only` entry names as
/// directories even without the trailing `/`.
const DEFINITION_DIRECTORIES: [&str; 4] = ["agents", "skills", "events", "plugins"];

/// `[sandbox]` settings in `ansi.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxConfig {
    /// Workspace-relative paths mounted read-only in every session's shell.
    /// An empty list leaves the whole workspace writable.
    pub read_only: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            read_only: DEFAULT_READ_ONLY_PATHS.map(str::to_owned).to_vec(),
        }
    }
}

/// Workspace-level runtime configuration read from `<project_root>/ansi.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectConfig {
    /// Optional HTTP/SSE and plugin webhook listener settings.
    pub http: Option<HttpConfig>,
    /// Optional trusted 9P TCP bind address (no authentication or TLS).
    pub ninep_bind: Option<SocketAddr>,
    /// Optional VM image preset and compute settings.
    pub vm: Option<VmConfig>,
    /// What a session's shell may not write.
    pub sandbox: SandboxConfig,
    /// How long a new release stays on trial before it becomes permanent.
    /// Unset means the default period. Zero means no trial.
    pub trial_period: Option<std::time::Duration>,
}

impl ProjectConfig {
    /// Loads `<project_root>/ansi.toml` when present, returning defaults when
    /// the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error if the file cannot be read or contains
    /// malformed workspace configuration entries.
    pub fn load(project_root: &Path) -> Result<Self, String> {
        let path = project_root.join(PROJECT_CONFIG_FILE);
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(format!("cannot read '{}': {error}", path.display()));
            }
        };
        parse_project_config(&source).map_err(|error| format!("{}: {error}", path.display()))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Section {
    Other,
    Http,
    Ninep,
    Vm,
    Sandbox,
    Runtime,
}

#[derive(Default)]
struct RawHttp {
    bind: Option<String>,
    token_env: Option<String>,
    max_body_bytes: Option<usize>,
    request_timeout_ms: Option<u64>,
}

pub(crate) fn parse_project_config(source: &str) -> Result<ProjectConfig, String> {
    let mut http: Option<RawHttp> = None;
    let mut ninep_bind = None;
    let mut ninep_present = false;
    let mut vm: Option<VmConfig> = None;
    let mut read_only: Option<Vec<String>> = None;
    let mut trial_period = None;
    let mut section = Section::Other;

    for (index, source_line) in source.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(source_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(next_section) = parse_section_header(line, line_number)? {
            if next_section == Section::Http && http.is_none() {
                http = Some(RawHttp::default());
            }
            if next_section == Section::Ninep {
                ninep_present = true;
            }
            if next_section == Section::Vm && vm.is_none() {
                vm = Some(VmConfig::default());
            }
            section = next_section;
            continue;
        }

        match section {
            Section::Other => continue,
            Section::Runtime => {
                let (key, raw_value) = split_key_value(line, line_number, "[runtime]")?;
                if key != "trial_seconds" {
                    return Err(format!(
                        "line {line_number}: unknown key {key:?} in [runtime]"
                    ));
                }
                if trial_period.is_some() {
                    return Err(format!(
                        "line {line_number}: duplicate runtime.trial_seconds"
                    ));
                }
                let seconds = parse_u64(raw_value, line_number, "runtime.trial_seconds")?;
                if seconds > 86_400 {
                    return Err(format!(
                        "line {line_number}: runtime.trial_seconds must be between 0 and 86400"
                    ));
                }
                trial_period = Some(std::time::Duration::from_secs(seconds));
                continue;
            }
            Section::Sandbox => {
                let (key, raw_value) = split_key_value(line, line_number, "[sandbox]")?;
                if key != "read_only" {
                    return Err(format!(
                        "line {line_number}: unknown key {key:?} in [sandbox]"
                    ));
                }
                if read_only.is_some() {
                    return Err(format!("line {line_number}: duplicate sandbox.read_only"));
                }
                let mut paths = parse_string_array(raw_value, line_number, "sandbox.read_only")?;
                for path in &mut paths {
                    validate_read_only_path(path)
                        .map_err(|error| format!("line {line_number}: {error}"))?;
                    if DEFINITION_DIRECTORIES.contains(&path.as_str()) {
                        path.push('/');
                    }
                }
                read_only = Some(paths);
                continue;
            }
            Section::Ninep => {
                let (key, raw_value) = split_key_value(line, line_number, "[ninep]")?;
                if key != "bind" {
                    return Err(format!(
                        "line {line_number}: unknown key {key:?} in [ninep]"
                    ));
                }
                if ninep_bind.is_some() {
                    return Err(format!("line {line_number}: duplicate ninep.bind"));
                }
                let value = parse_string(raw_value, line_number)?;
                ninep_bind =
                    Some(value.parse::<SocketAddr>().map_err(|error| {
                        format!("line {line_number}: invalid ninep.bind: {error}")
                    })?);
                continue;
            }
            Section::Vm => {
                let Some(cfg) = vm.as_mut() else {
                    continue;
                };
                let (key, raw_value) = split_key_value(line, line_number, "[vm]")?;
                match key {
                    "image" => {
                        let value = parse_string(raw_value, line_number)?;
                        if value.trim().is_empty() {
                            return Err(format!("line {line_number}: vm.image must be non-empty"));
                        }
                        cfg.image = Some(value);
                    }
                    "packages" => {
                        let packages = parse_string_array(raw_value, line_number, "vm.packages")?;
                        for pkg in &packages {
                            if !is_valid_package_name(pkg) {
                                return Err(format!(
                                    "line {line_number}: invalid package name {pkg:?} in vm.packages"
                                ));
                            }
                        }
                        cfg.packages = packages;
                    }
                    "runners" => {
                        let runners = parse_string_array(raw_value, line_number, "vm.runners")?;
                        let mut deduped = Vec::with_capacity(runners.len());
                        for runner in runners {
                            if !matches!(runner.as_str(), "claude" | "codex") {
                                return Err(format!(
                                    "line {line_number}: unsupported runner {runner:?} in vm.runners; expected \"claude\" or \"codex\""
                                ));
                            }
                            if !deduped.contains(&runner) {
                                deduped.push(runner);
                            }
                        }
                        cfg.runners = deduped;
                    }
                    "setup" => {
                        let value = parse_string(raw_value, line_number)?;
                        if value.trim().is_empty() {
                            return Err(format!("line {line_number}: vm.setup must be non-empty"));
                        }
                        cfg.setup = Some(value);
                    }
                    "cpus" => {
                        let parsed = parse_u64(raw_value, line_number, "vm.cpus")?;
                        let Ok(cpus) = u32::try_from(parsed) else {
                            return Err(format!(
                                "line {line_number}: vm.cpus must be between 1 and 64"
                            ));
                        };
                        if !(1..=64).contains(&cpus) {
                            return Err(format!(
                                "line {line_number}: vm.cpus must be between 1 and 64"
                            ));
                        }
                        cfg.cpus = Some(cpus);
                    }
                    "memory_mib" => {
                        let parsed = parse_u64(raw_value, line_number, "vm.memory_mib")?;
                        let Ok(memory_mib) = u32::try_from(parsed) else {
                            return Err(format!(
                                "line {line_number}: vm.memory_mib must be between 256 and 65536"
                            ));
                        };
                        if !(256..=65536).contains(&memory_mib) {
                            return Err(format!(
                                "line {line_number}: vm.memory_mib must be between 256 and 65536"
                            ));
                        }
                        cfg.memory_mib = Some(memory_mib);
                    }
                    unknown => {
                        return Err(format!(
                            "line {line_number}: unknown key {unknown:?} in [vm]"
                        ));
                    }
                }
                continue;
            }
            Section::Http => {}
        }
        let Some(cfg) = http.as_mut() else {
            continue;
        };
        let (key, raw_value) = split_key_value(line, line_number, "[http]")?;
        match key {
            "bind" => {
                let value = parse_string(raw_value, line_number)?;
                if value.trim().is_empty() {
                    return Err(format!("line {line_number}: http.bind must be non-empty"));
                }
                cfg.bind = Some(value);
            }
            "token_env" => {
                let value = parse_string(raw_value, line_number)?;
                if value.trim().is_empty() {
                    return Err(format!(
                        "line {line_number}: http.token_env must be non-empty"
                    ));
                }
                cfg.token_env = Some(value);
            }
            "max_body_bytes" => {
                let parsed = parse_usize(raw_value, line_number, "http.max_body_bytes")?;
                if parsed == 0 {
                    return Err(format!(
                        "line {line_number}: http.max_body_bytes must be positive"
                    ));
                }
                cfg.max_body_bytes = Some(parsed);
            }
            "request_timeout_ms" => {
                let parsed = parse_u64(raw_value, line_number, "http.request_timeout_ms")?;
                if parsed == 0 {
                    return Err(format!(
                        "line {line_number}: http.request_timeout_ms must be positive"
                    ));
                }
                cfg.request_timeout_ms = Some(parsed);
            }
            unknown => {
                return Err(format!(
                    "line {line_number}: unknown key {unknown:?} in [http]"
                ));
            }
        }
    }

    let compiled_http = match http {
        None => None,
        Some(raw) => {
            let bind = raw
                .bind
                .ok_or_else(|| "[http] requires a 'bind' address".to_owned())?;
            let mut config = HttpConfig::new(bind);
            config.token_env = raw.token_env;
            if let Some(max_body_bytes) = raw.max_body_bytes {
                config.max_body_bytes = max_body_bytes;
            }
            if let Some(timeout_ms) = raw.request_timeout_ms {
                config.request_timeout_ms = timeout_ms;
            }
            Some(config)
        }
    };

    if ninep_present && ninep_bind.is_none() {
        return Err("[ninep] requires a 'bind' address".to_owned());
    }

    let sandbox = match read_only {
        Some(read_only) => SandboxConfig { read_only },
        None => SandboxConfig::default(),
    };

    Ok(ProjectConfig {
        http: compiled_http,
        ninep_bind,
        vm,
        sandbox,
        trial_period,
    })
}

/// Checks that a `sandbox.read_only` entry names a path inside the workspace.
fn validate_read_only_path(path: &str) -> Result<(), String> {
    let relative = path.strip_suffix('/').unwrap_or(path);
    let valid = !relative.is_empty()
        && relative
            .split('/')
            .all(|component| !component.is_empty() && component != "." && component != "..");
    if valid {
        Ok(())
    } else {
        Err(format!(
            "sandbox.read_only entry {path:?} must be a relative path inside the workspace, without empty, dot or parent components (one trailing / marks a directory)"
        ))
    }
}

fn parse_section_header(line: &str, line_number: usize) -> Result<Option<Section>, String> {
    let Some(header) = parse_table_header(line, line_number)? else {
        return Ok(None);
    };
    Ok(Some(match header {
        TableHeader::ArrayTable(_) => Section::Other,
        TableHeader::Table("http") => Section::Http,
        TableHeader::Table("ninep") => Section::Ninep,
        TableHeader::Table("vm") => Section::Vm,
        TableHeader::Table("sandbox") => Section::Sandbox,
        TableHeader::Table("runtime") => Section::Runtime,
        TableHeader::Table(_) => Section::Other,
    }))
}

fn is_valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-' | b':' | b'=' | b'@')
        })
}

#[cfg(test)]
mod tests;
