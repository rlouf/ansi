//! Everything a micro-VM launch needs before it starts: validated kernel,
//! initrd, cached OCI ext4 rootfs, private runtime directory, and launch
//! arguments for `vfkit` (macOS) or QEMU/KVM (Linux).

#[cfg(any(test, target_os = "macos"))]
use crate::{EXECUTOR_PORT, LLM_PROXY_PORT, NINE_P_PORT};
#[cfg(any(test, target_os = "macos"))]
use std::ffi::OsString;
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::{
    env,
    ffi::OsStr,
    fs::{self, DirBuilder},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio::process::Command;

#[cfg(target_os = "macos")]
const DEFAULT_VFKIT_EXECUTABLE: &str = "/opt/homebrew/bin/vfkit";
#[cfg(any(test, target_os = "macos"))]
const WORKSPACE_MOUNT_TAG: &str = "workspace";
#[cfg(any(test, target_os = "macos"))]
const RUNTIME_MOUNT_TAG: &str = "runtime";
#[cfg(any(test, target_os = "macos"))]
const PREPARATION_MOUNT_TAG: &str = "preparation";
#[cfg(any(test, target_os = "macos"))]
const OCI_MOUNT_TAG: &str = "oci";
const SOCKET_PATH_LIMIT: usize = 104;
const OCI_ROOTFS_DISK_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub(crate) const DEFAULT_VM_CPUS: u32 = 4;
pub(crate) const DEFAULT_VM_MEMORY_MIB: u32 = 4096;
const PREPARATION_MARKER: &[u8] = b"prepared\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VmResources {
    pub(crate) cpus: u32,
    pub(crate) memory_mib: u32,
}

impl Default for VmResources {
    fn default() -> Self {
        Self {
            cpus: DEFAULT_VM_CPUS,
            memory_mib: DEFAULT_VM_MEMORY_MIB,
        }
    }
}

impl VmResources {
    pub(crate) fn from_environment() -> io::Result<Self> {
        Self::from_values(
            env::var_os("ANSI_VM_CPUS").as_deref(),
            env::var_os("ANSI_VM_MEMORY_MIB").as_deref(),
        )
    }

    pub(crate) fn from_values(
        cpus: Option<&OsStr>,
        memory_mib: Option<&OsStr>,
    ) -> io::Result<Self> {
        Ok(Self {
            cpus: parse_bounded_u32("ANSI_VM_CPUS", cpus, DEFAULT_VM_CPUS, 1..=64)?,
            memory_mib: parse_bounded_u32(
                "ANSI_VM_MEMORY_MIB",
                memory_mib,
                DEFAULT_VM_MEMORY_MIB,
                256..=65536,
            )?,
        })
    }
}

