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

#[cfg(target_os = "macos")]
const VFKIT_EXECUTABLE: &str = "/opt/homebrew/bin/vfkit";
const COPY_EXECUTABLE: &str = "/bin/cp";
const WORKSPACE_MOUNT_TAG: &str = "workspace";
const RUNTIME_MOUNT_TAG: &str = "runtime";
const PREPARATION_MOUNT_TAG: &str = "preparation";
const SOCKET_PATH_LIMIT: usize = 104;
const GUEST_EXECUTOR: &str = "/run/agent-runtime/executor";
const GUEST_NINE_P_DIRECTORY: &str = "/run/agent-9p";
const GUEST_NINE_P_SOCKET: &str = "/run/agent-9p/9p.sock";
const GUEST_PREPARATION_MOUNT: &str = "/run/image-preparation";
pub(crate) const VM_CPUS: &str = "1";
pub(crate) const VM_MEMORY_MIB: &str = "1024";
const PREPARATION_MARKER: &[u8] = b"prepared\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct AgentUid(u32);

#[derive(Debug)]
pub(crate) struct VmInputs {
    pub(crate) image: PathBuf,
    pub(crate) executor: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) nine_p_socket: PathBuf,
    pub(crate) agent_uid: AgentUid,
}

impl VmInputs {
    pub(crate) fn from_environment(workspace: PathBuf) -> io::Result<Self> {
        let image = required_path("MINIMAL_VM_IMAGE")?;
        let executor = required_path("MINIMAL_VM_EXECUTOR")?;
        let nine_p_socket = required_path("MINIMAL_VM_9P_SOCKET")?;
        Self::new(image, executor, workspace, nine_p_socket)
    }

    fn new(
        image: PathBuf,
        executor: PathBuf,
        workspace: PathBuf,
        nine_p_socket: PathBuf,
    ) -> io::Result<Self> {
        let agent_uid = AgentUid(nix::unistd::geteuid().as_raw());
        Self::for_agent(image, executor, workspace, nine_p_socket, agent_uid)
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
        if image.extension() != Some(OsStr::new("raw")) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "MINIMAL_VM_IMAGE must be a raw disk image",
            ));
        }
        validate_device_path(&image)?;

        let executor = canonical_executable(&executor, "MINIMAL_VM_EXECUTOR")?;

        let workspace = workspace.canonicalize()?;
        if !workspace.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "workspace must be a directory",
            ));
        }
        validate_device_path(&workspace)?;
        if agent_uid == AgentUid(0) {
            return Err(io::Error::new(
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
        let Some(file_name) = destination.file_name() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepared VM image must have a file name",
            ));
        };
        let parent = destination.parent().unwrap_or_else(|| Path::new("."));
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let parent = parent.canonicalize()?;
        if !parent.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepared VM image parent must be a directory",
            ));
        }
        let destination = parent.join(file_name);
        validate_device_path(&destination)?;
        if source == destination {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "official and prepared VM images must be different paths",
            ));
        }
        match fs::symlink_metadata(&destination) {
            Ok(_metadata) => {
                return Err(io::Error::new(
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
        fs::write(self.runtime.join("toolset.sh"), include_str!("toolset.sh"))?;
        fs::write(&self.user_data, cloud_init_user_data(inputs.agent_uid))?;
        let instance = self
            .root
            .file_name()
            .ok_or_else(|| io::Error::other("session directory has no name"))?;
        let mut metadata = OsString::from("instance-id: ");
        metadata.push(instance);
        metadata.push("\nlocal-hostname: agent-vm\n");
        fs::write(&self.meta_data, metadata.as_bytes())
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
        let Some(parent) = inputs.destination.parent() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepared VM image has no parent directory",
            ));
        };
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
        let instance = self
            .root
            .file_name()
            .ok_or_else(|| io::Error::other("preparation directory has no name"))?;
        let mut metadata = OsString::from("instance-id: ");
        metadata.push(instance);
        metadata.push("\nlocal-hostname: image-preparation\n");
        fs::write(&self.meta_data, metadata.as_bytes())
    }

    pub(crate) fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(self.root)
    }
}

