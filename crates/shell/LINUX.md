# Linux VM launcher

Linux hosts use QEMU with KVM. The controller, persistent Bash sessions, guest
protocol, and ANSI filesystem services are shared with the macOS launcher.
Supported host architectures are x86_64 and aarch64; the guest uses the host
architecture. This mode requires hardware virtualization and access to
`/dev/kvm`, and must run as a regular user.

On Debian or Ubuntu, install the host dependencies:

```sh
# x86_64
sudo apt install qemu-system-x86 cloud-image-utils

# aarch64
sudo apt install qemu-system-arm qemu-efi-aarch64 cloud-image-utils
```

If `/dev/kvm` belongs to the `kvm` group, grant your user membership and log
out and back in before launching. On ARM, `ANSI_QEMU_FIRMWARE` can point to an
EFI firmware file when it is installed outside the standard distribution paths.

Then run from your project:

```sh
ansi 'Read /help, then inspect this project'
```

The interactive REPL stays open between turns. First launch downloads and
verifies the Debian 13 generic image, installs the guest utilities, and caches
the prepared image under
`${XDG_CACHE_HOME:-$HOME/.cache}/ansi/vm-v1/linux-ARCH/`.
Image preparation uses network access; ordinary session VMs have no network
device. Tools remain accessible through ANSI's host-provided filesystem.

Release archives for Linux x86_64 include `ansi-shell` and
`ansi-shell-guest` beside `ansi`. From a source checkout, setup builds the host
controller and static musl guest automatically using Rust's bundled linker.
Source builds also support Linux aarch64. Keep the three release executables
together when installing them.

QEMU exports the workspace with 9P over virtio and the runtime share read-only.
Two private virtio-serial channels carry the executor protocol and the ANSI 9P
connection. Each agent still receives its own Bubblewrap namespace inside the
shared VM. The launcher copies the prepared disk using reflinks when supported,
falling back to a sparse copy.

`ANSI_SHELL_CONTROLLER`, `MINIMAL_VM_EXECUTOR`, `MINIMAL_VM_IMAGE`, and
`ANSI_SHELL_WORKSPACE_ROOT` retain their existing meanings; when
`ANSI_SHELL_WORKSPACE_ROOT` is unset, each VM mounts the workspace's parent
directory instead of `/`. `ANSI_VM_CPUS` (`1`–`64`, default `1`) and
`ANSI_VM_MEMORY_MIB` (`256`–`65536`, default `1024`) configure the VM's vCPU
count and memory. Custom images must include the generic kernel's 9P modules,
Bubblewrap, and `socat` (and `git` if agent sessions should have `git`).

The existing opt-in integration test exercises the complete host/guest path:

```sh
ANSI_SHELL_CONTROLLER=target/debug/ansi-shell \
MINIMAL_VM_EXECUTOR=target/x86_64-unknown-linux-musl/release/ansi-shell \
MINIMAL_VM_IMAGE=/absolute/path/to/debian-13.qemu-tools-v2.raw \
cargo test --lib real_vm_reuses_controller -- --ignored --nocapture
```

Use `aarch64-unknown-linux-musl` for an ARM guest. Launcher argument tests and
setup tests run without KVM; this integration test requires a Linux host with
KVM access.