fn parse_bounded_u32(
    name: &str,
    value: Option<&OsStr>,
    default: u32,
    range: std::ops::RangeInclusive<u32>,
) -> io::Result<u32> {
    let Some(raw) = value else {
        return Ok(default);
    };
    let (min, max) = (*range.start(), *range.end());
    let text = raw.to_str().ok_or_else(|| {
        invalid_input(format!("{name} must be an integer between {min} and {max}"))
    })?;
    match text.parse::<u32>() {
        Ok(parsed) if range.contains(&parsed) => Ok(parsed),
        _ => Err(invalid_input(format!(
            "{name} must be an integer between {min} and {max}, got {text:?}"
        ))),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AgentUid(pub(crate) u32);

#[derive(Debug)]
pub(crate) struct VmInputs {
    pub(crate) kernel: PathBuf,
    pub(crate) initrd: PathBuf,
    pub(crate) oci_rootfs: PathBuf,
    pub(crate) executor: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) nine_p_socket: PathBuf,
    pub(crate) llm_proxy_socket: Option<PathBuf>,
    pub(crate) agent_uid: AgentUid,
    pub(crate) resources: VmResources,
}

impl VmInputs {
    pub(crate) fn from_environment(workspace: PathBuf) -> io::Result<Self> {
        let kernel = required_path("MINIMAL_VM_KERNEL")?;
        let initrd = required_path("MINIMAL_VM_INITRD")?;
        let oci_rootfs = required_path("MINIMAL_VM_OCI_ROOTFS")?;
        let executor = required_path("MINIMAL_VM_EXECUTOR")?;
        let nine_p_socket = required_path("MINIMAL_VM_9P_SOCKET")?;
        let llm_proxy_socket = match env::var_os("MINIMAL_VM_LLM_PROXY_SOCKET") {
            Some(path) if !path.is_empty() => Some(canonical_unix_socket_named(
                Path::new(&path),
                "MINIMAL_VM_LLM_PROXY_SOCKET",
            )?),
            _ => None,
        };
        let resources = VmResources::from_environment()?;
        let agent_uid = AgentUid(nix::unistd::geteuid().as_raw());
        let mut inputs = Self::for_agent(
            kernel,
            initrd,
            oci_rootfs,
            executor,
            workspace,
            nine_p_socket,
            agent_uid,
        )?;
        inputs.llm_proxy_socket = llm_proxy_socket;
        inputs.resources = resources;
        Ok(inputs)
    }

    pub(crate) fn for_agent(
        kernel: PathBuf,
        initrd: PathBuf,
        oci_rootfs: PathBuf,
        executor: PathBuf,
        workspace: PathBuf,
        nine_p_socket: PathBuf,
        agent_uid: AgentUid,
    ) -> io::Result<Self> {
        let kernel = canonical_regular_file(&kernel, "VM kernel")?;
        validate_device_path(&kernel)?;
        let initrd = canonical_regular_file(&initrd, "VM initrd")?;
        validate_device_path(&initrd)?;
        let oci_rootfs = canonical_regular_file(&oci_rootfs, "OCI rootfs image")?;
        require_raw_extension(&oci_rootfs, "MINIMAL_VM_OCI_ROOTFS")?;
        validate_device_path(&oci_rootfs)?;
        let executor = canonical_executable(&executor, "MINIMAL_VM_EXECUTOR")?;
        let workspace = workspace.canonicalize()?;
        if !workspace.is_dir() {
            return Err(invalid_input("workspace must be a directory"));
        }
        validate_device_path(&workspace)?;
        if agent_uid == AgentUid(0) {
            return Err(io_err(
                io::ErrorKind::PermissionDenied,
                "the VM controller must not run as root",
            ));
        }
        let nine_p_socket = canonical_unix_socket(&nine_p_socket)?;
        Ok(Self {
            kernel,
            initrd,
            oci_rootfs,
            executor,
            workspace,
            nine_p_socket,
            llm_proxy_socket: None,
            agent_uid,
            resources: VmResources::default(),
        })
    }
}

/// Inputs for `ansi-shell prepare-oci KERNEL INITRD STAGED_OCI_DIR DEST_ROOTFS.raw`.
#[derive(Debug)]
pub(crate) struct OciPreparationInputs {
    pub(crate) kernel: PathBuf,
    pub(crate) initrd: PathBuf,
    pub(crate) oci_dir: PathBuf,
    pub(crate) destination: PathBuf,
    pub(crate) agent_uid: AgentUid,
}

impl OciPreparationInputs {
    pub(crate) fn new(
        kernel: PathBuf,
        initrd: PathBuf,
        oci_dir: PathBuf,
        destination: PathBuf,
        agent_uid: AgentUid,
    ) -> io::Result<Self> {
        let kernel = canonical_regular_file(&kernel, "VM kernel")?;
        validate_device_path(&kernel)?;
        let initrd = canonical_regular_file(&initrd, "VM initrd")?;
        validate_device_path(&initrd)?;
        let oci_dir = oci_dir.canonicalize()?;
        if !oci_dir.is_dir() || !oci_dir.join("layers.txt").is_file() {
            return Err(invalid_input(
                "OCI staging directory must be a directory containing layers.txt",
            ));
        }
        validate_device_path(&oci_dir)?;
        require_raw_extension(&destination, "prepared OCI rootfs image")?;
        let file_name = destination
            .file_name()
            .ok_or_else(|| invalid_input("prepared OCI rootfs image must have a file name"))?;
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        if !parent.is_dir() {
            return Err(invalid_input(
                "prepared OCI rootfs image parent must be a directory",
            ));
        }
        let destination = parent.join(file_name);
        validate_device_path(&destination)?;
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Err(io_err(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "prepared OCI rootfs image already exists: {}",
                        destination.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            kernel,
            initrd,
            oci_dir,
            destination,
            agent_uid,
        })
    }

    pub(crate) fn needs_network(&self) -> bool {
        self.oci_dir.join("packages.txt").is_file() || self.oci_dir.join("setup.sh").is_file()
    }
}

#[derive(Debug)]
pub(crate) struct SessionPaths {
    pub(crate) root: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) nine_p_socket: PathBuf,
    pub(crate) llm_proxy_socket: Option<PathBuf>,
    pub(crate) runtime: PathBuf,
    pub(crate) executor: PathBuf,
}

