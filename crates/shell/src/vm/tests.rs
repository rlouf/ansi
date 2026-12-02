//! Checks VM input validation, private directories, cloud-init data and the
//! generated launch arguments.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn create() -> Self {
        let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "ansi-shell-vm-test-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

/// The uid the tests validate inputs for, so they also run where the test
/// process itself is root.
const AGENT: AgentUid = AgentUid(1000);

fn inputs_for_agent(
    image: PathBuf,
    executor: PathBuf,
    workspace: PathBuf,
    nine_p_socket: PathBuf,
) -> io::Result<VmInputs> {
    VmInputs::for_agent(image, executor, workspace, nine_p_socket, AGENT)
}

fn valid_inputs(root: &Path) -> VmInputs {
    let image = root.join("debian.raw");
    let executor = root.join("executor");
    let workspace = root.join("workspace");
    let nine_p_socket = root.join("service.sock");
    fs::write(&image, b"raw disk").unwrap();
    fs::write(&executor, b"guest executor").unwrap();
    let mut permissions = fs::metadata(&executor).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&executor, permissions).unwrap();
    fs::create_dir(&workspace).unwrap();
    std::os::unix::net::UnixListener::bind(&nine_p_socket).unwrap();
    inputs_for_agent(image, executor, workspace, nine_p_socket).unwrap()
}

fn valid_preparation_inputs(root: &Path) -> PreparationInputs {
    let source = root.join("official.raw");
    let destination = root.join("prepared.raw");
    fs::write(&source, b"official image").unwrap();
    PreparationInputs::new(source, destination).unwrap()
}

#[test]
fn vm_inputs_require_a_raw_file_executable_and_workspace_directory() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());

    assert!(inputs.image.ends_with("debian.raw"));
    assert!(inputs.executor.ends_with("executor"));
    assert!(inputs.workspace.ends_with("workspace"));
    assert!(inputs.nine_p_socket.ends_with("service.sock"));
    assert_ne!(inputs.agent_uid, AgentUid(0));

    let missing = root.path().join("missing");
    assert!(
        inputs_for_agent(
            missing,
            inputs.executor.clone(),
            inputs.workspace.clone(),
            inputs.nine_p_socket.clone()
        )
        .is_err()
    );
    assert!(
        inputs_for_agent(
            inputs.workspace.clone(),
            inputs.executor.clone(),
            inputs.workspace.clone(),
            inputs.nine_p_socket.clone()
        )
        .is_err()
    );
    assert!(
        inputs_for_agent(
            inputs.image.clone(),
            inputs.image.clone(),
            inputs.workspace.clone(),
            inputs.nine_p_socket.clone()
        )
        .is_err()
    );
    assert!(
        inputs_for_agent(
            inputs.image.clone(),
            inputs.executor.clone(),
            inputs.image.clone(),
            inputs.nine_p_socket.clone()
        )
        .is_err()
    );
}

#[test]
fn vm_inputs_require_an_external_nine_p_socket() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let missing = root.path().join("missing.sock");

    let error = inputs_for_agent(
        inputs.image.clone(),
        inputs.executor.clone(),
        inputs.workspace.clone(),
        missing,
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);

    let regular = root.path().join("regular.sock");
    fs::write(&regular, b"not a socket").unwrap();
    let error =
        inputs_for_agent(inputs.image, inputs.executor, inputs.workspace, regular).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn vm_inputs_reject_paths_that_vfkit_cannot_encode() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let workspace = root.path().join("workspace,other");
    fs::create_dir(&workspace).unwrap();

    let result = inputs_for_agent(
        inputs.image,
        inputs.executor,
        workspace,
        inputs.nine_p_socket,
    );

    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn preparation_inputs_require_distinct_raw_paths_and_an_empty_destination() {
    let root = TestDirectory::create();
    let inputs = valid_preparation_inputs(root.path());

    assert!(inputs.source.ends_with("official.raw"));
    assert!(inputs.destination.ends_with("prepared.raw"));

    let missing = root.path().join("missing.raw");
    assert!(PreparationInputs::new(missing, inputs.destination.clone()).is_err());

    let wrong_extension = root.path().join("prepared.img");
    assert!(PreparationInputs::new(inputs.source.clone(), wrong_extension).is_err());

    let missing_parent = root.path().join("missing/prepared.raw");
    assert!(PreparationInputs::new(inputs.source.clone(), missing_parent).is_err());

    fs::write(&inputs.destination, b"existing image").unwrap();
    let error = PreparationInputs::new(inputs.source, inputs.destination).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
}

