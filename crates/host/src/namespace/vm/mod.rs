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

use std::io;
use std::path::PathBuf;

#[cfg(any(test, target_os = "macos"))]
pub(crate) const EXECUTOR_PORT: u32 = 1024;
#[cfg(any(test, target_os = "macos"))]
pub(crate) const NINE_P_PORT: u32 = 1025;
#[cfg(any(test, target_os = "macos"))]
pub(crate) const LLM_PROXY_PORT: u32 = 1026;

pub use ansi_frontend::{VmLaunchConfig, configure_vm_launch, vm_launch_config};
pub(crate) fn resources(config: &VmLaunchConfig) -> io::Result<inputs::VmResources> {
    let env_resources = inputs::VmResources::from_environment()?;
    let cpus = match config.cpus {
        Some(cpus) => {
            inputs::VmResources::from_values(Some(std::ffi::OsStr::new(&cpus.to_string())), None)?
                .cpus
        }
        None => env_resources.cpus,
    };
    let memory_mib = match config.memory_mib {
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
