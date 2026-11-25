//! Launches the Linux guest with KVM and private virtio-serial channels.

use crate::vm::VmResources;
#[cfg(target_os = "linux")]
use crate::vm::{PreparationPaths, SessionPaths, VmInputs};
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

fn base_arguments(
    architecture: &str,
    root: &Path,
    disk: &Path,
    network: bool,
    resources: VmResources,
) -> io::Result<Vec<OsString>> {
    let machine = match architecture {
        "x86_64" => "q35",
        "aarch64" => "virt",
        architecture => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported Linux VM architecture: {architecture}"),
            ));
        }
    };
    Ok(vec![
        "-machine".into(),
        machine.into(),
        "-accel".into(),
        "kvm".into(),
        "-cpu".into(),
        "host".into(),
        "-smp".into(),
        resources.cpus.to_string().into(),
        "-m".into(),
        resources.memory_mib.to_string().into(),
        "-display".into(),
        "none".into(),
        "-monitor".into(),
        "none".into(),
        "-no-reboot".into(),
        "-serial".into(),
        option_path("file:", &root.join("console.log"))?,
        "-drive".into(),
        option_path("if=virtio,format=raw,file=", disk)?,
        "-drive".into(),
        option_path(
            "if=virtio,format=raw,readonly=on,file=",
            &root.join("seed.img"),
        )?,
        "-device".into(),
        "virtio-rng-pci".into(),
        "-nic".into(),
        if network {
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
async fn seed(root: &Path, user_data: &Path, meta_data: &Path) -> io::Result<()> {
    let status = Command::new("cloud-localds")
        .arg(root.join("seed.img"))
        .arg(user_data)
        .arg(meta_data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .status()
        .await?;
    if !status.success() {
        return Err(io::Error::other(format!("cloud-localds failed: {status}")));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn command(mut arguments: Vec<OsString>) -> io::Result<Command> {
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
    if cfg!(target_arch = "aarch64") {
        let firmware = match std::env::var_os("ANSI_QEMU_FIRMWARE") {
            Some(path) => std::path::PathBuf::from(path),
            None => {
                let mut firmware = None;
                for path in [
                    "/usr/share/AAVMF/AAVMF_CODE.fd",
                    "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
                    "/usr/share/edk2/aarch64/QEMU_EFI.fd",
                ] {
                    if Path::new(path).is_file() {
                        firmware = Some(path.into());
                        break;
                    }
                }
                firmware.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "install AArch64 QEMU EFI firmware or set ANSI_QEMU_FIRMWARE",
                    )
                })?
            }
        };
        arguments.push("-bios".into());
        arguments.push(firmware.canonicalize()?.into_os_string());
    }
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
pub(crate) async fn session_command(
    inputs: &VmInputs,
    paths: &SessionPaths,
) -> io::Result<Command> {
    seed(&paths.root, &paths.user_data, &paths.meta_data).await?;
    let mut arguments = base_arguments(
        std::env::consts::ARCH,
        &paths.root,
        &paths.disk,
        false,
        inputs.resources,
    )?;
    share(&mut arguments, "workspace", &inputs.workspace, false)?;
    share(&mut arguments, "runtime", &paths.runtime, true)?;
    arguments.extend(["-device".into(), "virtio-serial-pci".into()]);
    channel(&mut arguments, "ansi-executor", &paths.socket)?;
    channel(&mut arguments, "ansi-9p", &paths.nine_p_socket)?;
    command(arguments)
}

#[cfg(target_os = "linux")]
pub(crate) async fn preparation_command(paths: &PreparationPaths) -> io::Result<Command> {
    let resources = VmResources::from_environment()?;
    seed(&paths.root, &paths.user_data, &paths.meta_data).await?;
    let mut arguments = base_arguments(
        std::env::consts::ARCH,
        &paths.root,
        &paths.disk,
        true,
        resources,
    )?;
    share(&mut arguments, "preparation", &paths.completion, false)?;
    command(arguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_has_no_network_and_two_private_channels() {
        let mut args = base_arguments(
            "x86_64",
            Path::new("/private vm"),
            Path::new("/private vm/root.raw"),
            false,
            VmResources::default(),
        )
        .unwrap();
        share(&mut args, "runtime", Path::new("/private vm/runtime"), true).unwrap();
        channel(
            &mut args,
            "ansi-executor",
            Path::new("/private vm/executor.sock"),
        )
        .unwrap();
        channel(&mut args, "ansi-9p", Path::new("/private vm/9p.sock")).unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-smp", "1"]));
        assert!(args.windows(2).any(|pair| pair == ["-m", "1024"]));
        assert!(args.windows(2).any(|pair| pair == ["-nic", "none"]));
        assert!(args.windows(2).any(|pair| pair == ["-accel", "kvm"]));
        assert!(
            args.contains(
                &"local,path=/private vm/runtime,mount_tag=runtime,security_model=none,readonly=on"
                    .into()
            )
        );
        assert!(args.contains(&"virtserialport,chardev=ansi-9p,name=ansi-9p".into()));
        assert!(
            args.contains(
                &"socket,id=ansi-executor,server=off,path=/private vm/executor.sock".into()
            )
        );
    }

    #[test]
    fn preparation_uses_network_and_native_machine_only() {
        let args = base_arguments(
            "aarch64",
            Path::new("/vm"),
            Path::new("/vm/root.raw"),
            true,
            VmResources::default(),
        )
        .unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-machine", "virt"]));
        assert!(args.contains(&"user,model=virtio-net-pci".into()));
        assert!(!args.contains(&"-chardev".into()));
        assert!(
            base_arguments(
                "riscv64",
                Path::new("/vm"),
                Path::new("/vm/root.raw"),
                false,
                VmResources::default(),
            )
            .is_err()
        );
        assert!(option_path("file=", Path::new("/vm,unsafe")).is_err());
    }

    #[test]
    fn base_arguments_apply_custom_vm_resources() {
        let args = base_arguments(
            "x86_64",
            Path::new("/vm"),
            Path::new("/vm/root.raw"),
            false,
            VmResources {
                cpus: 4,
                memory_mib: 4096,
            },
        )
        .unwrap();
        assert!(args.windows(2).any(|pair| pair == ["-smp", "4"]));
        assert!(args.windows(2).any(|pair| pair == ["-m", "4096"]));
    }
}