fn required_path(name: &str) -> io::Result<PathBuf> {
    let Some(value) = env::var_os(name) else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} is not set"),
        ));
    };
    Ok(PathBuf::from(value))
}

fn canonical_regular_file(path: &Path, description: &str) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{description} must be a regular file"),
        ));
    }
    Ok(path)
}

fn require_raw_extension(path: &Path, description: &str) -> io::Result<()> {
    if path.extension() == Some(OsStr::new("raw")) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{description} must be a raw disk image"),
    ))
}

fn canonical_executable(path: &Path, environment_name: &str) -> io::Result<PathBuf> {
    let path = canonical_regular_file(path, environment_name)?;
    let mode = fs::metadata(&path)?.permissions().mode();
    if mode & 0o111 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{environment_name} must be executable"),
        ));
    }
    Ok(path)
}

fn canonical_unix_socket(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if !fs::metadata(&path)?.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "MINIMAL_VM_9P_SOCKET must be a Unix socket",
        ));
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
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("VM device options cannot encode path {}", path.display()),
        ));
    }
    Ok(())
}

fn validate_socket_path(path: &Path) -> io::Result<()> {
    let length = path.as_os_str().as_bytes().len();
    if length >= SOCKET_PATH_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unix socket path is {length} bytes; maximum is 103"),
        ));
    }
    Ok(())
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)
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
    Err(io::Error::new(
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
      /bin/bash /run/agent-runtime/toolset.sh {GUEST_TOOLSET_ROOT}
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
      apt-get install --yes --no-install-recommends bubblewrap jq ripgrep fd-find curl ca-certificates unzip socat
      install -d /usr/local/bin
      ln -sf /usr/bin/fdfind /usr/local/bin/fd
      curl --fail --location --retry 3 https://github.com/ast-grep/ast-grep/releases/download/0.45.3/app-{architecture}-unknown-linux-gnu.zip -o /tmp/ast-grep.zip
      printf '%s  %s\n' {checksum} /tmp/ast-grep.zip | sha256sum -c -
      unzip -p /tmp/ast-grep.zip ast-grep > /usr/local/bin/ast-grep
      chmod 0755 /usr/local/bin/ast-grep
      ln -sf /usr/local/bin/ast-grep /usr/local/bin/sg
      rm /tmp/ast-grep.zip
      /usr/bin/bwrap --version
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

pub(crate) fn clone_command(inputs: &VmInputs, session: &SessionPaths) -> Command {
    let mut command = Command::new(COPY_EXECUTABLE);
    command
        .args(if cfg!(target_os = "linux") {
            vec!["--reflink=auto", "--sparse=always"]
        } else {
            vec!["-c"]
        })
        .arg(&inputs.image)
        .arg(&session.disk)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

pub(crate) async fn clone_disk(inputs: &VmInputs, session: &SessionPaths) -> io::Result<()> {
    let status = clone_command(inputs, session).status().await?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "VM disk clone failed with {status}"
        )));
    }
    let mut permissions = fs::metadata(&session.disk)?.permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(&session.disk, permissions)
}

