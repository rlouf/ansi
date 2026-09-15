# Shared shell backend

On an Apple Silicon Mac or Linux host with KVM, run from any project directory:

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

Linux uses QEMU/KVM and requires QEMU and `cloud-localds` to be installed first.
Its image cache lives under `${XDG_CACHE_HOME:-$HOME/.cache}/ansi/vm-v1/linux-ARCH`.
See [Linux launcher setup](../../../crates/shell/LINUX.md) for prerequisites.

The runtime runs in the foreground. VM sessions use `~/.ansi/vm.sqlite` by
default so an existing native runtime cannot capture the invocation. Use
`--continue` or `--resume` to continue a recorded conversation, `--ephemeral`
for a disposable run, or `--session-store` to choose another store. An explicitly
selected store already served by another runtime is rejected. On a terminal, the shared numbered REPL stays open after the initial prompt.
Use Ctrl-C to interrupt a running turn, Ctrl-D or `/quit` to exit. Both the
conversation and persistent Bash session survive between turns. Pipes and
`--jsonl` remain one-shot.

The prepared image includes `jq`, `rg` (ripgrep), `fd`, and `ast-grep` (also
available as `sg`). Debian supplies the first three; ast-grep 0.45.3 comes from
its pinned official ARM64 release with SHA-256 verification. Existing default
images are upgraded once into `debian-13.tools-v1.raw`, leaving the previous
image intact. Explicit `MINIMAL_VM_IMAGE` overrides remain caller-managed.
Restart the VM runtime after upgrading to use the new image.

The model stays on the host. Its Bash calls run in a persistent guest session,
initially in `/workspace`. `/help`, `/self`, `/skills`, and `/tools` are provided
by ANSI over 9P. The host mounts authorized tools, currently web search for Codex Responses
models. Host CLI commands, plugin shims, and direct network access are not
available in the guest.

One controller and one VM are shared across agent sessions in that runtime.
Different sessions can execute concurrently, while each has its own Bash state
and selected workspace. VM startup is lazy, on the first Bash call. The current
runner accepts at most 16 sessions and requires distinct active workspaces.

The trusted guest broker receives the host root through VirtioFS on macOS or
9P over virtio on Linux so it can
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

### Calling filesystem tools

The guest's `call` command accepts JSON inline or from stdin. Relative service
names resolve under `/tools`; absolute service paths remain supported.

```bash
call web/search --help
call web/search --schema
call web/search '{"query":"9P"}'
call web/search <request.json
call -o results.json web/search '{"query":"9P"}'
```

`-o` publishes a complete successful result atomically and refuses an existing
file, including a symlink. Add `--force` to replace it. The default publication
uses a hard link within the destination directory, so the destination filesystem
must support hard links. A failed publication preserves the existing file and
reports recovery information. When stderr is a terminal, successful saves print
`Saved result to results.json` there; stdout stays empty. Redirected stderr stays
quiet on success. Ordinary shell redirection still has ordinary shell semantics.

Long-running invocations can be submitted and managed separately:

```bash
invocation=$(call --no-wait --key research web/search '{"query":"9P"}')
call status "$invocation"
call wait "$invocation" -o results.json
call cancel "$invocation"
```

`--no-wait` prints the absolute invocation directory as soon as admission succeeds.
`status` reads its status JSON; `wait` blocks for completion and delivers only a
successful result; `cancel` requests cancellation without waiting for completion.
Interrupting `wait` stops only the local wait. The invocation path can be reused
with `wait`; retry submission with the same `--key` and identical JSON to recover
when the receipt was lost. A fresh call without a key starts a new invocation.

Service failure payloads are retained on stderr, with the invocation path and
submission key when known. Admission errors may surface as generic filesystem
write errors; `call` points to `--schema` rather than fabricating a field error
or a corrected example. Service-specific flags are not interpreted.
