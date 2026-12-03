//! Prepares the micro-VM boot bundle and cached OCI ext4 rootfs before starting an ANSI runtime.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::host::oci::{ImageReference, OciCache};
use crate::host::project_config::DEFAULT_OCI_IMAGE;
use crate::host::{ProjectConfig, VmConfig};

use super::CliError;

/// Default dev packages baked once into the default `debian:trixie-slim` rootfs
/// when a project does not declare a custom `[vm].image`.
const DEFAULT_DEV_PACKAGES: &[&str] = &[
    "bash",
    "git",
    "jq",
    "ripgrep",
    "fd-find",
    "python3",
    "python3-venv",
    "patch",
    "build-essential",
    "pkg-config",
    "ca-certificates",
];

pub(super) fn cache_dir() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?;
    let home = PathBuf::from(home);
    if cfg!(target_os = "linux") {
        Ok(std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"))
            .join(format!("ansi/vm-v1/linux-{}", std::env::consts::ARCH)))
    } else {
        Ok(home.join("Library/Caches/ansi/vm-v1"))
    }
}

pub(super) fn launch(
    workspace: &Path,
    arguments: &[OsString],
    extra_runners: &[&str],
) -> Result<u8, CliError> {
    if !cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )) {
        return Err(io::Error::other(
            "VM execution requires Apple Silicon macOS or x86_64/aarch64 Linux",
        )
        .into());
    }
    let vm_config = ProjectConfig::load(workspace)
        .ok()
        .and_then(|config| config.vm);
    let explicit_image = std::env::var("ANSI_VM_IMAGE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| vm_config.as_ref().and_then(|vm| vm.image.clone()));
    let mut required_runners: Vec<String> = extra_runners
        .iter()
        .map(|runner| (*runner).to_owned())
        .collect();
    if let Ok(revision) = crate::host::ProjectRevision::load(workspace) {
        for agent in revision.agents().filter(|agent| agent.enabled) {
            let name = agent.runner_kind().as_str();
            if matches!(name, "claude" | "codex") && !required_runners.iter().any(|r| r == name) {
                required_runners.push(name.to_owned());
            }
        }
    }
    let (oci_image_ref, packages, setup) =
        resolve_vm_spec(vm_config.as_ref(), explicit_image, &required_runners);

    let executable = std::env::current_exe()?;
    let directory = executable
        .parent()
        .ok_or_else(|| io::Error::other("missing binary directory"))?;
    let cache = cache_dir()?;
    fs::create_dir_all(&cache)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(cache.join("setup.lock"))?;
    if lock.try_lock().is_err() {
        eprintln!("ansi · waiting for VM setup");
        lock.lock()?;
    }
    let output = tempfile::NamedTempFile::new_in(&cache)?;
    let status = Command::new("/bin/bash")
        .arg("-c")
        .arg(include_str!("vm_setup.sh"))
        .arg("ansi-vm-setup")
        .arg(&cache)
        .arg(directory)
        .arg(env!("CARGO_MANIFEST_DIR"))
        .arg(output.path())
        .status()?;
    if !status.success() {
        return Err(io::Error::other("VM setup failed; rerun the same command to retry").into());
    }
    let configuration = fs::read_to_string(output.path())?;
    let mut configuration = configuration.lines();
    let controller = configuration
        .next()
        .ok_or_else(|| io::Error::other("missing VM controller"))?;
    let executor = configuration
        .next()
        .ok_or_else(|| io::Error::other("missing VM executor"))?;
    let kernel = configuration
        .next()
        .ok_or_else(|| io::Error::other("missing VM kernel"))?;
    let initrd = configuration
        .next()
        .ok_or_else(|| io::Error::other("missing VM initrd"))?;
    let controller = PathBuf::from(controller).canonicalize()?;
    let executor = PathBuf::from(executor).canonicalize()?;
    let kernel = PathBuf::from(kernel).canonicalize()?;
    let initrd = PathBuf::from(initrd).canonicalize()?;

    let oci_rootfs = match std::env::var_os("MINIMAL_VM_OCI_ROOTFS") {
        Some(path) if !path.is_empty() => PathBuf::from(path).canonicalize()?,
        _ => prepare_oci_rootfs(
            &cache,
            &controller,
            &kernel,
            &initrd,
            &oci_image_ref,
            &packages,
            setup.as_deref(),
        )?,
    };

    let mut command = Command::new(executable);
    command
        .env_remove("ANSI_SESSION")
        .env("ANSI_SHELL_CONTROLLER", &controller)
        .env("MINIMAL_VM_EXECUTOR", &executor)
        .env("MINIMAL_VM_KERNEL", &kernel)
        .env("MINIMAL_VM_INITRD", &initrd)
        .env("MINIMAL_VM_OCI_ROOTFS", &oci_rootfs);

    if std::env::var_os("ANSI_VM_CPUS").is_none()
        && let Some(cpus) = vm_config.as_ref().and_then(|vm: &VmConfig| vm.cpus)
    {
        command.env("ANSI_VM_CPUS", cpus.to_string());
    }
    if std::env::var_os("ANSI_VM_MEMORY_MIB").is_none()
        && let Some(memory_mib) = vm_config.as_ref().and_then(|vm: &VmConfig| vm.memory_mib)
    {
        command.env("ANSI_VM_MEMORY_MIB", memory_mib.to_string());
    }

    command.args(&arguments[1..]);
    lock.unlock()?;
    drop(lock);
    drop(output);
    Err(command.exec().into())
}