pub(crate) async fn clone_preparation_disk(
    inputs: &PreparationInputs,
    preparation: &PreparationPaths,
) -> io::Result<()> {
    let mut command = Command::new(COPY_EXECUTABLE);
    let status = command
        .args(if cfg!(target_os = "linux") {
            vec!["--reflink=auto", "--sparse=always"]
        } else {
            vec!["-c"]
        })
        .arg(&inputs.source)
        .arg(&preparation.disk)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .await?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "VM preparation clone failed with {status}"
        )));
    }
    let mut permissions = fs::metadata(&preparation.disk)?.permissions();
    permissions.set_mode(0o600);
    fs::set_permissions(&preparation.disk, permissions)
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
pub(crate) fn vfkit_arguments(inputs: &VmInputs, session: &SessionPaths) -> Vec<OsString> {
    vec![
        "--cpus".into(),
        VM_CPUS.into(),
        "--memory".into(),
        VM_MEMORY_MIB.into(),
        "--bootloader".into(),
        prefixed_path("efi,variable-store=", &session.efi, ",create"),
        "--device".into(),
        prefixed_path("virtio-blk,path=", &session.disk, ""),
        "--cloud-init".into(),
        prefixed_path(
            "",
            &session.user_data,
            &format!(",{}", session.meta_data.display()),
        ),
        "--device".into(),
        prefixed_path(
            "virtio-fs,sharedDir=",
            &inputs.workspace,
            &format!(",mountTag={WORKSPACE_MOUNT_TAG}"),
        ),
        "--device".into(),
        prefixed_path(
            "virtio-fs,sharedDir=",
            &session.runtime,
            &format!(",mountTag={RUNTIME_MOUNT_TAG}"),
        ),
        "--device".into(),
        prefixed_path(
            &format!("virtio-vsock,port={EXECUTOR_PORT},socketURL="),
            &session.socket,
            "",
        ),
        "--device".into(),
        prefixed_path(
            &format!("virtio-vsock,port={NINE_P_PORT},socketURL="),
            &session.nine_p_socket,
            "",
        ),
        "--device".into(),
        "virtio-rng".into(),
        "--log-level".into(),
        "error".into(),
    ]
}

#[cfg(target_os = "macos")]
pub(crate) fn vfkit_command(inputs: &VmInputs, session: &SessionPaths) -> Command {
    let mut command = Command::new(VFKIT_EXECUTABLE);
    command
        .env_clear()
        .args(vfkit_arguments(inputs, session))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    command
}

#[cfg(any(test, target_os = "macos"))]
pub(crate) fn preparation_vfkit_arguments(preparation: &PreparationPaths) -> Vec<OsString> {
    vec![
        "--cpus".into(),
        VM_CPUS.into(),
        "--memory".into(),
        VM_MEMORY_MIB.into(),
        "--bootloader".into(),
        prefixed_path("efi,variable-store=", &preparation.efi, ",create"),
        "--device".into(),
        prefixed_path("virtio-blk,path=", &preparation.disk, ""),
        "--cloud-init".into(),
        prefixed_path(
            "",
            &preparation.user_data,
            &format!(",{}", preparation.meta_data.display()),
        ),
        "--device".into(),
        "virtio-net,nat".into(),
        "--device".into(),
        prefixed_path(
            "virtio-fs,sharedDir=",
            &preparation.completion,
            &format!(",mountTag={PREPARATION_MOUNT_TAG}"),
        ),
        "--device".into(),
        "virtio-rng".into(),
        "--log-level".into(),
        "error".into(),
    ]
}

#[cfg(target_os = "macos")]
pub(crate) fn preparation_vfkit_command(preparation: &PreparationPaths) -> Command {
    let mut command = Command::new(VFKIT_EXECUTABLE);
    command
        .env_clear()
        .args(preparation_vfkit_arguments(preparation))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    command
}

pub(crate) async fn launch_command(
    inputs: &VmInputs,
    session: &SessionPaths,
) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    {
        crate::qemu::session_command(inputs, session).await
    }
    #[cfg(target_os = "macos")]
    {
        Ok(vfkit_command(inputs, session))
    }
}

pub(crate) async fn preparation_launch_command(paths: &PreparationPaths) -> io::Result<Command> {
    #[cfg(target_os = "linux")]
    {
        crate::qemu::preparation_command(paths).await
    }
    #[cfg(target_os = "macos")]
    {
        Ok(preparation_vfkit_command(paths))
    }
}

#[cfg(test)]
mod tests;
