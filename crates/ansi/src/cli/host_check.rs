//! Read-only checks shared by interactive setup and doctor. Never start a VM,
//! execute a discovered binary, install packages or download an image here.

use std::env;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileTypeExt as _;
use std::path::{Path, PathBuf};

use nix::unistd::{AccessFlags, access};

fn configured(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn executable(path: &Path) -> bool {
    path.is_file() && access(path, AccessFlags::X_OK).is_ok()
}

fn on_path(command: &Path) -> bool {
    if command.components().count() > 1 {
        return executable(command);
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .any(|dir| executable(&dir.join(command)))
}

#[derive(Default)]
pub(super) struct Host {
    pub problems: Vec<String>,
    pub notes: Vec<String>,
    pub cold: bool,
}

impl Host {
    pub fn inspect() -> Self {
        let mut host = Self::default();
        if let Some(controller) = configured("ANSI_SHELL_CONTROLLER") {
            if on_path(&controller) {
                host.notes
                    .push("Using the shell controller from ANSI_SHELL_CONTROLLER.".into());
            } else {
                host.problems
                    .push("Set ANSI_SHELL_CONTROLLER to an executable or unset it.".into());
            }
            return host;
        }

        let arch = env::consts::ARCH;
        match (env::consts::OS, arch) {
            ("linux", "aarch64" | "x86_64") => {
                let qemu = format!("qemu-system-{arch}");
                let device = Path::new("/dev/kvm");
                let kvm = device.metadata().and_then(|meta| {
                    if !meta.file_type().is_char_device() {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(device)
                        .map(drop)
                });
                host.linux(arch, on_path(Path::new(&qemu)), kvm);
            }
            ("macos", "aarch64") => host.mac(configured("ANSI_VFKIT").as_deref(), || {
                executable(Path::new("/opt/homebrew/bin/vfkit")) || on_path(Path::new("vfkit"))
            }),
            _ => host
                .problems
                .push("Use Apple Silicon macOS or x86-64 or ARM64 Linux.".into()),
        }

        if configured("MINIMAL_VM_EXECUTOR").is_some_and(|path| !executable(&path)) {
            host.problems
                .push("Set MINIMAL_VM_EXECUTOR to an executable guest helper.".into());
        }
        if configured("MINIMAL_VM_OCI_ROOTFS").is_some_and(|path| !path.is_file()) {
            host.problems
                .push("Check the root filesystem image in MINIMAL_VM_OCI_ROOTFS.".into());
        }
        match super::vm::cache_dir() {
            Ok(cache) => host.boot_files(
                &cache.join("microvm-v6"),
                configured("MINIMAL_VM_KERNEL"),
                configured("MINIMAL_VM_INITRD"),
            ),
            Err(error) => host.problems.push(error.to_string()),
        }
        host
    }

    fn boot_files(&mut self, bundle: &Path, kernel: Option<PathBuf>, initrd: Option<PathBuf>) {
        let custom = kernel.is_some() || initrd.is_some();
        let kernel = kernel.unwrap_or_else(|| bundle.join("vmlinuz"));
        let initrd = initrd.unwrap_or_else(|| bundle.join("initramfs.cpio.gz"));
        if kernel.is_file() && initrd.is_file() {
            self.notes.push("VM kernel and initrd found.".into());
        } else if custom {
            self.problems.push(
                "Check MINIMAL_VM_KERNEL and MINIMAL_VM_INITRD. Both files must exist.".into(),
            );
        } else {
            self.cold = true;
            self.notes
                .push("First launch will download the VM kernel and initrd (~15 MB).".into());
        }
    }

    fn linux(&mut self, arch: &str, qemu: bool, kvm: io::Result<()>) {
        if qemu {
            self.notes.push(format!("Found qemu-system-{arch}."));
        } else {
            let package = if arch == "aarch64" {
                "qemu-system-arm"
            } else {
                "qemu-system-x86"
            };
            self.problems.push(format!(
                "Missing qemu-system-{arch}. To install it on Ubuntu, run\n    sudo apt-get install {package}"
            ));
        }
        match kvm {
            Ok(()) => self.notes.push("This account can open /dev/kvm.".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.problems.push(
                "Missing /dev/kvm. Enable hardware virtualization or nested KVM on the host.\n    Check with ls -l /dev/kvm".into(),
            ),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => self.problems.push(
                "This account cannot open /dev/kvm. Check with ls -l /dev/kvm.\n    If the device belongs to the kvm group, grant access with\n    sudo usermod -aG kvm \"$USER\"\n    Then sign out and reconnect.".into(),
            ),
            Err(error) => self.problems.push(format!("Cannot open /dev/kvm ({error}). Check with ls -l /dev/kvm.")),
        }
    }

    fn mac(&mut self, override_path: Option<&Path>, on_path: impl FnOnce() -> bool) {
        if let Some(path) = override_path {
            if !executable(path) {
                self.problems
                    .push("Set ANSI_VFKIT to an executable vfkit or run unset ANSI_VFKIT.".into());
                return;
            }
        } else if !on_path() {
            self.problems.push(
                "Missing vfkit. To install it with Homebrew, run\n    brew install vfkit".into(),
            );
            return;
        }
        self.notes.push("Found executable vfkit.".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_distinguishes_missing_devices_and_permissions() {
        let mut spark = Host::default();
        spark.linux(
            "aarch64",
            false,
            Err(io::ErrorKind::PermissionDenied.into()),
        );
        assert!(spark.problems[0].contains("qemu-system-arm"));
        assert!(spark.problems[1].contains("usermod"));
        let mut x86 = Host::default();
        x86.linux("x86_64", false, Err(io::ErrorKind::NotFound.into()));
        assert!(x86.problems[0].contains("qemu-system-x86"));
        assert!(x86.problems[1].contains("virtualization"));
        assert!(!x86.problems[1].contains("usermod"));
    }

    #[test]
    fn missing_vfkit_and_bad_override_have_different_repairs() {
        let mut host = Host::default();
        host.mac(None, || false);
        assert!(host.problems[0].contains("brew install vfkit"));
        let file = tempfile::NamedTempFile::new().unwrap();
        host.mac(Some(file.path()), || panic!("override must win"));
        assert!(host.problems[1].contains("ANSI_VFKIT"));
    }

    #[test]
    fn cold_cache_can_be_filled_but_invalid_overrides_need_repair() {
        let dir = tempfile::tempdir().unwrap();
        let mut cold = Host::default();
        cold.boot_files(dir.path(), None, None);
        assert!(cold.cold && cold.problems.is_empty());
        let mut custom = Host::default();
        custom.boot_files(dir.path(), Some(dir.path().join("missing")), None);
        assert!(!custom.cold && !custom.problems.is_empty());
    }
}