#[test]
fn cloud_init_runs_the_guest_as_an_unprivileged_user_from_root() {
    let data = cloud_init_for(AgentUid(501), Backend::Vfkit);

    assert!(data.contains("name: agent"));
    assert!(data.contains("uid: 501"));
    assert!(!data.contains("useradd"));
    assert!(data.contains("cd /"));
    assert!(data.contains("setpriv --reuid=agent --regid=agent"));
    assert!(data.contains("--no-new-privs --bounding-set=-all"));
    assert!(data.contains("--inh-caps=-all --ambient-caps=-all env -i"));
    assert!(data.contains("mount -t virtiofs workspace /run/agent-workspaces"));
    assert!(!data.contains("mount -t virtiofs workspace /workspace"));
    assert!(data.contains("mount -t virtiofs -o ro runtime /run/agent-runtime"));
    assert!(data.contains(
        "mkdir -p /workspace /run/agent-workspaces /run/agent-runtime /run/agent-9p-mount /agent"
    ));
    assert!(data.contains("/bin/bash /run/agent-runtime/toolset.sh /opt/ansi-toolset 501"));
    assert!(!data.contains("ln -s /agent/help /help"));
    let toolset = include_str!("../toolset.sh");
    assert!(toolset.contains("for name in help now context self skills tools events agents;"));
    assert!(toolset.contains("/usr/local/bin/call"));
    assert!(toolset.contains("/usr/local/bin/context"));
    assert!(
        !toolset
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .any(|line| line.contains("shadow"))
    );
    assert!(data.contains("modprobe 9pnet_fd"));
    assert!(data.contains("modprobe 9p"));
    assert!(data.contains("--guest-9p-adapter /run/agent-9p/9p.sock"));
    assert!(data.contains(
        "mount -t 9p -o version=9p2000.L,trans=unix,rw,cache=none,nodev,nosuid,noexec /run/agent-9p/9p.sock /run/agent-9p-mount"
    ));
    assert!(!data.contains("trans=unix,ro"));
    assert!(!data.contains("test -f /run/agent-9p-mount/help"));
    assert!(!data.contains("test -f /run/agent-9p-mount/self"));
    assert!(data.contains("/run/agent-runtime/executor --guest"));
    let adapter = data.find("--guest-9p-adapter").unwrap();
    let mount = data.find("mount -t 9p").unwrap();
    let executor = data.rfind("--guest").unwrap();
    assert!(adapter < mount);
    assert!(mount < executor);
    assert!(!data.contains("bwrap --version"));
    assert!(data.contains("ssh_pwauth: false"));
    assert!(!data.contains("sudo"));
}

#[test]
fn qemu_guest_uses_serial_channels_and_preserves_mount_boundaries() {
    let data = cloud_init_for(AgentUid(1000), Backend::Qemu);
    assert!(data.contains("uid: 1000"));
    assert!(
        data.contains("trans=virtio,version=9p2000.L,cache=none,ro runtime /run/agent-runtime")
    );
    assert!(
        data.contains(
            "trans=virtio,version=9p2000.L,cache=none,rw workspace /run/agent-workspaces"
        )
    );
    assert!(
        data.contains("socat UNIX-LISTEN:/run/agent-9p/9p.sock FILE:/dev/virtio-ports/ansi-9p")
    );
    assert!(data.contains(
        "--guest-stdio < /dev/virtio-ports/ansi-executor > /dev/virtio-ports/ansi-executor"
    ));
    assert!(!data.contains("virtiofs"));
    assert!(data.contains("--no-new-privs --bounding-set=-all"));
    let preparation = preparation_user_data_for(Backend::Qemu, "x86_64");
    assert!(preparation.contains("app-x86_64-unknown-linux-gnu.zip"));
    assert!(
        preparation.contains("f8ac830881339d1edee6b2652f54798c0f4da5a827f2db38a08ee31117783ce8")
    );
    assert!(preparation.contains("git"));
    assert!(preparation.contains("git --version"));
    assert!(preparation.contains("python3"));
    assert!(preparation.contains("patch"));
    assert!(preparation.contains("build-essential"));
    assert!(preparation.contains("unzip socat"));
    assert!(preparation.contains("rw preparation /run/image-preparation"));
    assert!(include_str!("../toolset.sh").contains("ln -s usr/bin \"$destination/bin\""));
}

