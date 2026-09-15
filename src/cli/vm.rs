//! Prepares the VM before starting a local ANSI runtime.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use super::CliError;

pub(super) fn launch(
    arguments: &[OsString],
    _local: bool,
    default_store: bool,
) -> Result<u8, CliError> {
    if !cfg!(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )) {
        return Err(
            io::Error::other("--vm requires Apple Silicon macOS or x86_64/aarch64 Linux").into(),
        );
    }
    let executable = std::env::current_exe()?;
    let directory = executable
        .parent()
        .ok_or_else(|| io::Error::other("missing binary directory"))?;
    let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?;
    let home = PathBuf::from(home);
    let cache = if cfg!(target_os = "linux") {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"))
            .join(format!("ansi/vm-v1/linux-{}", std::env::consts::ARCH))
    } else {
        home.join("Library/Caches/ansi/vm-v1")
    };
    fs::create_dir_all(&cache)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(cache.join("setup.lock"))?;
    if fs2::FileExt::try_lock_exclusive(&lock).is_err() {
        eprintln!("ansi · waiting for VM setup");
        fs2::FileExt::lock_exclusive(&lock)?;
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
    if default_store {
        command
            .arg("--session-store")
            .arg(home.join(".ansi/vm.sqlite"));
    }
    command.args(forwarded_arguments(arguments));
    fs2::FileExt::unlock(&lock)?;
    drop(lock);
    drop(output);
    Err(command.exec().into())
}

fn forwarded_arguments(arguments: &[OsString]) -> Vec<OsString> {
    let mut forwarded = Vec::new();
    let mut literal = false;
    for argument in &arguments[1..] {
        if argument == "--" {
            literal = true;
        }
        if literal || argument != "--vm" {
            forwarded.push(argument.clone());
        }
    }
    forwarded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwarding_preserves_literal_prompts_and_paths() {
        let arguments = ["ansi", "--vm", "-C", "/tmp/My project", "--", "--vm"];
        let mut input = Vec::new();
        for argument in arguments {
            input.push(OsString::from(argument));
        }
        assert_eq!(
            forwarded_arguments(&input),
            ["-C", "/tmp/My project", "--", "--vm"]
        );
    }
}
