//! Prepares the VM before starting a local ANSI runtime.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use super::CliError;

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

pub(super) fn launch(arguments: &[OsString]) -> Result<u8, CliError> {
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
    let image = configuration
        .next()
        .ok_or_else(|| io::Error::other("missing VM image"))?;
    let controller = PathBuf::from(controller).canonicalize()?;
    let executor = PathBuf::from(executor).canonicalize()?;
    let image = PathBuf::from(image).canonicalize()?;
    let mut command = Command::new(executable);
    command
        .env_remove("ANSI_SESSION")
        .env("ANSI_SHELL_CONTROLLER", controller)
        .env("MINIMAL_VM_EXECUTOR", executor)
        .env("MINIMAL_VM_IMAGE", image);
    command.args(&arguments[1..]);
    lock.unlock()?;
    drop(lock);
    drop(output);
    Err(command.exec().into())
}