#[test]
fn vfkit_arguments_have_no_network_device_and_two_vsock_channels() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let session = SessionPaths::create(&inputs).unwrap();
    let arguments = vfkit_arguments(&inputs, &session);
    let workspace = format!(
        "virtio-fs,sharedDir={},mountTag=workspace",
        inputs.workspace.display()
    );
    let mut has_efi = false;
    let mut has_workspace = false;
    let mut executor_vsock = false;
    let mut nine_p_vsock = false;
    let mut has_network = false;
    let mut has_serial = false;
    let mut has_pid_file = false;
    let mut cloud_init = None;
    for (index, argument) in arguments.iter().enumerate() {
        let argument = argument.to_string_lossy();
        if argument == "--cloud-init" {
            cloud_init = arguments.get(index + 1);
        }
        if argument.starts_with("efi,variable-store=") {
            has_efi = true;
        }
        if argument == workspace {
            has_workspace = true;
        }
        if argument.starts_with("virtio-vsock,port=1024,") {
            executor_vsock = true;
        }
        if argument.starts_with("virtio-vsock,port=1025,") {
            nine_p_vsock = true;
            assert_eq!(
                argument,
                format!(
                    "virtio-vsock,port=1025,socketURL={}",
                    session.nine_p_socket.display()
                )
            );
        }
        if argument.starts_with("virtio-net") {
            has_network = true;
        }
        if argument.starts_with("virtio-serial") {
            has_serial = true;
        }
        if argument == "--pidfile" {
            has_pid_file = true;
        }
    }

    assert_eq!(&arguments[..4], ["--cpus", "4", "--memory", "4096"]);
    assert!(has_efi);
    assert!(has_workspace);
    assert!(executor_vsock);
    assert!(nine_p_vsock);
    assert!(!has_network);
    assert!(!has_serial);
    assert!(!has_pid_file);
    let expected_cloud_init = OsString::from(format!(
        "{},{}",
        session.user_data.display(),
        session.meta_data.display()
    ));
    assert_eq!(cloud_init, Some(&expected_cloud_init));
    assert_ne!(WORKSPACE_MOUNT_TAG, RUNTIME_MOUNT_TAG);
    session.remove().unwrap();
}

#[test]
fn preparation_uses_one_temporary_network_and_no_agent_devices() {
    let root = TestDirectory::create();
    let inputs = valid_preparation_inputs(root.path());
    let preparation = PreparationPaths::create(&inputs).unwrap();
    let arguments = preparation_vfkit_arguments(&preparation, VmResources::default());
    let data = preparation_user_data_for(Backend::Vfkit, "aarch64");

    assert!(data.contains("systemctl mask systemd-networkd-wait-online.service"));
    assert!(data.contains("apt-get update"));
    assert!(data.contains("apt-get install --yes --no-install-recommends bubblewrap git"));
    assert!(data.contains("/usr/bin/bwrap --version"));
    assert!(data.contains("git --version"));
    assert!(data.contains("apt-get clean"));
    assert!(data.contains("find /var/lib/apt/lists -mindepth 1 -delete"));
    assert!(data.contains("mount -t virtiofs preparation /run/image-preparation"));
    assert!(data.contains("printf 'prepared\\n' > /run/image-preparation/complete"));
    let update = data.find("apt-get update").unwrap();
    let install = data.find("apt-get install").unwrap();
    let validate = data.find("/usr/bin/bwrap --version").unwrap();
    let clean = data.find("apt-get clean").unwrap();
    let marker = data.find("/run/image-preparation/complete").unwrap();
    let poweroff = data.find("systemctl poweroff").unwrap();
    assert!(update < install);
    assert!(install < validate);
    assert!(validate < clean);
    assert!(clean < marker);
    assert!(marker < poweroff);

    let mut has_network = false;
    let mut has_preparation = false;
    let mut has_agent_device = false;
    let mut has_serial = false;
    let mut has_pid_file = false;
    for argument in &arguments {
        let argument = argument.to_string_lossy();
        if argument == "virtio-net,nat" {
            has_network = true;
        }
        if argument.contains("mountTag=preparation") {
            has_preparation = true;
        }
        if argument.contains("mountTag=workspace")
            || argument.contains("mountTag=runtime")
            || argument.starts_with("virtio-vsock")
        {
            has_agent_device = true;
        }
        if argument.starts_with("virtio-serial") {
            has_serial = true;
        }
        if argument == "--pidfile" {
            has_pid_file = true;
        }
    }

    assert!(has_network);
    assert!(has_preparation);
    assert!(!has_agent_device);
    assert!(!has_serial);
    assert!(!has_pid_file);
    preparation.remove().unwrap();
}

