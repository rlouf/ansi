//! Checks micro-VM input validation, private directories, OCI rootfs preparation,
//! and generated `vfkit` launch arguments.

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

const AGENT: AgentUid = AgentUid(1000);

fn valid_inputs(root: &Path) -> VmInputs {
    let kernel = root.join("vmlinuz");
    let initrd = root.join("initramfs.cpio.gz");
    let oci_rootfs = root.join("rust.raw");
    let executor = root.join("executor");
    let workspace = root.join("workspace");
    let nine_p_socket = root.join("service.sock");
    fs::write(&kernel, b"kernel").unwrap();
    fs::write(&initrd, b"initrd").unwrap();
    fs::write(&oci_rootfs, b"ext4").unwrap();
    fs::write(&executor, b"guest executor").unwrap();
    let mut permissions = fs::metadata(&executor).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&executor, permissions).unwrap();
    fs::create_dir(&workspace).unwrap();
    std::os::unix::net::UnixListener::bind(&nine_p_socket).unwrap();
    VmInputs::for_agent(
        kernel,
        initrd,
        oci_rootfs,
        executor,
        workspace,
        nine_p_socket,
        AGENT,
    )
    .unwrap()
}

#[test]
fn vm_inputs_validate_kernel_initrd_oci_rootfs_executor_and_workspace() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());

    assert!(inputs.kernel.ends_with("vmlinuz"));
    assert!(inputs.initrd.ends_with("initramfs.cpio.gz"));
    assert!(inputs.oci_rootfs.ends_with("rust.raw"));
    assert!(inputs.executor.ends_with("executor"));
    assert!(inputs.workspace.ends_with("workspace"));
    assert!(inputs.nine_p_socket.ends_with("service.sock"));
    assert_ne!(inputs.agent_uid, AgentUid(0));

    let missing = root.path().join("missing");
    assert!(
        VmInputs::for_agent(
            missing,
            inputs.initrd.clone(),
            inputs.oci_rootfs.clone(),
            inputs.executor.clone(),
            inputs.workspace.clone(),
            inputs.nine_p_socket.clone(),
            AGENT,
        )
        .is_err()
    );
    let non_raw = root.path().join("bad.img");
    fs::write(&non_raw, b"img").unwrap();
    assert!(
        VmInputs::for_agent(
            inputs.kernel.clone(),
            inputs.initrd.clone(),
            non_raw,
            inputs.executor.clone(),
            inputs.workspace.clone(),
            inputs.nine_p_socket.clone(),
            AGENT,
        )
        .is_err()
    );
    let root_err = VmInputs::for_agent(
        inputs.kernel.clone(),
        inputs.initrd.clone(),
        inputs.oci_rootfs.clone(),
        inputs.executor.clone(),
        inputs.workspace.clone(),
        inputs.nine_p_socket.clone(),
        AgentUid(0),
    )
    .unwrap_err();
    assert_eq!(root_err.kind(), io::ErrorKind::PermissionDenied);

    let comma_ws = root.path().join("workspace,other");
    fs::create_dir(&comma_ws).unwrap();
    assert_eq!(
        VmInputs::for_agent(
            inputs.kernel,
            inputs.initrd,
            inputs.oci_rootfs,
            inputs.executor,
            comma_ws,
            inputs.nine_p_socket,
            AGENT,
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn vfkit_arguments_boot_direct_linux_kernel_with_no_network_and_two_vsock_channels() {
    let root = TestDirectory::create();
    let inputs = valid_inputs(root.path());
    let session = SessionPaths::create(&inputs).unwrap();
    let args: Vec<String> = vfkit_arguments(&inputs, &session)
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    assert_eq!(&args[..4], ["--cpus", "4", "--memory", "4096"]);
    assert!(
        args.iter().any(|arg| arg.starts_with("linux,kernel=")
            && arg.contains(",initrd=")
            && arg.contains("cmdline=console=hvc0 rdinit=/init ansi.uid=1000")),
        "{args:?}"
    );
    assert!(
        args.iter()
            .any(|arg| arg.starts_with("virtio-blk,path=") && arg.ends_with("rust.raw,readonly")),
        "{args:?}"
    );
    assert!(
        args.iter().any(|arg| arg.contains("mountTag=workspace")),
        "{args:?}"
    );
    assert!(
        args.iter().any(|arg| arg.contains("mountTag=runtime")),
        "{args:?}"
    );
    assert!(
        args.iter()
            .any(|arg| arg.starts_with("virtio-vsock,port=1024,")),
        "{args:?}"
    );
    assert!(
        args.iter()
            .any(|arg| arg.starts_with("virtio-vsock,port=1025,")),
        "{args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg.contains("virtio-net")),
        "{args:?}"
    );
    assert!(!args.iter().any(|arg| arg == "--cloud-init"), "{args:?}");
    assert_eq!(fs::read(&session.executor).unwrap(), b"guest executor");
    session.remove().unwrap();
}

#[test]
fn oci_preparation_creates_sparse_ext4_disk_and_gates_network_on_customizations() {
    let root = TestDirectory::create();
    let kernel = root.path().join("vmlinuz");
    let initrd = root.path().join("initramfs.cpio.gz");
    let oci_dir = root.path().join("staged");
    let dest = root.path().join("rust.raw");
    fs::write(&kernel, b"kernel").unwrap();
    fs::write(&initrd, b"initrd").unwrap();
    fs::create_dir(&oci_dir).unwrap();
    fs::write(oci_dir.join("layers.txt"), "000.layer gzip\n").unwrap();
    fs::write(oci_dir.join("env"), "CARGO_HOME=/usr/local/cargo\n").unwrap();

    let inputs = OciPreparationInputs::new(kernel, initrd, oci_dir, dest, AGENT).unwrap();
    let prep = OciPreparationPaths::create(&inputs).unwrap();
    assert_eq!(
        fs::metadata(&prep.oci_disk).unwrap().len(),
        OCI_ROOTFS_DISK_BYTES
    );

    let args: Vec<String> = oci_preparation_vfkit_arguments(&inputs, &prep, VmResources::default())
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(
        args.iter()
            .any(|arg| arg.contains("ansi.mode=prepare-oci") && arg.contains("ansi.uid=1000")),
        "{args:?}"
    );
    assert!(
        args.iter().any(|arg| arg.contains("mountTag=oci")),
        "{args:?}"
    );
    assert!(
        args.iter().any(|arg| arg.contains("mountTag=preparation")),
        "{args:?}"
    );
    assert!(
        !args.iter().any(|arg| arg.contains("virtio-net")),
        "{args:?}"
    );

    fs::write(inputs.oci_dir.join("packages.txt"), "git\nripgrep\n").unwrap();
    let net_args: Vec<String> =
        oci_preparation_vfkit_arguments(&inputs, &prep, VmResources::default())
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
    assert!(
        net_args.iter().any(|arg| arg == "virtio-net,nat"),
        "{net_args:?}"
    );

    // Publishing requires completion marker and sets read-only 0444.
    assert!(publish_oci_image(&inputs, &prep).is_err());
    fs::write(&prep.marker, PREPARATION_MARKER).unwrap();
    publish_oci_image(&inputs, &prep).unwrap();
    assert_eq!(
        fs::metadata(&inputs.destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    prep.remove().unwrap();
}

#[test]
fn resolve_vfkit_prefers_override_then_path_then_fallback() {
    let root = TestDirectory::create();
    let make_exec = |relative: &str| {
        let path = root.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"#!/bin/sh\n").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path.canonicalize().unwrap()
    };
    let override_bin = make_exec("override/vfkit");
    let path_bin = make_exec("path-dir/vfkit");
    let fallback_bin = make_exec("fallback/vfkit");

    let path_env = env::join_paths([path_bin.parent().unwrap()]).unwrap();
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
        resolve_vfkit_with_fallback(None, Some(path_env.as_os_str()), &fallback_bin).unwrap(),
        path_bin
    );
    assert_eq!(
        resolve_vfkit_with_fallback(None, None, &fallback_bin).unwrap(),
        fallback_bin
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
}

#[test]
fn vfkit_arguments_attach_third_vsock_channel_when_llm_proxy_is_configured() {
    let root = TestDirectory::create();
    let mut inputs = valid_inputs(root.path());
    inputs.llm_proxy_socket = Some(inputs.nine_p_socket.clone());
    let session = SessionPaths::create(&inputs).expect("session paths");
    let llm_socket = session
        .llm_proxy_socket
        .as_ref()
        .expect("session llm proxy socket");
    let arguments = vfkit_arguments(&inputs, &session);
    let expected = OsString::from(format!(
        "virtio-vsock,port={LLM_PROXY_PORT},socketURL={}",
        llm_socket.display()
    ));
    assert!(
        arguments.contains(&expected),
        "expected 3rd vsock channel {expected:?} in {arguments:?}"
    );
    assert!(
        !arguments
            .iter()
            .any(|arg| arg.to_string_lossy().contains("virtio-net")),
        "LLM proxy must never enable virtio-net"
    );
    session.remove().unwrap();
}