fn prepare_oci_rootfs(
    cache: &Path,
    controller: &Path,
    kernel: &Path,
    initrd: &Path,
    image_ref: &str,
    packages: &[String],
    setup: Option<&str>,
) -> Result<PathBuf, CliError> {
    let parsed = ImageReference::parse(image_ref).map_err(|error| CliError::Session {
        message: error.to_string(),
    })?;
    let oci_cache = OciCache::new(cache.join("oci"));
    let arch = OciCache::host_linux_arch();
    eprintln!("ansi · resolving OCI image {image_ref} (linux/{arch})");
    let prepared = super::block_on(async {
        oci_cache
            .pull(&parsed, arch)
            .await
            .map_err(|error| CliError::Session {
                message: format!("cannot pull OCI image {image_ref:?}: {error}"),
            })
    })?;
    if prepared.downloaded_layers > 0 {
        eprintln!(
            "ansi · downloaded {} layer(s) for {image_ref}",
            prepared.downloaded_layers
        );
    }

    let digest_hex = prepared
        .digest
        .strip_prefix("sha256:")
        .unwrap_or(&prepared.digest);
    let has_customizations = !packages.is_empty() || setup.is_some();
    let cache_key = if has_customizations {
        oci_build_cache_key(digest_hex, packages, setup)
    } else {
        digest_hex.to_owned()
    };

    let images_dir = cache.join("oci/images");
    fs::create_dir_all(&images_dir)?;
    let rootfs_raw = images_dir.join(format!("{cache_key}.raw"));
    if !rootfs_raw.is_file() {
        let mut build_dir_guard = None;
        let prep_dir = if has_customizations {
            let dir = tempfile::TempDir::new_in(cache.join("oci"))?;
            stage_customized_oci_dir(&prepared.staged_dir, dir.path(), packages, setup)?;
            let path = dir.path().to_path_buf();
            build_dir_guard = Some(dir);
            path
        } else {
            prepared.staged_dir.clone()
        };
        eprintln!("ansi · building cached read-only ext4 rootfs for {image_ref} (first run only)");
        let status = Command::new(controller)
            .arg("prepare-oci")
            .arg(kernel)
            .arg(initrd)
            .arg(&prep_dir)
            .arg(&rootfs_raw)
            .status()?;
        drop(build_dir_guard);
        if !status.success() {
            return Err(CliError::Session {
                message: format!(
                    "failed preparing cached OCI rootfs for {image_ref} (exit {status})"
                ),
            });
        }
    }
    Ok(rootfs_raw.canonicalize()?)
}

