# Shared shell backend

Set these variables on a **new ANSI host** to opt into the VM executor:

```sh
export ANSI_SHELL_CONTROLLER=/absolute/path/to/ansi/target/debug/minimal-nfs-workspace
export ANSI_SHELL_WORKSPACE_ROOT=/absolute/path/to/projects
export MINIMAL_VM_IMAGE="$HOME/Library/Caches/minimal-nfs-workspace/debian-13-generic-arm64.prepared.raw"
export MINIMAL_VM_EXECUTOR=/absolute/path/to/ansi/target/aarch64-unknown-linux-musl/release/minimal-nfs-workspace
```

Build from the ANSI workspace root:

```sh
cargo build -p ansi -p ansi-shell
cargo zigbuild -p ansi-shell --release --target aarch64-unknown-linux-musl
```

Run ANSI in a direct-child project of `ANSI_SHELL_WORKSPACE_ROOT`. For a first
experiment, use a dedicated store so an existing detached host cannot silently
retain the default executor selection:

```sh
/path/to/ansi/target/debug/ansi -C /absolute/path/to/projects/demo \
  --session-store /absolute/path/to/shell-test.sqlite
```

This checkout opens its REPL with bare `ansi`; `repl` is not a subcommand.
The model stays on macOS. Its Bash calls run in a persistent guest session,
initially in `/workspace`. `/help`, `/self`, `/skills`, and `/tools` are provided
by ANSI over 9P. The initial skill and tool indexes are empty. Host CLI commands,
plugin shims, and network services are not available in the guest yet.

One controller and one VM are shared across agent sessions in that host.
Different sessions can execute concurrently, while each has its own Bash state
and selected workspace. VM startup is lazy, on the first Bash call. The current
runner accepts at most 16 sessions and requires distinct active workspaces.
Project directory names must contain 1–64 ASCII letters, digits, hyphens, or
underscores. Opening arbitrary nested directories and automatic workspace
mapping are not implemented in this slice.

Timeout or interruption terminates the affected Bash session. Other sessions
continue. The next call reopens a fresh shell and reports that previous state
was lost. Controller disconnection fails pending calls without replaying them.
Host restart also loses Bash state; journaled conversations and results remain.
The initial backend retains idle sessions until host shutdown rather than
silently evicting their variables or processes.

Backend selection is host-wide and read at startup. Existing external zsh
execution continues to use its human shell bridge. Foreground and background
native model turns use the opted-in backend. Close the dedicated test host
when finished:

```sh
/path/to/ansi/target/debug/ansi --session-store /absolute/path/to/shell-test.sqlite stop
```

## Validation

Local tests exercise real 9P socket frames, out-of-order controller replies,
disconnection, and default-runtime regressions. The opt-in VM test needs
macOS, vfkit, the prepared image, and the built guest:

```sh
cargo test --lib real_vm_reuses_controller -- --ignored --nocapture
```

It uses two temporary workspaces and one VM, checks actor discovery, persistent
state, concurrent commands, read-only help, interrupted execution, reopening,
and shutdown. It runs no model and uses no model credentials. A real-model
conversation remains a separate acceptance check.
