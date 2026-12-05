//! Host-side micro-VM launcher and OCI rootfs image preparation.
//!
//! Launches a Linux micro-VM (`vfkit` on macOS, QEMU/KVM on Linux) in-process
//! on the host's shared I/O runtime, relays 9P actor views and optional LLM
//! reverse-proxy traffic into the guest, and always terminates the VM when the
//! owning controller drops.

pub(crate) mod inputs;
#[cfg(any(test, target_os = "linux"))]
pub(crate) mod qemu;
pub(crate) mod session;

use std::env;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

#[cfg(any(test, target_os = "macos"))]
pub(crate) const EXECUTOR_PORT: u32 = 1024;
#[cfg(any(test, target_os = "macos"))]
pub(crate) const NINE_P_PORT: u32 = 1025;
#[cfg(any(test, target_os = "macos"))]
pub(crate) const LLM_PROXY_PORT: u32 = 1026;

/// Resolved host-side micro-VM artifacts and optional resource sizing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmLaunchConfig {
    /// Linux guest executor binary copied into the read-only runtime mount.
    pub executor: PathBuf,
    /// Direct-boot Linux kernel image (`vmlinuz`).
    pub kernel: PathBuf,
    /// Direct-boot initramfs (`initramfs.cpio.gz`).
    pub initrd: PathBuf,
    /// Cached read-only ext4 OCI rootfs disk image (`*.raw`).
    pub oci_rootfs: PathBuf,
    /// Optional vCPU count override (`1..=64`).
    pub cpus: Option<u32>,
    /// Optional memory override in MiB (`256..=65536`).
    pub memory_mib: Option<u32>,
}

impl VmLaunchConfig {
    /// Reads a VM launch configuration from the `MINIMAL_VM_*` environment
    /// variables when all required paths are set.
    #[must_use]
    pub fn from_environment() -> Option<Self> {
        let executor = env::var_os("MINIMAL_VM_EXECUTOR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)?;
        let kernel = env::var_os("MINIMAL_VM_KERNEL")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)?;
        let initrd = env::var_os("MINIMAL_VM_INITRD")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)?;
        let oci_rootfs = env::var_os("MINIMAL_VM_OCI_ROOTFS")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)?;
        let cpus = env::var("ANSI_VM_CPUS")
            .ok()
            .and_then(|value| value.parse::<u32>().ok());
        let memory_mib = env::var("ANSI_VM_MEMORY_MIB")
            .ok()
            .and_then(|value| value.parse::<u32>().ok());
        Some(Self {
            executor,
            kernel,
            initrd,
            oci_rootfs,
            cpus,
            memory_mib,
        })
    }

    pub(crate) fn resources(&self) -> io::Result<inputs::VmResources> {
        let env_resources = inputs::VmResources::from_environment()?;
        let cpus = match self.cpus {
            Some(cpus) => {
                inputs::VmResources::from_values(
                    Some(std::ffi::OsStr::new(&cpus.to_string())),
                    None,
                )?
                .cpus
            }
            None => env_resources.cpus,
        };
        let memory_mib = match self.memory_mib {
            Some(memory_mib) => {
                inputs::VmResources::from_values(
                    None,
                    Some(std::ffi::OsStr::new(&memory_mib.to_string())),
                )?
                .memory_mib
            }
            None => env_resources.memory_mib,
        };
        Ok(inputs::VmResources { cpus, memory_mib })
    }
}

static VM_LAUNCH_CONFIG: Mutex<Option<VmLaunchConfig>> = Mutex::new(None);

/// Registers the in-process micro-VM launch configuration for runtimes started
/// in this process, avoiding a self-`exec()` round-trip.
pub fn configure_vm_launch(config: VmLaunchConfig) {
    let mut slot = VM_LAUNCH_CONFIG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(config);
}

/// Returns the active micro-VM launch configuration, preferring the in-process
/// registration over `MINIMAL_VM_*` environment variables.
#[must_use]
pub fn vm_launch_config() -> Option<VmLaunchConfig> {
    let configured = VM_LAUNCH_CONFIG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    configured.or_else(VmLaunchConfig::from_environment)
}

/// Boots the short-lived preparation micro-VM to unpack a staged OCI directory
/// into a cached read-only ext4 rootfs image at `destination`.
///
/// # Errors
///
/// Returns an I/O error if input validation, VM boot, package installation, or
/// atomic image publication fails.
pub async fn prepare_oci_rootfs(
    kernel: PathBuf,
    initrd: PathBuf,
    oci_dir: PathBuf,
    destination: PathBuf,
) -> io::Result<PathBuf> {
    session::prepare_oci(kernel, initrd, oci_dir, destination).await
}