fn oci_build_cache_key(digest_hex: &str, packages: &[String], setup: Option<&str>) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"ansi-oci-rootfs-v2\0");
    hasher.update(digest_hex.as_bytes());
    hasher.update(b"\0packages\0");
    for pkg in packages {
        hasher.update(pkg.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"setup\0");
    if let Some(script) = setup {
        hasher.update(script.as_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

fn stage_customized_oci_dir(
    base_staged: &Path,
    dest: &Path,
    packages: &[String],
    setup: Option<&str>,
) -> io::Result<()> {
    for entry in fs::read_dir(base_staged)? {
        let entry = entry?;
        let source = entry.path();
        let target = dest.join(entry.file_name());
        if fs::hard_link(&source, &target).is_err() {
            fs::copy(&source, &target)?;
        }
    }
    if !packages.is_empty() {
        let mut content = packages.join("\n");
        content.push('\n');
        fs::write(dest.join("packages.txt"), content)?;
    }
    if let Some(script) = setup {
        let mut content = script.to_owned();
        if !content.ends_with('\n') {
            content.push('\n');
        }
        fs::write(dest.join("setup.sh"), content)?;
    }
    Ok(())
}

/// Resolves the OCI image, OS packages, and chroot setup script from `[vm]`
/// configuration plus any runners required by the current command or workspace
/// agents (`claude`, `codex`).
fn resolve_vm_spec(
    vm_config: Option<&VmConfig>,
    explicit_image: Option<String>,
    extra_runners: &[String],
) -> (String, Vec<String>, Option<String>) {
    let mut runners: Vec<String> = Vec::new();
    if let Some(vm) = vm_config {
        for runner in &vm.runners {
            if matches!(runner.as_str(), "claude" | "codex") && !runners.contains(runner) {
                runners.push(runner.clone());
            }
        }
    }
    for runner in extra_runners {
        if matches!(runner.as_str(), "claude" | "codex") && !runners.contains(runner) {
            runners.push(runner.clone());
        }
    }

    let (image, packages) = match explicit_image {
        Some(image) => (
            image,
            vm_config.map(|vm| vm.packages.clone()).unwrap_or_default(),
        ),
        None => {
            let mut pkgs: Vec<String> = DEFAULT_DEV_PACKAGES
                .iter()
                .map(|pkg| (*pkg).to_owned())
                .collect();
            if let Some(vm) = vm_config {
                for pkg in &vm.packages {
                    if !pkgs.contains(pkg) {
                        pkgs.push(pkg.clone());
                    }
                }
            }
            if !runners.is_empty() {
                for pkg in ["nodejs", "npm"] {
                    let owned = pkg.to_owned();
                    if !pkgs.contains(&owned) {
                        pkgs.push(owned);
                    }
                }
            }
            (DEFAULT_OCI_IMAGE.to_owned(), pkgs)
        }
    };

    let mut setup_parts = Vec::new();
    if !runners.is_empty() {
        setup_parts.push(
            "command -v npm >/dev/null 2>&1 || { echo 'npm is required to install external runners; add nodejs and npm to [vm].packages or use a Node base image' >&2; exit 1; }".to_owned(),
        );
        for runner in &runners {
            match runner.as_str() {
                "claude" => setup_parts.push(
                    "command -v claude >/dev/null 2>&1 || npm install -g @anthropic-ai/claude-code"
                        .to_owned(),
                ),
                "codex" => setup_parts.push(
                    "command -v codex >/dev/null 2>&1 || npm install -g @openai/codex".to_owned(),
                ),
                _ => {}
            }
        }
    }
    if let Some(user_setup) = vm_config.and_then(|vm| vm.setup.clone()) {
        setup_parts.push(user_setup);
    }
    let setup = if setup_parts.is_empty() {
        None
    } else {
        Some(setup_parts.join("\n"))
    };
    (image, packages, setup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_vm_spec_bakes_requested_runners_into_default_image() {
        let vm = VmConfig {
            runners: vec!["claude".to_owned()],
            setup: Some("echo ready".to_owned()),
            ..VmConfig::default()
        };
        let (image, packages, setup) =
            resolve_vm_spec(Some(&vm), None, &["codex".to_owned(), "claude".to_owned()]);
        assert_eq!(image, DEFAULT_OCI_IMAGE);
        assert!(packages.contains(&"nodejs".to_owned()));
        assert!(packages.contains(&"npm".to_owned()));
        let setup = setup.expect("runner setup");
        assert!(setup.contains("@anthropic-ai/claude-code"));
        assert!(setup.contains("@openai/codex"));
        assert!(setup.ends_with("echo ready"));
    }

    #[test]
    fn resolve_vm_spec_does_not_force_apt_nodejs_on_explicit_custom_image() {
        let vm = VmConfig {
            image: Some("node:22-slim".to_owned()),
            runners: vec!["claude".to_owned()],
            ..VmConfig::default()
        };
        let (image, packages, setup) =
            resolve_vm_spec(Some(&vm), Some("node:22-slim".to_owned()), &[]);
        assert_eq!(image, "node:22-slim");
        assert!(packages.is_empty());
        assert!(setup.unwrap().contains("@anthropic-ai/claude-code"));
    }
}
