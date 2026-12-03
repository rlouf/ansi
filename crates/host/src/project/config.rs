//! Loads workspace-level configuration sections from `ansi.toml`: optional
//! `[http]` ingress/SSE bridge settings.
//!
//! Model profiles (`[[models]]` and `[models.headers]`) remain owned by
//! `model.rs`; each parser ignores sections belonging to the other so one
//! `ansi.toml` stays clean and self-contained.

use std::fs;
use std::path::Path;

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

/// Workspace-level runtime configuration read from `<project_root>/ansi.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProjectConfig {
    /// Optional HTTP/SSE and plugin webhook listener settings.
    pub http: Option<HttpConfig>,
    /// Optional VM image preset and compute settings.
    pub vm: Option<VmConfig>,
}

impl ProjectConfig {
    /// Loads `<project_root>/ansi.toml` when present, returning defaults when
    /// the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error if the file cannot be read or contains
    /// malformed `[http]` entries.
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
    Vm,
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
    let mut vm: Option<VmConfig> = None;
    let mut section = Section::Other;

    for (index, source_line) in source.lines().enumerate() {
        let line_number = index + 1;
        let line = strip_comment(source_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(next_section) = parse_section_header(line) {
            if next_section == Section::Http && http.is_none() {
                http = Some(RawHttp::default());
            }
            if next_section == Section::Vm && vm.is_none() {
                vm = Some(VmConfig::default());
            }
            section = next_section;
            continue;
        }

        match section {
            Section::Other => continue,
            Section::Vm => {
                let Some(cfg) = vm.as_mut() else {
                    continue;
                };
                let (key, raw_value) = split_key_value(line, line_number)?;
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
        let (key, raw_value) = split_key_value(line, line_number)?;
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

    Ok(ProjectConfig {
        http: compiled_http,
        vm,
    })
}

fn parse_section_header(line: &str) -> Option<Section> {
    if line.starts_with("[[") && line.ends_with("]]") {
        return Some(Section::Other);
    }
    if let Some(inner) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return Some(match inner.trim() {
            "http" => Section::Http,
            "vm" => Section::Vm,
            _ => Section::Other,
        });
    }
    None
}

fn split_key_value(line: &str, line_number: usize) -> Result<(&str, &str), String> {
    let Some((key, value)) = line.split_once('=') else {
        return Err(format!("line {line_number}: expected 'key = value'"));
    };
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("line {line_number}: empty key"));
    }
    Ok((key, value.trim()))
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_string(raw: &str, line_number: usize) -> Result<String, String> {
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let Some(next) = chars.next() else {
                    return Err(format!("line {line_number}: trailing backslash in string"));
                };
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    other => {
                        return Err(format!(
                            "line {line_number}: unsupported escape '\\{other}'"
                        ));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    Err(format!("line {line_number}: expected quoted string"))
}

fn parse_usize(raw: &str, line_number: usize, field: &str) -> Result<usize, String> {
    let cleaned: String = raw.chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<usize>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

fn parse_u64(raw: &str, line_number: usize, field: &str) -> Result<u64, String> {
    let cleaned: String = raw.chars().filter(|ch| *ch != '_').collect();
    cleaned
        .parse::<u64>()
        .map_err(|_| format!("line {line_number}: invalid integer for {field}"))
}

fn parse_string_array(raw: &str, line_number: usize, field: &str) -> Result<Vec<String>, String> {
    let Some(inner) = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Err(format!(
            "line {line_number}: {field} must be an array of strings"
        ));
    };
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if in_double {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_double = true;
                current.push(ch);
            }
            '\'' => {
                in_single = true;
                current.push(ch);
            }
            ',' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    items.push(parse_string(trimmed, line_number)?);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if in_double || in_single {
        return Err(format!(
            "line {line_number}: unterminated string in {field}"
        ));
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        items.push(parse_string(trimmed, line_number)?);
    }
    Ok(items)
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