impl SessionPaths {
    pub(crate) fn create(inputs: &VmInputs) -> io::Result<Self> {
        let parent = std::env::temp_dir().canonicalize()?;
        let root = create_private_child(&parent, "ansi-shell-vm")?;
        let runtime = root.join("runtime");
        let llm_proxy_socket = inputs
            .llm_proxy_socket
            .as_ref()
            .map(|_| root.join("llm.sock"));
        let paths = Self {
            socket: root.join("executor.sock"),
            nine_p_socket: root.join("9p.sock"),
            llm_proxy_socket,
            executor: runtime.join("executor"),
            root,
            runtime,
        };
        if let Err(error) = paths.initialize(inputs) {
            let _cleanup = fs::remove_dir_all(&paths.root);
            return Err(error);
        }
        Ok(paths)
    }

    fn initialize(&self, inputs: &VmInputs) -> io::Result<()> {
        validate_socket_path(&self.socket)?;
        validate_socket_path(&self.nine_p_socket)?;
        if let Some(llm_proxy_socket) = &self.llm_proxy_socket {
            validate_socket_path(llm_proxy_socket)?;
        }
        create_private_directory(&self.runtime)?;
        copy_private_executable(&inputs.executor, &self.executor)?;
        fs::write(
            self.runtime.join("call"),
            "#!/bin/sh\nexec /run/ansi-invoke --call \"$@\"\n",
        )?;
        fs::write(self.runtime.join("context"), include_str!("context.sh"))?;
        Ok(())
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(self.root)
    }
}

#[derive(Debug)]
pub(crate) struct OciPreparationPaths {
    pub(crate) root: PathBuf,
    pub(crate) oci_disk: PathBuf,
    pub(crate) completion: PathBuf,
    pub(crate) marker: PathBuf,
    pub(crate) console_log: PathBuf,
}

impl OciPreparationPaths {
    pub(crate) fn create(inputs: &OciPreparationInputs) -> io::Result<Self> {
        let parent = inputs
            .destination
            .parent()
            .ok_or_else(|| invalid_input("prepared OCI rootfs has no parent directory"))?;
        let root = create_private_child(parent, ".ansi-oci-prepare")?;
        let completion = root.join("completion");
        let paths = Self {
            oci_disk: root.join("oci-rootfs.raw"),
            marker: completion.join("complete"),
            console_log: root.join("console.log"),
            completion,
            root,
        };
        if let Err(error) = paths.initialize() {
            let _cleanup = fs::remove_dir_all(&paths.root);
            return Err(error);
        }
        Ok(paths)
    }

    fn initialize(&self) -> io::Result<()> {
        create_private_directory(&self.completion)?;
        let oci_file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&self.oci_disk)?;
        oci_file.set_len(OCI_ROOTFS_DISK_BYTES)?;
        let mut perms = oci_file.metadata()?.permissions();
        perms.set_mode(0o600);
        fs::set_permissions(&self.oci_disk, perms)?;
        Ok(())
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(self.root)
    }
}

pub(crate) fn publish_oci_image(
    inputs: &OciPreparationInputs,
    preparation: &OciPreparationPaths,
) -> io::Result<()> {
    let marker = fs::read(&preparation.marker).map_err(|error| {
        let tail = fs::read_to_string(&preparation.console_log)
            .ok()
            .map(|log| {
                let lines: Vec<&str> = log.lines().collect();
                let start = lines.len().saturating_sub(40);
                lines[start..].join("\n")
            })
            .filter(|tail| !tail.trim().is_empty());
        match tail {
            Some(tail) => io::Error::new(
                error.kind(),
                format!(
                    "OCI rootfs preparation did not produce its completion marker ({error}); guest console tail:\n{tail}"
                ),
            ),
            None => io::Error::new(
                error.kind(),
                format!("OCI rootfs preparation did not produce its completion marker ({error})"),
            ),
        }
    })?;
    if marker != PREPARATION_MARKER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "OCI rootfs preparation did not produce its completion marker",
        ));
    }
    let mut permissions = fs::metadata(&preparation.oci_disk)?.permissions();
    permissions.set_mode(0o444);
    fs::set_permissions(&preparation.oci_disk, permissions)?;
    fs::hard_link(&preparation.oci_disk, &inputs.destination)
}

fn io_err(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, message.into())
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io_err(io::ErrorKind::InvalidInput, message)
}

fn required_path(name: &str) -> io::Result<PathBuf> {
    env::var_os(name)
        .map(PathBuf::from)
        .ok_or_else(|| io_err(io::ErrorKind::NotFound, format!("{name} is not set")))
}

