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
    assert!(args.windows(2).any(|pair| pair == ["-smp", "4"]));
    assert!(args.windows(2).any(|pair| pair == ["-m", "4096"]));
    assert!(args.windows(2).any(|pair| pair == ["-nic", "none"]));
    assert!(args.windows(2).any(|pair| pair == ["-accel", "kvm"]));
    assert!(args.contains(
        &"local,path=/private vm/runtime,mount_tag=runtime,security_model=none,readonly=on".into()
    ));
    assert!(args.contains(&"virtserialport,chardev=ansi-9p,name=ansi-9p".into()));
    assert!(
        args.contains(&"socket,id=ansi-executor,server=off,path=/private vm/executor.sock".into())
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
