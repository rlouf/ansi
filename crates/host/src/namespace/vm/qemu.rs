//! Launches the Linux micro-VM with KVM, direct kernel+initrd boot, and
//! private virtio-serial channels.

use super::inputs::VmResources;
#[cfg(target_os = "linux")]
use super::inputs::{AgentUid, OciPreparationInputs, OciPreparationPaths, SessionPaths, VmInputs};
use std::{ffi::OsString, io, path::Path};
#[cfg(target_os = "linux")]
use std::{fs, process::Stdio};
#[cfg(target_os = "linux")]
use tokio::process::Command;

fn option_path(prefix: &str, path: &Path) -> io::Result<OsString> {
    use std::os::unix::ffi::OsStrExt;
    if path.as_os_str().as_bytes().contains(&b',') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "QEMU device paths cannot contain commas",
        ));
    }
    let mut option = OsString::from(prefix);
    option.push(path);
    Ok(option)
}

struct BootSpec<'a> {
    architecture: &'a str,
    root: &'a Path,
    kernel: &'a Path,
    initrd: &'a Path,
    cmdline: &'a str,
    disk: &'a Path,
    disk_readonly: bool,
    network: bool,
    resources: VmResources,
}

fn base_arguments(spec: &BootSpec<'_>) -> io::Result<Vec<OsString>> {
    let machine = match spec.architecture {
        "x86_64" => "q35",
        "aarch64" => "virt",
        architecture => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported Linux VM architecture: {architecture}"),
            ));
        }
    };
    let drive_prefix = if spec.disk_readonly {
        "if=virtio,format=raw,readonly=on,file="
    } else {
        "if=virtio,format=raw,file="
    };
    Ok(vec![
        "-machine".into(),
        machine.into(),
        "-accel".into(),
        "kvm".into(),
        "-cpu".into(),
        "host".into(),
        "-smp".into(),
        spec.resources.cpus.to_string().into(),
        "-m".into(),
        spec.resources.memory_mib.to_string().into(),
        "-display".into(),
        "none".into(),
        "-monitor".into(),
        "none".into(),
        "-no-reboot".into(),
        "-serial".into(),
        option_path("file:", &spec.root.join("console.log"))?,
        "-kernel".into(),
        spec.kernel.as_os_str().to_os_string(),
        "-initrd".into(),
        spec.initrd.as_os_str().to_os_string(),
        "-append".into(),
        spec.cmdline.into(),
        "-drive".into(),
        option_path(drive_prefix, spec.disk)?,
        "-device".into(),
        "virtio-rng-pci".into(),
        "-nic".into(),
        if spec.network {
            "user,model=virtio-net-pci".into()
        } else {
            "none".into()
        },
    ])
}

fn share(arguments: &mut Vec<OsString>, tag: &str, path: &Path, read_only: bool) -> io::Result<()> {
    arguments.push("-virtfs".into());
    let mut option = option_path("local,path=", path)?;
    option.push(format!(
        ",mount_tag={tag},security_model=none,readonly={}",
        if read_only { "on" } else { "off" }
    ));
    arguments.push(option);
    Ok(())
}

fn channel(arguments: &mut Vec<OsString>, name: &str, socket: &Path) -> io::Result<()> {
    arguments.push("-chardev".into());
    arguments.push(option_path(
        &format!("socket,id={name},server=off,path="),
        socket,
    )?);
    arguments.push("-device".into());
    arguments.push(format!("virtserialport,chardev={name},name={name}").into());
    Ok(())
}

#[cfg(target_os = "linux")]
fn command(arguments: Vec<OsString>) -> io::Result<Command> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("KVM access is required (/dev/kvm): {error}"),
            )
        })?;
    let mut command = Command::new(format!("qemu-system-{}", std::env::consts::ARCH));
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    Ok(command)
}

#[cfg(target_os = "linux")]
fn console_device() -> &'static str {
    if std::env::consts::ARCH == "aarch64" {
        "ttyAMA0"
    } else {
        "ttyS0"
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn session_command(
    inputs: &VmInputs,
    paths: &SessionPaths,
) -> io::Result<Command> {
    let AgentUid(uid) = inputs.agent_uid;
    let mut cmdline = format!("console={} rdinit=/init ansi.uid={uid}", console_device());
    if paths.llm_proxy_socket.is_some() {
        cmdline.push_str(" ansi.llm=1");
    }
    let mut arguments = base_arguments(&BootSpec {
        architecture: std::env::consts::ARCH,
        root: &paths.root,
        kernel: &inputs.kernel,
        initrd: &inputs.initrd,
        cmdline: &cmdline,
        disk: &inputs.oci_rootfs,
        disk_readonly: true,
        network: false,
        resources: inputs.resources,
    })?;
    share(&mut arguments, "workspace", &inputs.workspace, false)?;
    share(&mut arguments, "runtime", &paths.runtime, true)?;
    arguments.extend(["-device".into(), "virtio-serial-pci".into()]);
    channel(&mut arguments, "ansi-executor", &paths.socket)?;
    channel(&mut arguments, "ansi-9p", &paths.nine_p_socket)?;
    if let Some(llm_proxy_socket) = &paths.llm_proxy_socket {
        channel(&mut arguments, "ansi-llm", llm_proxy_socket)?;
    }
    command(arguments)
}

#[cfg(target_os = "linux")]
pub(crate) async fn oci_preparation_command(
    inputs: &OciPreparationInputs,
    paths: &OciPreparationPaths,
) -> io::Result<Command> {
    let AgentUid(uid) = inputs.agent_uid;
    let cmdline = format!(
        "console={} rdinit=/init ansi.mode=prepare-oci ansi.uid={uid}",
        console_device()
    );
    let resources = VmResources::from_environment()?;
    let mut arguments = base_arguments(&BootSpec {
        architecture: std::env::consts::ARCH,
        root: &paths.root,
        kernel: &inputs.kernel,
        initrd: &inputs.initrd,
        cmdline: &cmdline,
        disk: &paths.oci_disk,
        disk_readonly: false,
        network: inputs.needs_network(),
        resources,
    })?;
    share(&mut arguments, "oci", &inputs.oci_dir, true)?;
    share(&mut arguments, "preparation", &paths.completion, false)?;
    command(arguments)
}

#[cfg(test)]
mod tests;
