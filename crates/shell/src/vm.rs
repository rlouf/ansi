//! Everything a VM launch needs before it starts: validated inputs, private
//! directories and disk clones, cloud-init data and the launch command, kept
//! apart from the controller that runs them.

#[cfg(any(test, target_os = "macos"))]
use crate::{EXECUTOR_PORT, NINE_P_PORT};
use crate::{GUEST_ACTOR_ROOT, GUEST_TOOLSET_ROOT, GUEST_WORKSPACE_ROOT};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

#[cfg(any(test, target_os = "macos"))]
const DEFAULT_VFKIT_EXECUTABLE: &str = "/opt/homebrew/bin/vfkit";
const COPY_EXECUTABLE: &str = "/bin/cp";
const WORKSPACE_MOUNT_TAG: &str = "workspace";
const RUNTIME_MOUNT_TAG: &str = "runtime";
const PREPARATION_MOUNT_TAG: &str = "preparation";
const SOCKET_PATH_LIMIT: usize = 104;
const GUEST_EXECUTOR: &str = "/run/agent-runtime/executor";
const GUEST_NINE_P_DIRECTORY: &str = "/run/agent-9p";
const GUEST_NINE_P_SOCKET: &str = "/run/agent-9p/9p.sock";
const GUEST_PREPARATION_MOUNT: &str = "/run/image-preparation";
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
pub(crate) struct AgentUid(u32);

#[derive(Debug)]
pub(crate) struct VmInputs {
    pub(crate) image: PathBuf,
    pub(crate) executor: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) nine_p_socket: PathBuf,
    pub(crate) agent_uid: AgentUid,
    pub(crate) resources: VmResources,
}

impl VmInputs {
    pub(crate) fn from_environment(workspace: PathBuf) -> io::Result<Self> {
        let image = required_path("MINIMAL_VM_IMAGE")?;
        let executor = required_path("MINIMAL_VM_EXECUTOR")?;
        let nine_p_socket = required_path("MINIMAL_VM_9P_SOCKET")?;
        let resources = VmResources::from_environment()?;
        let agent_uid = AgentUid(nix::unistd::geteuid().as_raw());
        let mut inputs = Self::for_agent(image, executor, workspace, nine_p_socket, agent_uid)?;
        inputs.resources = resources;
        Ok(inputs)
    }

    /// Validates the inputs for a controller running as `agent_uid`, which
    /// must not be root.
    fn for_agent(
        image: PathBuf,
        executor: PathBuf,
        workspace: PathBuf,
        nine_p_socket: PathBuf,
        agent_uid: AgentUid,
    ) -> io::Result<Self> {
        let image = canonical_regular_file(&image, "VM image")?;
        require_raw_extension(&image, "MINIMAL_VM_IMAGE")?;
        validate_device_path(&image)?;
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
            image,
            executor,
            workspace,
            nine_p_socket,
            agent_uid,
            resources: VmResources::default(),
        })
    }
}

#[derive(Debug)]
pub(crate) struct PreparationInputs {
    pub(crate) source: PathBuf,
    pub(crate) destination: PathBuf,
}

impl PreparationInputs {
    pub(crate) fn new(source: PathBuf, destination: PathBuf) -> io::Result<Self> {
        let source = canonical_regular_file(&source, "official VM image")?;
        require_raw_extension(&source, "official VM image")?;
        validate_device_path(&source)?;
        require_raw_extension(&destination, "prepared VM image")?;
        let file_name = destination
            .file_name()
            .ok_or_else(|| invalid_input("prepared VM image must have a file name"))?;
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        if !parent.is_dir() {
            return Err(invalid_input(
                "prepared VM image parent must be a directory",
            ));
        }
        let destination = parent.join(file_name);
        validate_device_path(&destination)?;
        if source == destination {
            return Err(invalid_input(
                "official and prepared VM images must be different paths",
            ));
        }
        match fs::symlink_metadata(&destination) {
            Ok(_) => {
                return Err(io_err(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "prepared VM image already exists: {}",
                        destination.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            source,
            destination,
        })
    }
}

#[derive(Debug)]
pub(crate) struct SessionPaths {
    pub(crate) root: PathBuf,
    pub(crate) disk: PathBuf,
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) efi: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) nine_p_socket: PathBuf,
    pub(crate) runtime: PathBuf,
    pub(crate) executor: PathBuf,
    pub(crate) user_data: PathBuf,
    pub(crate) meta_data: PathBuf,
}

