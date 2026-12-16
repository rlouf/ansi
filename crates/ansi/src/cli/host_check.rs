//! Offline prerequisites shared by doctor and first-run setup.
use std::{env, fs::OpenOptions, io, path::Path};

pub(super) struct HostCheck {
    pub issues: Vec<String>,
    pub cold: bool,
    pub cache: &'static str,
}

fn executable(path: &Path) -> bool {
    path.is_file() && nix::unistd::access(path, nix::unistd::AccessFlags::X_OK).is_ok()
}

fn on_path(name: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|paths| env::split_paths(&paths).any(|dir| executable(&dir.join(name))))
}

fn prerequisites(os: &str, arch: &str, installed: bool, kvm: io::Result<()>) -> Vec<String> {
    let mut issues = Vec::new();
    match (os, arch) {
        ("linux", "aarch64" | "x86_64") => {
            if !installed {
                let package = if arch == "aarch64" { "arm" } else { "x86" };
                issues.push(format!("Missing executable qemu-system-{arch}. Install on Ubuntu as admin:\n  sudo apt install qemu-system-{package}"));
            }
            if let Err(error) = kvm {
                issues.push(match error.kind() {
                    io::ErrorKind::NotFound => "Missing /dev/kvm. Enable virtualization or nested KVM on the host.\n  sudo modprobe kvm".into(),
                    io::ErrorKind::PermissionDenied => "Cannot open /dev/kvm. If owned by group kvm, grant access and log in again:\n  sudo usermod -aG kvm \"$USER\"".into(),
                    _ => format!("Cannot open /dev/kvm ({error}). Inspect with: ls -l /dev/kvm"),
                });
            }
        }
        ("macos", "aarch64") if !installed => issues.push("Missing executable vfkit. Clear any invalid override and install with Homebrew:\n  unset ANSI_VFKIT\n  brew install vfkit".into()),
        ("macos", "aarch64") => {}
        _ => issues.push("Use Apple Silicon macOS or x86_64/aarch64 Linux with KVM.".into()),
    }
    issues
}

pub(super) fn check() -> HostCheck {
    if env::var_os("ANSI_SHELL_CONTROLLER").is_some_and(|v| !v.is_empty()) {
        return HostCheck {
            issues: vec![],
            cold: false,
            cache: "Using ANSI_SHELL_CONTROLLER. VM checks skipped.",
        };
    }
    let arch = env::consts::ARCH;
    let (installed, kvm) = if cfg!(target_os = "linux") {
        (
            on_path(&format!("qemu-system-{arch}")),
            OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/kvm")
                .map(drop),
        )
    } else {
        (
            env::var_os("ANSI_VFKIT").map_or_else(
                || on_path("vfkit") || executable(Path::new("/opt/homebrew/bin/vfkit")),
                |path| executable(Path::new(&path)),
            ),
            Ok(()),
        )
    };
    let mut issues = prerequisites(env::consts::OS, arch, installed, kvm);
    let bundle = super::vm::cache_dir()
        .ok()
        .map(|dir| dir.join("microvm-v6"));
    let mut cold = false;
    let mut overridden = false;
    for (var, file) in [
        ("MINIMAL_VM_KERNEL", "vmlinuz"),
        ("MINIMAL_VM_INITRD", "initramfs.cpio.gz"),
    ] {
        if let Some(path) = env::var_os(var).filter(|v| !v.is_empty()) {
            overridden = true;
            if !Path::new(&path).is_file() {
                issues.push(format!(
                    "Missing {var} file. Restore automatic downloads: unset {var}"
                ));
            }
        } else if !bundle.as_ref().is_some_and(|dir| dir.join(file).is_file()) {
            cold = true;
        }
    }
    if overridden && cold {
        issues
            .push("Incomplete boot bundle. Run: unset MINIMAL_VM_KERNEL MINIMAL_VM_INITRD".into());
    }
    if let Some(executor) = env::var_os("MINIMAL_VM_EXECUTOR").filter(|p| !p.is_empty())
        && !executable(Path::new(&executor))
    {
        issues.push(
            "Invalid guest executor. Restore the bundled one: unset MINIMAL_VM_EXECUTOR".into(),
        );
    }
    let cache = if cold && !overridden {
        "Cold cache. First session downloads VM boot files (~15 MB) and a guest image."
    } else if issues.is_empty() {
        "VM prerequisites found. The first session may pull a guest image."
    } else {
        "Session startup is blocked."
    };
    HostCheck {
        issues,
        cold,
        cache,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn platform_remedies() {
        let spark = prerequisites(
            "linux",
            "aarch64",
            false,
            Err(io::ErrorKind::PermissionDenied.into()),
        );
        assert!(spark[0].contains("qemu-system-arm"));
        assert!(spark[1].contains("usermod"));
        let linux = prerequisites(
            "linux",
            "x86_64",
            false,
            Err(io::ErrorKind::NotFound.into()),
        );
        assert!(linux[0].contains("qemu-system-x86"));
        assert!(linux[1].contains("modprobe"));
        assert!(prerequisites("macos", "aarch64", false, Ok(()))[0].contains("brew install vfkit"));
    }
}
