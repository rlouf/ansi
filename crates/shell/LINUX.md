# Linux VM launcher

Linux hosts use QEMU with KVM. The controller, persistent Bash sessions, guest
protocol, and ANSI filesystem services are shared with the macOS launcher.
Supported host architectures are `x86_64` and `aarch64`; the guest uses the host
architecture. This mode requires hardware virtualization and access to
`/dev/kvm`, and must run as a regular user.

On Debian or Ubuntu, install QEMU:

```sh
# x86_64
sudo apt install qemu-system-x86

# aarch64
sudo apt install qemu-system-arm
```

If `/dev/kvm` belongs to the `kvm` group, grant your user membership and log
out and back in before launching.

Then run from your project:

```sh
ansi 'Read /help, then inspect this project'
```

The interactive REPL stays open between turns. First launch downloads and
verifies the lightweight micro-VM kernel and initramfs bundle
(`ansi-microvm-ARCH.tar.gz`) from the ANSI release, pulls the configured OCI
image (default `debian:trixie-slim` with standard dev tools, or a custom
`[vm].image` / `packages` / `setup` from `ansi.toml`), and builds a
cached read-only ext4 rootfs under
`${XDG_CACHE_HOME:-$HOME/.cache}/ansi/vm-v1/linux-ARCH/`.
Image preparation uses network access only when installing packages or running
a setup script; ordinary session VMs have no network device. Tools remain
accessible through ANSI's host-provided filesystem.

Release archives for Linux `x86_64` and `aarch64` include `ansi-shell-guest`
beside `ansi`; the host VM launcher is built directly into `ansi`. From a
source checkout, setup builds the static musl guest automatically using Rust's
bundled linker. Keep `ansi` and `ansi-shell-guest` together when installing
them.

QEMU boots the micro-VM directly with `-kernel` and `-initrd`, attaches the
cached OCI ext4 rootfs read-only, and exports the workspace and runtime shares
with 9P over virtio. Private virtio-serial channels carry the executor
protocol, the ANSI 9P connection, and (when configured) the host LLM proxy.
Each agent receives its own Bubblewrap namespace inside the shared VM.

`ANSI_SHELL_CONTROLLER`, `MINIMAL_VM_EXECUTOR`, `MINIMAL_VM_KERNEL`,
`MINIMAL_VM_INITRD`, `MINIMAL_VM_OCI_ROOTFS`, `ANSI_VM_IMAGE`, and
`ANSI_SHELL_WORKSPACE_ROOT` override discovery; when
`ANSI_SHELL_WORKSPACE_ROOT` is unset, each VM mounts the workspace's parent
directory instead of `/`. `ANSI_VM_CPUS` (`1`–`64`, default `4`) and
`ANSI_VM_MEMORY_MIB` (`256`–`65536`, default `4096`) configure the VM's vCPU
count and memory (also configurable under `[vm]` in `ansi.toml`).

Launcher argument tests and setup tests run without KVM.
