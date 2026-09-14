# Shared shell backend

On an Apple Silicon Mac, run from any project directory:

```sh
ansi --vm 'Read /help, then inspect this project'
```

No environment variables or workspace rearrangement are needed. ANSI installs
vfkit through Homebrew if needed, downloads and verifies a Debian image, and
prepares it once under `~/Library/Caches/ansi/vm-v1`. Homebrew must already be
installed. Source builds also automatically build the controller and Linux
executor, installing Zig and cargo-zigbuild if needed. Release archives include
both companions beside ANSI. Setup prints progress and retries safely after a
failure; concurrent launches serialize image preparation through a file lock.

The runtime runs in the foreground. VM sessions use `~/.ansi/vm.sqlite` by
default so an existing native runtime cannot capture the invocation. Use
`--continue` or `--resume` to continue a recorded conversation, `--ephemeral`
for a disposable run, or `--session-store` to choose another store. An explicitly
selected store already served by another runtime is rejected. On a terminal, the shared numbered REPL stays open after the initial prompt.
Use Ctrl-C to interrupt a running turn, Ctrl-D or `/quit` to exit. Both the
conversation and persistent Bash session survive between turns. Pipes and
`--jsonl` remain one-shot.

The model stays on macOS. Its Bash calls run in a persistent guest session,
initially in `/workspace`. `/help`, `/self`, `/skills`, and `/tools` are provided
by ANSI over 9P. The initial skill and tool indexes are empty. Host CLI commands,
plugin shims, and network services are not available in the guest yet.

One controller and one VM are shared across agent sessions in that runtime.
Different sessions can execute concurrently, while each has its own Bash state
and selected workspace. VM startup is lazy, on the first Bash call. The current
runner accepts at most 16 sessions and requires distinct active workspaces.

The trusted guest broker receives the host root through VirtioFS so it can
select arbitrary canonical project paths without restarting the VM. Each Bash
sandbox sees only its selected project at `/workspace`; the broker's host tree
is hidden. The guest runs as the invoking host user's UID. Relative selectors
reject traversal, and resolved workspaces must remain beneath the broker root.
The broker is trusted; its mount is broader than an individual Bash namespace.

Timeout or interruption terminates the affected Bash session. Other sessions
continue. The next call reopens a fresh shell and reports that previous state
was lost. Controller disconnection fails pending calls without replaying them.
Host restart also loses Bash state; journaled conversations and results remain.
The initial backend retains idle sessions until host shutdown.

For advanced use, `ANSI_SHELL_CONTROLLER`, `MINIMAL_VM_EXECUTOR`, and
`MINIMAL_VM_IMAGE` override discovery. `ANSI_SHELL_WORKSPACE_ROOT` restricts the
shared host tree instead of using `/`. These variables also allow an explicitly
configured `ansi serve` process to use the backend. Backend selection is
host-wide and read at startup; external zsh execution keeps its human bridge.
The zsh function forwards `--vm` directly to ANSI without staging host commands.

## Validation

Local tests exercise 9P socket frames, controller replies, path confinement,
setup retries, and CLI routing. With the prepared image and guest available:

```sh
cargo test --lib real_vm_reuses_controller -- --ignored --nocapture
```

The opt-in test reads `ANSI_SHELL_CONTROLLER`, `MINIMAL_VM_EXECUTOR`, and
`MINIMAL_VM_IMAGE`. It uses two temporary workspaces and one VM, checks actor
discovery, persistent state, concurrent commands, read-only help, interrupted
execution, reopening, and shutdown. It needs no model credentials.