#[test]
fn prepared_image_publication_is_read_only_and_never_overwrites() {
    let root = TestDirectory::create();
    let inputs = valid_preparation_inputs(root.path());
    let preparation = PreparationPaths::create(&inputs).unwrap();
    fs::write(&preparation.disk, b"prepared image").unwrap();
    fs::write(&preparation.marker, PREPARATION_MARKER).unwrap();

    publish_prepared_image(&inputs, &preparation).unwrap();

    assert_eq!(fs::read(&inputs.destination).unwrap(), b"prepared image");
    let mode = fs::metadata(&inputs.destination)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o444);
    preparation.remove().unwrap();

    let root = TestDirectory::create();
    let inputs = valid_preparation_inputs(root.path());
    let preparation = PreparationPaths::create(&inputs).unwrap();
    fs::write(&preparation.disk, b"prepared image").unwrap();
    fs::write(&preparation.marker, PREPARATION_MARKER).unwrap();
    fs::write(&inputs.destination, b"existing image").unwrap();

    let error = publish_prepared_image(&inputs, &preparation).unwrap_err();

    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&inputs.destination).unwrap(), b"existing image");
    preparation.remove().unwrap();
}

#[test]
fn session_directory_is_private_and_uses_a_safe_socket_path() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let session = SessionPaths::create(&inputs).unwrap();
    let mode = fs::metadata(&session.root).unwrap().permissions().mode() & 0o777;

    assert_eq!(mode, 0o700);
    assert!(validate_socket_path(&session.socket).is_ok());
    assert!(validate_socket_path(&session.nine_p_socket).is_ok());
    assert_ne!(session.socket, session.nine_p_socket);
    assert_eq!(fs::read(&session.executor).unwrap(), b"guest executor");
    assert!(!session.runtime.join("bwrap").exists());
    let nine_p_socket = inputs.nine_p_socket.clone();
    session.remove().unwrap();
    assert!(nine_p_socket.exists());
}

#[tokio::test]
async fn disk_clone_is_private_and_does_not_modify_the_base() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let session = SessionPaths::create(&inputs).unwrap();

    clone_disk(&inputs, &session).await.unwrap();
    fs::write(&session.disk, b"session changes").unwrap();

    let mode = fs::metadata(&session.disk).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(fs::read(&inputs.image).unwrap(), b"raw disk");
    session.remove().unwrap();
}

