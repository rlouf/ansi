# Shared shell backend

On an Apple Silicon Mac or Linux host with KVM, run from any project directory:

```sh
ansi 'Read /help, then inspect this project'
```

No environment variables or workspace rearrangement are needed. On macOS, ANSI
resolves `vfkit` from `ANSI_VFKIT`, `PATH`, or `/opt/homebrew/bin/vfkit` (installing
it through Homebrew if needed), downloads and verifies the ~15 MB micro-VM
kernel and initramfs bundle (`vmlinuz` + `initramfs.cpio.gz`), pulls the
project's OCI image (default `debian:trixie-slim`, or a custom `[vm]` preset in
`ansi.toml`), and builds a cached read-only ext4 rootfs once under
`~/Library/Caches/ansi/vm-v1`. Homebrew must already be installed when `vfkit`
or build dependencies are missing. Source builds also automatically build the Linux guest executor, installing
Zig and cargo-zigbuild if needed. Release archives include `ansi-shell-guest`
beside `ansi`, while the host VM controller runs in-process inside `ansi`. Setup
prints progress and retries safely after a failure; concurrent launches
serialize preparation through a file lock.

Linux uses QEMU/KVM and requires QEMU (`qemu-system-x86` or `qemu-system-arm`)
and `/dev/kvm` access. Its cache lives under
`${XDG_CACHE_HOME:-$HOME/.cache}/ansi/vm-v1/linux-ARCH`.
See [Linux launcher setup](../../../../shell/LINUX.md) for prerequisites.

Sessions use `~/.ansi/ansi.sqlite` by default; `--session-store` chooses
another store, `--continue` or `--resume` continues a recorded conversation,
and `--ephemeral` makes a disposable run. A store already served by another
runtime is rejected. On a terminal, the shared numbered REPL stays open after
the initial prompt.
Use Ctrl-C to interrupt a running turn, Ctrl-D or `/quit` to exit. Both the
conversation and persistent Bash session survive between turns. Pipes and
`--jsonl` remain one-shot.

The default OCI preset (`debian:trixie-slim`) bakes in `bash`, `git`, `jq`,
`ripgrep`, `fd-find`, `python3`, `patch`, `build-essential`, `pkg-config`, and
`ca-certificates` once into a cached read-only ext4 rootfs. Projects can pick
any OCI image (`rust:1.86-slim`, `node:22-slim`, `python:3.12-slim`, etc.) plus
extra `packages` and a `setup` script under `[vm]` in `ansi.toml`.
Explicit `MINIMAL_VM_OCI_ROOTFS` overrides remain caller-managed.

The model stays on the host. Its Bash calls run in a persistent guest session,
initially at `/`. `/help`, `/self`, `/skills`, `/tools`, and `/agents` are
provided by ANSI over 9P. The host mounts the tools the agent is granted: web
search for Codex Responses models, installed plugins, and the session's
`agents/` directory for delegation. Host CLI commands, plugin shims, and direct network access are not
available in the guest.

One controller and one VM are shared across agent sessions that share a host
mount root. By default, when `ANSI_SHELL_WORKSPACE_ROOT` is unset, each
workspace's share root is its parent directory, so sibling projects
reuse one VM without exposing `/` or unrelated host
directories. Different sessions can execute concurrently, while each has its
own Bash state and selected workspace. VM startup is lazy, on the first Bash
call. The current runner accepts at most 16 sessions per VM; several may share
one workspace.

The trusted guest executor receives that shared host root through VirtioFS on
macOS or 9P over virtio on Linux so it can select sibling projects
without restarting the VM. Each Bash sandbox sees only its
selected project at `/workspace`; the executor's host tree is hidden. The guest
runs as the invoking host user's UID. Relative selectors reject traversal, and
resolved workspaces must remain beneath the executor's root. The guest executor
is trusted; its mount is broader than an individual Bash namespace.

Timeout or interruption terminates the affected Bash session. Other sessions
continue. The next call reopens a fresh shell and reports that previous state
was lost. Controller disconnection fails pending calls without replaying them.
Host restart also loses Bash state; journaled conversations and results remain.
The initial backend retains idle sessions until host shutdown.

For advanced use, `ANSI_SHELL_CONTROLLER`, `MINIMAL_VM_EXECUTOR`,
`MINIMAL_VM_KERNEL`, `MINIMAL_VM_INITRD`, `MINIMAL_VM_OCI_ROOTFS`,
`ANSI_VM_IMAGE`, and `ANSI_VFKIT` (macOS) override discovery.
`ANSI_SHELL_WORKSPACE_ROOT` sets a single explicit shared host root instead of
deriving it from each workspace's parent directory. `ANSI_VM_CPUS` (`1`–`64`,
default `4`) and `ANSI_VM_MEMORY_MIB` (`256`–`65536`, default `4096`) configure
the VM's vCPU count and memory. These variables also allow an explicitly
configured `ansi runtime serve` process to use the backend. Backend selection is
host-wide and read at startup.

## Validation

Local tests exercise 9P socket frames, controller replies, path confinement,
setup retries, and CLI routing. With the micro-VM boot bundle, cached OCI
rootfs, and guest available:

```sh
cargo test --lib real_vm_reuses_controller -- --ignored --nocapture
```

The opt-in test uses the in-process VM launcher with `MINIMAL_VM_EXECUTOR`,
`MINIMAL_VM_KERNEL`, `MINIMAL_VM_INITRD`, and `MINIMAL_VM_OCI_ROOTFS` (or an
optional `ANSI_SHELL_CONTROLLER` override). It uses two temporary workspaces
and one VM, checks actor discovery, persistent state, concurrent commands,
read-only help, interrupted execution, reopening, and shutdown. It needs no
model credentials.

## Ownership

The host `environment` module owns the 9P server, actor views, service mounts,
and their lifetime. It supplies `ShellBackend` with the filesystem socket and
an actor binding. `ShellBackend` owns only VM/controller and Bash session state;
it does not register tools or own a 9P server.

The host `services` module supplies shared admission, idempotency, execution,
cancellation, journal/CAS retention, and recovery. An operation supplies help,
an input schema, validation, and execution. Web search is one such operation;
its adapter owns only the web client and provider-specific result handling.

9P runs synchronous admission in a bounded blocking pool, outside its serving
thread. Reads and flushes remain responsive during journal writes. Once a
write enters that pool, flushing its response does not undo admission; its
receipt remains recoverable with the same key. The global admission bound is
32, and its permits remain held until the actual writes finish.

### Calling namespace tools

Executable stubs under `/tools/`, `/context/`, `/sessions/`, and `/events/`
use `/run/ansi-invoke` and follow
[spec/namespace-v1.md](../../../../../spec/namespace-v1.md).