fn canonical_regular_file(path: &Path, description: &str) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if !path.is_file() {
        return Err(invalid_input(format!(
            "{description} must be a regular file"
        )));
    }
    Ok(path)
}

fn require_raw_extension(path: &Path, description: &str) -> io::Result<()> {
    if path.extension() == Some(OsStr::new("raw")) {
        return Ok(());
    }
    Err(invalid_input(format!(
        "{description} must be a raw disk image"
    )))
}

fn canonical_executable(path: &Path, environment_name: &str) -> io::Result<PathBuf> {
    let path = canonical_regular_file(path, environment_name)?;
    if fs::metadata(&path)?.permissions().mode() & 0o111 == 0 {
        return Err(io_err(
            io::ErrorKind::PermissionDenied,
            format!("{environment_name} must be executable"),
        ));
    }
    Ok(path)
}

#[cfg(target_os = "macos")]
pub(crate) fn resolve_vfkit_executable() -> io::Result<PathBuf> {
    resolve_vfkit_from(
        env::var_os("ANSI_VFKIT").as_deref(),
        env::var_os("PATH").as_deref(),
    )
}

#[cfg(target_os = "macos")]
pub(crate) fn resolve_vfkit_from(
    override_path: Option<&OsStr>,
    path_env: Option<&OsStr>,
) -> io::Result<PathBuf> {
    resolve_vfkit_with_fallback(override_path, path_env, Path::new(DEFAULT_VFKIT_EXECUTABLE))
}

#[cfg(any(test, target_os = "macos"))]
fn resolve_vfkit_with_fallback(
    override_path: Option<&OsStr>,
    path_env: Option<&OsStr>,
    fallback: &Path,
) -> io::Result<PathBuf> {
    if let Some(override_path) = override_path {
        if override_path.is_empty() {
            return Err(invalid_input("ANSI_VFKIT must not be empty"));
        }
        return canonical_executable(Path::new(override_path), "ANSI_VFKIT");
    }
    if let Some(path_env) = path_env {
        for directory in env::split_paths(path_env).filter(|d| !d.as_os_str().is_empty()) {
            if let Ok(executable) = canonical_executable(&directory.join("vfkit"), "vfkit") {
                return Ok(executable);
            }
        }
    }
    canonical_executable(fallback, "vfkit").map_err(|_| {
        io_err(
            io::ErrorKind::NotFound,
            "vfkit executable not found; install vfkit or set ANSI_VFKIT",
        )
    })
}

fn canonical_unix_socket(path: &Path) -> io::Result<PathBuf> {
    canonical_unix_socket_named(path, "MINIMAL_VM_9P_SOCKET")
}

fn canonical_unix_socket_named(path: &Path, name: &str) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if !fs::metadata(&path)?.file_type().is_socket() {
        return Err(invalid_input(format!("{name} must be a Unix socket")));
    }
    validate_socket_path(&path)?;
    Ok(path)
}

fn copy_private_executable(source: &Path, destination: &Path) -> io::Result<()> {
    fs::copy(source, destination)?;
    let mut permissions = fs::metadata(destination)?.permissions();
    permissions.set_mode(0o500);
    fs::set_permissions(destination, permissions)
}

fn validate_device_path(path: &Path) -> io::Result<()> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&b',') || bytes.contains(&0) {
        return Err(invalid_input(format!(
            "VM device options cannot encode path {}",
            path.display()
        )));
    }
    Ok(())
}

