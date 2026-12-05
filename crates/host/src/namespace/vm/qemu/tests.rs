use super::*;

#[test]
fn session_has_no_network_and_two_private_channels() {
    let mut args = base_arguments(&BootSpec {
        architecture: "x86_64",
        root: Path::new("/private vm"),
        kernel: Path::new("/private vm/vmlinuz"),
        initrd: Path::new("/private vm/initramfs.cpio.gz"),
        cmdline: "console=ttyS0 rdinit=/init ansi.uid=1000",
        disk: Path::new("/private vm/oci.raw"),
        disk_readonly: true,
        network: false,
        resources: VmResources::default(),
    })
    .unwrap();
    share(&mut args, "runtime", Path::new("/private vm/runtime"), true).unwrap();
    channel(
        &mut args,
        "ansi-executor",
        Path::new("/private vm/executor.sock"),
    )
    .unwrap();
    channel(&mut args, "ansi-9p", Path::new("/private vm/9p.sock")).unwrap();
    assert!(args.windows(2).any(|pair| pair == ["-smp", "4"]));
    assert!(args.windows(2).any(|pair| pair == ["-m", "4096"]));
    assert!(args.windows(2).any(|pair| pair == ["-nic", "none"]));
    assert!(args.windows(2).any(|pair| pair == ["-accel", "kvm"]));
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-kernel", "/private vm/vmlinuz"])
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-initrd", "/private vm/initramfs.cpio.gz"])
    );
    assert!(args.contains(&"if=virtio,format=raw,readonly=on,file=/private vm/oci.raw".into()));
    assert!(args.contains(
        &"local,path=/private vm/runtime,mount_tag=runtime,security_model=none,readonly=on".into()
    ));
    assert!(args.contains(&"virtserialport,chardev=ansi-9p,name=ansi-9p".into()));
    assert!(
        args.contains(&"socket,id=ansi-executor,server=off,path=/private vm/executor.sock".into())
    );
}

#[test]
fn oci_preparation_supports_optional_network_and_native_machine() {
    let args = base_arguments(&BootSpec {
        architecture: "aarch64",
        root: Path::new("/vm"),
        kernel: Path::new("/vm/vmlinuz"),
        initrd: Path::new("/vm/initramfs.cpio.gz"),
        cmdline: "console=ttyAMA0 rdinit=/init ansi.mode=prepare-oci ansi.uid=1000",
        disk: Path::new("/vm/oci-rootfs.raw"),
        disk_readonly: false,
        network: true,
        resources: VmResources::default(),
    })
    .unwrap();
    assert!(args.windows(2).any(|pair| pair == ["-machine", "virt"]));
    assert!(args.contains(&"user,model=virtio-net-pci".into()));
    assert!(args.contains(&"if=virtio,format=raw,file=/vm/oci-rootfs.raw".into()));
    assert!(!args.contains(&"-chardev".into()));
    assert!(
        base_arguments(&BootSpec {
            architecture: "riscv64",
            root: Path::new("/vm"),
            kernel: Path::new("/vm/vmlinuz"),
            initrd: Path::new("/vm/initramfs.cpio.gz"),
            cmdline: "console=ttyS0",
            disk: Path::new("/vm/oci.raw"),
            disk_readonly: true,
            network: false,
            resources: VmResources::default(),
        })
        .is_err()
    );
    assert!(option_path("file=", Path::new("/vm,unsafe")).is_err());
}

#[test]
fn base_arguments_apply_custom_vm_resources() {
    let args = base_arguments(&BootSpec {
        architecture: "x86_64",
        root: Path::new("/vm"),
        kernel: Path::new("/vm/vmlinuz"),
        initrd: Path::new("/vm/initramfs.cpio.gz"),
        cmdline: "console=ttyS0",
        disk: Path::new("/vm/oci.raw"),
        disk_readonly: true,
        network: false,
        resources: VmResources {
            cpus: 8,
            memory_mib: 8192,
        },
    })
    .unwrap();
    assert!(args.windows(2).any(|pair| pair == ["-smp", "8"]));
    assert!(args.windows(2).any(|pair| pair == ["-m", "8192"]));
}