impl SessionPaths {
    pub(crate) fn create(inputs: &VmInputs) -> io::Result<Self> {
        let parent = std::env::temp_dir().canonicalize()?;
        let root = create_private_child(&parent, "ansi-shell-vm")?;

        let paths = Self::from_root(root);
        if let Err(error) = paths.initialize(inputs) {
            let _cleanup = fs::remove_dir_all(&paths.root);
            return Err(error);
        }
        Ok(paths)
    }

    fn from_root(root: PathBuf) -> Self {
        let runtime = root.join("runtime");
        Self {
            disk: root.join("root.raw"),
            #[cfg(any(test, target_os = "macos"))]
            efi: root.join("efi-variable-store"),
            socket: root.join("executor.sock"),
            nine_p_socket: root.join("9p.sock"),
            executor: runtime.join("executor"),
            user_data: root.join("user-data"),
            meta_data: root.join("meta-data"),
            root,
            runtime,
        }
    }

    fn initialize(&self, inputs: &VmInputs) -> io::Result<()> {
        validate_socket_path(&self.socket)?;
        validate_socket_path(&self.nine_p_socket)?;
        create_private_directory(&self.runtime)?;
        copy_private_executable(&inputs.executor, &self.executor)?;
        fs::write(self.runtime.join("call"), include_str!("call.sh"))?;
        fs::write(self.runtime.join("context"), include_str!("context.sh"))?;
        fs::write(self.runtime.join("toolset.sh"), include_str!("toolset.sh"))?;
        fs::write(&self.user_data, cloud_init_user_data(inputs.agent_uid))?;
        write_meta_data(&self.root, &self.meta_data, "agent-vm")
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(self.root)
    }
}

#[derive(Debug)]
pub(crate) struct PreparationPaths {
    pub(crate) root: PathBuf,
    pub(crate) disk: PathBuf,
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) efi: PathBuf,
    pub(crate) completion: PathBuf,
    pub(crate) marker: PathBuf,
    pub(crate) user_data: PathBuf,
    pub(crate) meta_data: PathBuf,
}

impl PreparationPaths {
    pub(crate) fn create(inputs: &PreparationInputs) -> io::Result<Self> {
        let parent = inputs
            .destination
            .parent()
            .ok_or_else(|| invalid_input("prepared VM image has no parent directory"))?;
        let root = create_private_child(parent, ".ansi-shell-prepare")?;
        let paths = Self::from_root(root);
        if let Err(error) = paths.initialize() {
            let _cleanup = fs::remove_dir_all(&paths.root);
            return Err(error);
        }
        Ok(paths)
    }

    fn from_root(root: PathBuf) -> Self {
        let completion = root.join("completion");
        Self {
            disk: root.join("root.raw"),
            #[cfg(any(test, target_os = "macos"))]
            efi: root.join("efi-variable-store"),
            marker: completion.join("complete"),
            user_data: root.join("user-data"),
            meta_data: root.join("meta-data"),
            root,
            completion,
        }
    }

    fn initialize(&self) -> io::Result<()> {
        create_private_directory(&self.completion)?;
        fs::write(&self.user_data, preparation_user_data())?;
        write_meta_data(&self.root, &self.meta_data, "image-preparation")
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(self.root)
    }
}