fn validate_socket_path(path: &Path) -> io::Result<()> {
    let length = path.as_os_str().as_bytes().len();
    if length >= SOCKET_PATH_LIMIT {
        return Err(invalid_input(format!(
            "Unix socket path is {length} bytes; maximum is 103"
        )));
    }
    Ok(())
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

fn create_private_child(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let process = std::process::id();
    for suffix in 0..u16::MAX {
        let candidate = parent.join(format!("{prefix}-{process}-{suffix}"));
        match create_private_directory(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io_err(
        io::ErrorKind::AlreadyExists,
        "could not allocate a private VM directory",
    ))
}

#[cfg(any(test, target_os = "macos"))]
fn prefixed_path(prefix: &str, path: &Path, suffix: &str) -> OsString {
    let mut value = OsString::from(prefix);
    value.push(path);
    value.push(suffix);
    value
}

#[cfg(any(test, target_os = "macos"))]
fn virtio_fs_device(path: &Path, tag: &str) -> OsString {
    prefixed_path("virtio-fs,sharedDir=", path, &format!(",mountTag={tag}"))
}

#[cfg(any(test, target_os = "macos"))]
fn virtio_vsock_device(port: u32, socket: &Path) -> OsString {
    prefixed_path(&format!("virtio-vsock,port={port},socketURL="), socket, "")
}

#[cfg(any(test, target_os = "macos"))]
fn vfkit_linux_arguments(
    resources: VmResources,
    kernel: &Path,
    initrd: &Path,
    cmdline: &str,
    devices: impl IntoIterator<Item = OsString>,
) -> Vec<OsString> {
    let mut bootloader = OsString::from("linux,kernel=");
    bootloader.push(kernel);
    bootloader.push(",initrd=");
    bootloader.push(initrd);
    bootloader.push(",cmdline=");
    bootloader.push(cmdline);
    let mut args = vec![
        "--cpus".into(),
        resources.cpus.to_string().into(),
        "--memory".into(),
        resources.memory_mib.to_string().into(),
        "--bootloader".into(),
        bootloader,
    ];
    for device in devices {
        args.push("--device".into());
        args.push(device);
    }
    args.extend([
        "--device".into(),
        "virtio-rng".into(),
        "--log-level".into(),
        "error".into(),
    ]);
    args
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn vfkit_arguments(inputs: &VmInputs, session: &SessionPaths) -> Vec<OsString> {
    let AgentUid(uid) = inputs.agent_uid;
    let cmdline = format!("console=hvc0 rdinit=/init ansi.uid={uid}");
    let mut devices = vec![
        prefixed_path("virtio-blk,path=", &inputs.oci_rootfs, ",readonly"),
        virtio_fs_device(&inputs.workspace, WORKSPACE_MOUNT_TAG),
        virtio_fs_device(&session.runtime, RUNTIME_MOUNT_TAG),
        virtio_vsock_device(EXECUTOR_PORT, &session.socket),
        virtio_vsock_device(NINE_P_PORT, &session.nine_p_socket),
    ];
    if let Some(llm_proxy_socket) = &session.llm_proxy_socket {
        devices.push(virtio_vsock_device(LLM_PROXY_PORT, llm_proxy_socket));
    }
    vfkit_linux_arguments(
        inputs.resources,
        &inputs.kernel,
        &inputs.initrd,
        &cmdline,
        devices,
    )
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn oci_preparation_vfkit_arguments(
    inputs: &OciPreparationInputs,
    preparation: &OciPreparationPaths,
    resources: VmResources,
) -> Vec<OsString> {
    let AgentUid(uid) = inputs.agent_uid;
    let cmdline = format!("console=hvc0 rdinit=/init ansi.mode=prepare-oci ansi.uid={uid}");
    let mut devices = Vec::new();
    if inputs.needs_network() {
        devices.push("virtio-net,nat".into());
    }
    devices.extend([
        prefixed_path("virtio-blk,path=", &preparation.oci_disk, ""),
        virtio_fs_device(&inputs.oci_dir, OCI_MOUNT_TAG),
        virtio_fs_device(&preparation.completion, PREPARATION_MOUNT_TAG),
        prefixed_path("virtio-serial,logFilePath=", &preparation.console_log, ""),
    ]);
    vfkit_linux_arguments(resources, &inputs.kernel, &inputs.initrd, &cmdline, devices)
}

#[cfg(target_os = "macos")]
fn build_vfkit_command(arguments: Vec<OsString>) -> io::Result<Command> {
    let mut command = Command::new(resolve_vfkit_executable()?);
    command
        .env_clear()
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Ok(command)
}

#[cfg(target_os = "macos")]
pub(crate) fn vfkit_command(inputs: &VmInputs, session: &SessionPaths) -> io::Result<Command> {
    build_vfkit_command(vfkit_arguments(inputs, session))
}

#[cfg(target_os = "macos")]
pub(crate) fn oci_preparation_vfkit_command(
    inputs: &OciPreparationInputs,
    preparation: &OciPreparationPaths,
) -> io::Result<Command> {
    let resources = VmResources::from_environment()?;
    build_vfkit_command(oci_preparation_vfkit_arguments(
        inputs,
        preparation,
        resources,
    ))
}

pub(crate) async fn launch_command(
    inputs: &VmInputs,
    session: &SessionPaths,
) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    return crate::qemu::session_command(inputs, session).await;
    #[cfg(target_os = "macos")]
    vfkit_command(inputs, session)
}

pub(crate) async fn oci_preparation_launch_command(
    inputs: &OciPreparationInputs,
    paths: &OciPreparationPaths,
) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    return crate::qemu::oci_preparation_command(inputs, paths).await;
    #[cfg(target_os = "macos")]
    oci_preparation_vfkit_command(inputs, paths)
}

#[cfg(test)]
mod tests;
