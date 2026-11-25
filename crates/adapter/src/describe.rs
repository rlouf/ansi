//! Runs `<adapter-command> --describe` and validates its JSON output into an
//! [`ansi_manifest::ConnectorSpec`].

use std::env;
use std::process::{Command, Stdio};

use ansi_manifest::{ConnectorSpec, ImplementationFingerprint, parse_connector};
use ansi_substrate::hash_bytes;
use serde_json::Value;

use crate::{AdapterConfig, AdapterError, AdapterErrorKind};

/// Host environment variables preserved so language runtimes (`python3`, `uvx`,
/// `node`, `npx`, TLS roots) work without leaking unrelated secrets.
const SAFE_RUNTIME_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "VIRTUAL_ENV",
    "PYTHONPATH",
    "NODE_PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
];

/// Applies the scrubbed execution environment plus declared `config.env`
/// secrets and `config.extra_env` overrides to `command`.
pub(crate) fn configure_command_env(command: &mut Command, config: &AdapterConfig) {
    command.env_clear();
    for key in SAFE_RUNTIME_ENV {
        if let Ok(value) = env::var(key) {
            command.env(key, value);
        }
    }
    for key in &config.env {
        if let Ok(value) = env::var(key) {
            command.env(key, value);
        }
    }
    for (key, value) in &config.extra_env {
        command.env(key, value);
    }
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
}

/// Runs `<command...> --describe` and parses its output into a validated
/// [`ConnectorSpec`].
///
/// # Errors
///
/// Returns [`AdapterError`] when the command cannot run, exits non-zero,
/// outputs invalid JSON, violates `ConnectorSpec`, or reports a different `id`
/// than `config.id`.
pub fn describe_adapter(config: &AdapterConfig) -> Result<ConnectorSpec, AdapterError> {
    let Some((program, args)) = config.command.split_first() else {
        return Err(AdapterError::new(
            AdapterErrorKind::InvalidConfig,
            format!("adapter {:?} has an empty command", config.id),
        ));
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .arg("--describe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_command_env(&mut command, config);

    let output = command.output().map_err(|error| {
        AdapterError::new(
            AdapterErrorKind::DescribeFailed,
            format!("cannot execute adapter {:?} --describe: {error}", config.id),
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(AdapterError::new(
            AdapterErrorKind::DescribeFailed,
            format!(
                "adapter {:?} --describe exited with {}: {stderr}",
                config.id, output.status
            ),
        ));
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|error| {
        AdapterError::new(
            AdapterErrorKind::DescribeFailed,
            format!(
                "adapter {:?} --describe returned invalid JSON: {error}",
                config.id
            ),
        )
    })?;
    let fingerprint = ImplementationFingerprint::new(hash_bytes(&output.stdout));
    let spec = parse_connector(&value, fingerprint).map_err(|error| {
        AdapterError::new(
            AdapterErrorKind::DescribeFailed,
            format!("adapter {:?} --describe is invalid: {error}", config.id),
        )
    })?;
    if spec.id != config.id {
        return Err(AdapterError::new(
            AdapterErrorKind::DescribeFailed,
            format!(
                "adapter {:?} --describe reported mismatched id {:?}",
                config.id, spec.id
            ),
        ));
    }
    Ok(spec)
}
