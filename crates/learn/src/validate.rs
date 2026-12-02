//! Static safety and syntax validator run on `ansi learn` target agent files.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use ansi_manifest::{load_agent, parse_skill};
use serde::{Deserialize, Serialize};

const MAX_INSTRUCTIONS_WARN_CHARS: usize = 8_000;
const MAX_INSTRUCTIONS_ERROR_CHARS: usize = 32_000;

/// Validation findings for a target agent after an `ansi learn` turn.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ValidationReport {
    /// Blocking problems found in the agent's manifest or scripts.
    pub errors: Vec<String>,
    /// Non-blocking advisories shown during review.
    pub warnings: Vec<String>,
}

impl ValidationReport {
    /// Returns whether no blocking errors were found.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Validates agent and skill files for `slug` under `root`.
#[must_use]
pub fn validate_agent_target(root: &Path, slug: &str) -> ValidationReport {
    let mut report = ValidationReport::default();

    let single_file = root.join("agents").join(format!("{slug}.md"));
    let dir_path = root.join("agents").join(slug);
    let dir_manifest = dir_path.join("AGENT.md");

    let has_single = single_file.exists();
    let has_dir = dir_manifest.exists();
    if has_single && has_dir {
        report.errors.push(format!(
            "both agents/{slug}.md and agents/{slug}/AGENT.md exist; keep only one"
        ));
    }
    let agent_path = if has_dir {
        Some(dir_path.as_path())
    } else if has_single {
        Some(single_file.as_path())
    } else {
        None
    };

    if let Some(path) = agent_path {
        match load_agent(path) {
            Ok(spec) => {
                if let Some((key, _value)) = spec.extensions.iter().next() {
                    report.errors.push(format!(
                        "agent {slug:?} contains unknown frontmatter key {key:?}"
                    ));
                }
                let chars = spec.instructions.chars().count();
                if chars > MAX_INSTRUCTIONS_ERROR_CHARS {
                    report.errors.push(format!(
                        "agent {slug:?} instructions are {chars} chars (limit {MAX_INSTRUCTIONS_ERROR_CHARS}); prefer bin/ helpers or skills over prompt bloat"
                    ));
                } else if chars > MAX_INSTRUCTIONS_WARN_CHARS {
                    report.warnings.push(format!(
                        "agent {slug:?} instructions are {chars} chars; consider moving specialized playbooks into skills/ or bin/"
                    ));
                }
            }
            Err(error) => {
                report
                    .errors
                    .push(format!("invalid agent manifest for {slug:?}: {error}"));
            }
        }
    }

    let mut files = Vec::new();
    collect_relative_files(root, &dir_path, &mut files);
    collect_relative_files(root, &root.join("skills"), &mut files);

    for rel in &files {
        let full = root.join(rel);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if rel.ends_with("/SKILL.md") {
            let fallback = full
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("skill");
            match fs::read(&full) {
                Ok(bytes) => {
                    if let Err(error) = parse_skill(fallback, &bytes) {
                        report
                            .errors
                            .push(format!("invalid skill manifest {rel}: {error}"));
                    }
                }
                Err(error) => report.errors.push(format!("cannot read {rel}: {error}")),
            }
        }
        if is_executable_asset_path(slug, rel) {
            if meta.permissions().mode() & 0o111 == 0 {
                report
                    .errors
                    .push(format!("{rel} is not executable (run chmod +x)"));
            }
            if let Ok(bytes) = fs::read(&full) {
                if !has_executable_header(&bytes) {
                    report.warnings.push(format!(
                        "{rel} is missing a #! shebang or executable binary header"
                    ));
                } else if is_posix_shell_script(&bytes)
                    && let Some(sc_err) = run_shellcheck(&full)
                {
                    report
                        .errors
                        .push(format!("shellcheck failed on {rel}: {sc_err}"));
                }
            }
        }
    }

    report
}

fn collect_relative_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_relative_files(root, &path, out);
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(root)
            && let Some(rel) = rel.to_str()
        {
            out.push(rel.replace('\\', "/"));
        }
    }
}

fn is_executable_asset_path(slug: &str, rel: &str) -> bool {
    let agent_bin = format!("agents/{slug}/bin/");
    let agent_hooks = format!("agents/{slug}/hooks/");
    if rel.starts_with(&agent_bin) {
        return !rel
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with('.'));
    }
    if let Some(hook) = rel.strip_prefix(&agent_hooks) {
        return matches!(hook, "pre-command" | "post-command" | "pre-finish");
    }
    if rel.contains("/bin/")
        && (rel.starts_with("skills/") || rel.starts_with(&format!("agents/{slug}/skills/")))
    {
        return !rel
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with('.'));
    }
    false
}

fn has_executable_header(bytes: &[u8]) -> bool {
    bytes.starts_with(b"#!")
        || bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"\xcf\xfa\xed\xfe")
        || bytes.starts_with(b"\xca\xfe\xba\xbe")
}

fn is_posix_shell_script(bytes: &[u8]) -> bool {
    let first_line = bytes.split(|b| *b == b'\n').next().unwrap_or(&[]);
    let Ok(line) = std::str::from_utf8(first_line) else {
        return false;
    };
    line.starts_with("#!")
        && (line.contains("/sh")
            || line.contains("/bash")
            || line.contains(" sh")
            || line.contains(" bash"))
}

fn run_shellcheck(path: &Path) -> Option<String> {
    let output = Command::new("shellcheck")
        .args(["-S", "error"])
        .arg(path)
        .output()
        .ok()?;
    if output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Some(if text.is_empty() { stderr } else { text })
}