fn write_meta_data(root: &Path, destination: &Path, hostname: &str) -> io::Result<()> {
    let instance = root
        .file_name()
        .ok_or_else(|| io::Error::other("VM directory has no name"))?;
    let mut metadata = OsString::from("instance-id: ");
    metadata.push(instance);
    metadata.push(format!("\nlocal-hostname: {hostname}\n"));
    fs::write(destination, metadata.as_bytes())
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

#[cfg(any(test, target_os = "macos"))]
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
    let path = path.canonicalize()?;
    if !fs::metadata(&path)?.file_type().is_socket() {
        return Err(invalid_input("MINIMAL_VM_9P_SOCKET must be a Unix socket"));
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

#[derive(Clone, Copy)]
enum Backend {
    Vfkit,
    Qemu,
}

fn backend() -> Backend {
    if cfg!(target_os = "linux") {
        Backend::Qemu
    } else {
        Backend::Vfkit
    }
}

fn mount_command(backend: Backend, tag: &str, destination: &str, read_only: bool) -> String {
    match backend {
        Backend::Vfkit => format!(
            "mount -t virtiofs {}{tag} {destination}",
            if read_only { "-o ro " } else { "" }
        ),
        Backend::Qemu => format!(
            "mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,{} {tag} {destination}",
            if read_only { "ro" } else { "rw" }
        ),
    }
}

fn cloud_init_user_data(uid: AgentUid) -> String {
    cloud_init_for(uid, backend())
}

fn cloud_init_for(uid: AgentUid, backend: Backend) -> String {
    let AgentUid(uid) = uid;
    let workspace_mount = mount_command(backend, WORKSPACE_MOUNT_TAG, GUEST_WORKSPACE_ROOT, false);
    let runtime_mount = mount_command(backend, RUNTIME_MOUNT_TAG, "/run/agent-runtime", true);
    let (devices, adapter, executor) = match backend {
        Backend::Vfkit => (
            String::new(),
            format!("{GUEST_EXECUTOR} --guest-9p-adapter {GUEST_NINE_P_SOCKET}"),
            format!("{GUEST_EXECUTOR} --guest"),
        ),
        Backend::Qemu => (
            "chown agent:agent /dev/virtio-ports/ansi-executor /dev/virtio-ports/ansi-9p"
                .to_owned(),
            format!(
                "/usr/bin/socat UNIX-LISTEN:{GUEST_NINE_P_SOCKET} FILE:/dev/virtio-ports/ansi-9p"
            ),
            format!(
                "{GUEST_EXECUTOR} --guest-stdio < /dev/virtio-ports/ansi-executor > /dev/virtio-ports/ansi-executor"
            ),
        ),
    };
    format!(
        r#"#cloud-config
users:
  - name: agent
    uid: {uid}
    lock_passwd: true
    shell: /bin/bash
ssh_pwauth: false
disable_root: true
runcmd:
  - |
      set -eu
      mkdir -p /workspace {GUEST_WORKSPACE_ROOT} /run/agent-runtime {GUEST_ACTOR_ROOT} /agent
      install -d -o agent -g agent -m 0700 {GUEST_NINE_P_DIRECTORY}
      {workspace_mount}
      {runtime_mount}
      {devices}
      /bin/bash /run/agent-runtime/toolset.sh {GUEST_TOOLSET_ROOT} {uid}
      setpriv --reuid=agent --regid=agent --init-groups --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all env -i PATH=/usr/local/bin:/usr/bin:/bin {adapter} &
      adapter_pid=$!
      trap 'kill "$adapter_pid" 2>/dev/null || true' EXIT
      attempts=0
      while [ ! -S {GUEST_NINE_P_SOCKET} ]; do
        kill -0 "$adapter_pid"
        attempts=$((attempts + 1))
        [ "$attempts" -lt 200 ]
        sleep 0.05
      done
      modprobe 9pnet_fd
      modprobe 9p
      mount -t 9p -o version=9p2000.L,trans=unix,rw,cache=none,nodev,nosuid,noexec {GUEST_NINE_P_SOCKET} {GUEST_ACTOR_ROOT}
      trap - EXIT
      cd /
      exec setpriv --reuid=agent --regid=agent --init-groups --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all env -i HOME=/home/agent HISTFILE=/dev/null PATH=/usr/local/bin:/usr/bin:/bin SHELL=/bin/bash TMPDIR=/tmp {executor}
"#
    )
}

fn preparation_user_data() -> String {
    preparation_user_data_for(backend(), std::env::consts::ARCH)
}

fn preparation_user_data_for(backend: Backend, architecture: &str) -> String {
    let mount = mount_command(
        backend,
        PREPARATION_MOUNT_TAG,
        GUEST_PREPARATION_MOUNT,
        false,
    );
    let (architecture, checksum) = if architecture == "x86_64" {
        (
            "x86_64",
            "f8ac830881339d1edee6b2652f54798c0f4da5a827f2db38a08ee31117783ce8",
        )
    } else {
        (
            "aarch64",
            "b39cfbc58da4b869a88b8a4bc57bd5deb0d24541e704cf7c257da7b53ec81c8f",
        )
    };
    format!(
        r#"#cloud-config
runcmd:
  - |
      set -eu
      systemctl mask systemd-networkd-wait-online.service
      export DEBIAN_FRONTEND=noninteractive
      apt-get update
      apt-get install --yes --no-install-recommends bubblewrap git jq ripgrep fd-find curl ca-certificates unzip socat python3 python3-venv python3-pip patch build-essential pkg-config
      install -d /usr/local/bin
      ln -sf /usr/bin/fdfind /usr/local/bin/fd
      curl --fail --location --retry 3 https://github.com/ast-grep/ast-grep/releases/download/0.45.3/app-{architecture}-unknown-linux-gnu.zip -o /tmp/ast-grep.zip
      printf '%s  %s\n' {checksum} /tmp/ast-grep.zip | sha256sum -c -
      unzip -p /tmp/ast-grep.zip ast-grep > /usr/local/bin/ast-grep
      chmod 0755 /usr/local/bin/ast-grep
      ln -sf /usr/local/bin/ast-grep /usr/local/bin/sg
      rm /tmp/ast-grep.zip
      /usr/bin/bwrap --version
      git --version
      jq --version
      rg --version
      /usr/local/bin/fd --version
      /usr/local/bin/ast-grep --version
      apt-get clean
      find /var/lib/apt/lists -mindepth 1 -delete
      mkdir -p {GUEST_PREPARATION_MOUNT}
      {mount}
      printf 'prepared\n' > {GUEST_PREPARATION_MOUNT}/complete
      sync
      systemctl poweroff
"#
    )
}

#[cfg(any(test, target_os = "macos"))]
fn prefixed_path(prefix: &str, path: &Path, suffix: &str) -> OsString {
    let mut value = OsString::from(prefix);
    value.push(path);
    value.push(suffix);
    value
}

async fn clone_raw_disk(source: &Path, destination: &Path, label: &str) -> io::Result<()> {
    let status = Command::new(COPY_EXECUTABLE)
        .args(if cfg!(target_os = "linux") {
            &["--reflink=auto", "--sparse=always"][..]
        } else {
            &["-c"][..]
        })
        .arg(source)
        .arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        return Err(io::Error::other(format!("{label} failed with {status}")));
    }
    let mut permissions = fs::metadata(destination)?.permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(destination, permissions)
}

pub(crate) async fn clone_disk(inputs: &VmInputs, session: &SessionPaths) -> io::Result<()> {
    clone_raw_disk(&inputs.image, &session.disk, "VM disk clone").await
}

pub(crate) async fn clone_preparation_disk(
    inputs: &PreparationInputs,
    preparation: &PreparationPaths,
) -> io::Result<()> {
    clone_raw_disk(&inputs.source, &preparation.disk, "VM preparation clone").await
}

pub(crate) fn publish_prepared_image(
    inputs: &PreparationInputs,
    preparation: &PreparationPaths,
) -> io::Result<()> {
    let marker = fs::read(&preparation.marker)?;
    if marker != PREPARATION_MARKER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "image preparation did not produce its completion marker",
        ));
    }
    let mut permissions = fs::metadata(&preparation.disk)?.permissions();
    permissions.set_mode(0o444);
    fs::set_permissions(&preparation.disk, permissions)?;
    fs::hard_link(&preparation.disk, &inputs.destination)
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
fn vfkit_base_arguments(
    resources: VmResources,
    efi: &Path,
    disk: &Path,
    user_data: &Path,
    meta_data: &Path,
    devices: impl IntoIterator<Item = OsString>,
) -> Vec<OsString> {
    let mut args = vec![
        "--cpus".into(),
        resources.cpus.to_string().into(),
        "--memory".into(),
        resources.memory_mib.to_string().into(),
        "--bootloader".into(),
        prefixed_path("efi,variable-store=", efi, ",create"),
        "--device".into(),
        prefixed_path("virtio-blk,path=", disk, ""),
        "--cloud-init".into(),
        prefixed_path("", user_data, &format!(",{}", meta_data.display())),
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
    vfkit_base_arguments(
        inputs.resources,
        &session.efi,
        &session.disk,
        &session.user_data,
        &session.meta_data,
        [
            virtio_fs_device(&inputs.workspace, WORKSPACE_MOUNT_TAG),
            virtio_fs_device(&session.runtime, RUNTIME_MOUNT_TAG),
            virtio_vsock_device(EXECUTOR_PORT, &session.socket),
            virtio_vsock_device(NINE_P_PORT, &session.nine_p_socket),
        ],
    )
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn preparation_vfkit_arguments(
    preparation: &PreparationPaths,
    resources: VmResources,
) -> Vec<OsString> {
    vfkit_base_arguments(
        resources,
        &preparation.efi,
        &preparation.disk,
        &preparation.user_data,
        &preparation.meta_data,
        [
            "virtio-net,nat".into(),
            virtio_fs_device(&preparation.completion, PREPARATION_MOUNT_TAG),
        ],
    )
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
pub(crate) fn preparation_vfkit_command(preparation: &PreparationPaths) -> io::Result<Command> {
    let resources = VmResources::from_environment()?;
    build_vfkit_command(preparation_vfkit_arguments(preparation, resources))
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

pub(crate) async fn preparation_launch_command(paths: &PreparationPaths) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    return crate::qemu::preparation_command(paths).await;
    #[cfg(target_os = "macos")]
    preparation_vfkit_command(paths)
}

#[cfg(test)]
mod tests;