#[test]
fn vm_inputs_refuse_a_root_controller() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let error = VmInputs::for_agent(
        inputs.image,
        inputs.executor,
        inputs.workspace,
        inputs.nine_p_socket,
        AgentUid(0),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn resolve_vfkit_prefers_override_then_path_then_fallback() {
    let root = TestDirectory::create();
    let make_exec = |name: &str| {
        let path = root.path().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, b"#!/bin/sh\n").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path.canonicalize().unwrap()
    };
    let override_bin = make_exec("override/vfkit");
    let path_bin = make_exec("path-dir/vfkit");
    let fallback_bin = make_exec("fallback/vfkit");
    let non_exec = root.path().join("non-exec/vfkit");
    fs::create_dir_all(non_exec.parent().unwrap()).unwrap();
    fs::write(&non_exec, b"not executable").unwrap();
    let mut perms = fs::metadata(&non_exec).unwrap().permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&non_exec, perms).unwrap();

    let path_env =
        env::join_paths([non_exec.parent().unwrap(), path_bin.parent().unwrap()]).unwrap();

    assert_eq!(
        resolve_vfkit_with_fallback(
            Some(override_bin.as_os_str()),
            Some(path_env.as_os_str()),
            &fallback_bin
        )
        .unwrap(),
        override_bin
    );
    assert_eq!(
        resolve_vfkit_from(Some(override_bin.as_os_str()), Some(path_env.as_os_str())).unwrap(),
        override_bin
    );

    assert_eq!(
        resolve_vfkit_with_fallback(None, Some(path_env.as_os_str()), &fallback_bin).unwrap(),
        path_bin
    );
    assert_eq!(
        resolve_vfkit_from(None, Some(path_env.as_os_str())).unwrap(),
        path_bin
    );

    let empty_dir = root.path().join("empty");
    fs::create_dir(&empty_dir).unwrap();
    assert_eq!(
        resolve_vfkit_with_fallback(None, Some(empty_dir.as_os_str()), &fallback_bin).unwrap(),
        fallback_bin
    );

    let missing = root.path().join("missing-vfkit");
    assert_eq!(
        resolve_vfkit_with_fallback(
            Some(missing.as_os_str()),
            Some(path_env.as_os_str()),
            &fallback_bin
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(
        resolve_vfkit_with_fallback(
            Some(non_exec.as_os_str()),
            Some(path_env.as_os_str()),
            &fallback_bin
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        resolve_vfkit_with_fallback(
            Some(OsStr::new("")),
            Some(path_env.as_os_str()),
            &fallback_bin
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        resolve_vfkit_with_fallback(None, Some(empty_dir.as_os_str()), &missing)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn vm_resources_validate_bounds_and_apply_to_vfkit_arguments() {
    assert_eq!(
        VmResources::from_values(None, None).unwrap(),
        VmResources {
            cpus: 4,
            memory_mib: 4096,
        }
    );
    assert_eq!(
        VmResources::from_values(Some(OsStr::new("1")), Some(OsStr::new("256"))).unwrap(),
        VmResources {
            cpus: 1,
            memory_mib: 256,
        }
    );
    assert_eq!(
        VmResources::from_values(Some(OsStr::new("64")), Some(OsStr::new("65536"))).unwrap(),
        VmResources {
            cpus: 64,
            memory_mib: 65536,
        }
    );
    for invalid_cpus in ["", "0", "65", "-1", "two", " 2"] {
        let error = VmResources::from_values(Some(OsStr::new(invalid_cpus)), None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{invalid_cpus}");
    }
    for invalid_memory in ["", "0", "255", "65537", "-1024", "1G"] {
        let error = VmResources::from_values(None, Some(OsStr::new(invalid_memory))).unwrap_err();
        assert_eq!(
            error.kind(),
            io::ErrorKind::InvalidInput,
            "{invalid_memory}"
        );
    }

    let root = TestDirectory::create();
    let mut inputs = valid_inputs(root.path());
    inputs.resources = VmResources {
        cpus: 4,
        memory_mib: 2048,
    };
    let session = SessionPaths::create(&inputs).unwrap();
    let arguments = vfkit_arguments(&inputs, &session);
    assert_eq!(&arguments[..4], ["--cpus", "4", "--memory", "2048"]);
    session.remove().unwrap();

    let prep_inputs = valid_preparation_inputs(root.path());
    let preparation = PreparationPaths::create(&prep_inputs).unwrap();
    let prep_arguments = preparation_vfkit_arguments(&preparation, inputs.resources);
    assert_eq!(&prep_arguments[..4], ["--cpus", "4", "--memory", "2048"]);
    preparation.remove().unwrap();
}
