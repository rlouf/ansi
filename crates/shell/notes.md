# Seatbelt integration plan

## Observations

- The NFS filesystem is a presentation layer, not a security boundary. Its
  absolute `workspace` symlink deliberately resolves to the real working
  directory.
- The launcher currently mounts the NFS filesystem and starts `bash` directly,
  inheriting the host environment. The shell can access the rest of the host.
- macOS provides `/usr/bin/sandbox-exec`, but its interface is deprecated and
  its profile language is a private interface. This experiment can use it, but
  the README must not describe it as a VM-equivalent or stable production API.
- A deny-by-default prototype on this host allowed workspace reads and writes
  while denying both direct and symlink-mediated reads and writes outside the
  workspace.
- A sandboxed process must start in an allowlisted directory. Otherwise Bash
  cannot resolve its current directory.
- The Claude CLI second-opinion check could not run because its OAuth session
  is expired. Gemini is not installed, so no external review was available.

## Intended boundary

- Keep the existing three-inode NFS filesystem and `workspace` symlink.
- On macOS, run Bash beneath the absolute `/usr/bin/sandbox-exec` path with a
  deny-by-default Seatbelt profile.
- Allow reading the mounted NFS view, the canonical workspace, and a small set
  of macOS runtime and toolchain roots needed to execute ordinary commands.
- Allow writing only inside the canonical workspace and a private per-process
  scratch directory. Protect the workspace root itself from unlinking.
- Deny IP networking and arbitrary Unix-domain sockets by omission.
- Preserve terminal file descriptors and pseudo-terminal operations needed by
  the interactive shell.
- Clear the inherited environment, then restore only an explicit non-secret
  set: `PATH`, `TERM`, locale variables, `HOME`, `TMPDIR`, and `HISTFILE`.
- Fail closed on non-macOS platforms instead of silently launching an
  unsandboxed shell.

## Implementation steps

1. Add tests before implementation:
   - the generated command uses `/usr/bin/sandbox-exec` and passes filesystem
     paths through `-D` parameters rather than interpolating them into policy;
   - workspace access is read/write;
   - sibling host paths cannot be read or written;
   - an in-workspace symlink cannot grant access to a sibling host path;
   - loopback TCP access is denied;
   - the launched environment does not inherit an arbitrary secret variable.
2. Add the minimal Seatbelt policy and command builder in `src/main.rs`. Keep
   paths canonical and use absolute executable paths at the trust boundary.
3. Create an owner-only per-process session directory containing separate mount
   and scratch directories. Set `HOME` to the NFS mount and `TMPDIR` to scratch.
4. Replace direct Bash launch with the sandboxed command, while retaining
   unmount and server shutdown behavior.
5. Update `README.md` with the macOS-only requirements, effective permissions,
   usage, verification steps, and the Seatbelt/shared-kernel limitations.
6. Run formatting, focused tests, the full test suite, Clippy with warnings
   denied, and pre-commit because documentation changes.

## Deliberate limits

- Seatbelt restricts access but does not create a filesystem namespace, so
  `pwd` will still show the mount path rather than `/`.
- Standard system and package-manager tool roots are readable, not writable.
  User-home toolchains are intentionally unavailable unless later exposed as
  explicit read-only roots.
- The agent shell receives no network access in this first version.
- This remains a same-kernel sandbox. A VM is still the stronger boundary for
  deliberately hostile native code or kernel exploits.

# Persistent command protocol plan

## Observations

- Starting a fresh Bash for every request would reset `cwd`, exported variables,
  functions, and shell options. The requested behavior needs one Bash process
  for the lifetime of the mounted session.
- The currently running prototype uses about 6 MiB RSS for the Rust/NFS process
  and 3.2 MiB RSS for Bash. A persistent protocol adds small buffers and JSON
  parsing, not a VM-sized runtime.
- Writing a command and a later marker as separate shell input allows a command
  such as bare `cat` to consume the marker. Each command and its completion
  marker must therefore be delivered as one already-parseable Bash line, and no
  next request may be written until completion.
- The Claude CLI second-opinion check still cannot run because its OAuth session
  is expired.

## Protocol

- Replace the interactive terminal interface with newline-delimited JSON.
- Accept one request at a time:

  ```json
  {"id":"42","command":"cd workspace","timeout_ms":300000}
  ```

- Return one response after the persistent shell reaches its completion marker:

  ```json
  {"id":"42","exit_code":0,"output":""}
  ```

- Combine stdout and stderr in terminal order. This matches a terminal session
  and avoids races between two independent output pipes.
- Safely single-quote the command and execute it with `builtin eval` in the
  current shell. Append a random, session-private marker containing a sequence
  number and exit status to the same parsed wrapper line.
- Send requests sequentially so commands cannot consume future protocol input.
- Keep a fixed output limit and a bounded timeout. If the shell exits, loses its
  marker channel, times out, or exceeds the output limit, kill its process group,
  return a terminal error, and end the runner rather than silently losing shell
  state.

## Implementation steps

1. Add tests first for Bash quoting, exit-status parsing, combined output,
   `cd` persistence across requests, environment persistence, malformed JSON,
   timeout handling, and shell termination.
2. Add `serde` and `serde_json` for the JSON-lines boundary.
3. Add a private persistent-shell type that owns the Seatbelted child, its input
   and combined output, the random marker token, and the request sequence.
4. Change the main loop to read requests from stdin, execute them sequentially,
   and write exactly one JSON response line to stdout. Move lifecycle diagnostics
   to stderr so stdout remains machine-readable.
5. Preserve unmount, NFS shutdown, and private-directory cleanup when stdin
   closes normally or the shell session fails.
6. Update the README with protocol examples, persistence behavior, resource
   cost, output/timeout limits, and failure semantics.
7. Run formatting, focused and full tests, strict Clippy, pre-commit, and a real
   JSON-lines mount/unmount smoke test after the existing process releases port
   `11111`.

## Deliberate limits

- `exit`, `exec`, descriptor manipulation, timeout, or output overflow terminates
  the session. The controller must start a new runner; state is not fabricated.
- Background processes can emit output after their originating marker, so their
  later output may appear in a subsequent response.
- The protocol returns UTF-8-lossy combined output in this experiment. It is not
  a binary transport.

# Module-boundary refactor plan

## Behaviors that must remain unchanged

- The NFS server exposes only the root directory, static `help` file, and
  absolute `workspace` symlink, with the same attributes and read-only errors.
- One Bash process handles all JSONL requests sequentially, preserving its
  working directory, environment, functions, and shell options across requests.
- Protocol framing, timeout bounds, output limits, combined stdout/stderr,
  terminal failures, and malformed-request behavior remain byte-for-byte
  compatible.
- macOS launches Bash only through the deny-by-default Seatbelt command and
  retains the same mount, unmount, process-group termination, and session
  directory cleanup order.
- Non-macOS execution continues to fail closed instead of launching an
  unsandboxed shell.

The existing 18 tests already characterize these behaviors. This refactor will
move each test beside the code it owns and run the suite after every extraction;
it will not invent new behavior merely to justify the module split.

## Smallest intended design improvement

Replace scattered platform conditionals and unrelated responsibilities in
`main.rs` with five cohesive modules:

```text
src/
├── main.rs       composition and platform selection only
├── workspace.rs  three-inode NFS filesystem
├── shell.rs      persistent Bash process and completion-marker protocol
├── protocol.rs   JSONL request/response transport
└── macos.rs      Seatbelt policy, mount lifecycle, session paths, orchestration
```

The stable seam remains a prepared `tokio::process::Command` passed into
`PersistentShell::spawn`. The protocol uses the concrete `PersistentShell`.
There is only one execution backend today, so this refactor will not add a
`CommandSession` trait, backend registry, or generic platform framework.

Module dependencies remain one-way:

```text
main -> macos
macos -> workspace + shell + protocol
protocol -> shell
workspace and shell -> no project modules
```

Only `main.rs` selects `macos` with `cfg(target_os = "macos")`; the macOS module
does not repeat the condition internally. Generic Unix implementation and tests
use `cfg(unix)` only where the APIs themselves require Unix process or path
semantics.

## Implementation steps

1. Record the passing baseline and use structural search to account for every
   definition and reference before moving it.
2. Extract `workspace.rs` with its inode constants, attribute helpers,
   `NFSFileSystem` implementation, and NFS behavior tests. Expose only a
   crate-visible constructor/type needed by macOS orchestration.
3. Extract `shell.rs` with Bash quoting, marker parsing, random token creation,
   persistent child ownership, execution, and shutdown. Move its state,
   timeout, output-limit, and process cleanup tests with it.
4. Extract `protocol.rs` with private JSON request/response types, request
   validation, response serialization, and the generic async I/O loop. Move its
   parsing and state-persistence tests with it.
5. Extract `macos.rs` with private session paths, Seatbelt constants/profile,
   sandbox command construction, NFS mount commands, orchestration, and the two
   Seatbelt enforcement tests.
6. Reduce `main.rs` to module declarations and macOS/non-macOS entrypoints.
   Preserve fail-closed behavior and keep platform conditionals at this single
   composition boundary.
7. Format and verify after every extraction. At completion run all 18 tests,
   strict Clippy for the host and Linux-musl tests, `git diff --check`, and
   pre-commit because `notes.md` changed.

## Tradeoff

The design adds four source files and a few narrow crate-visible interfaces.
In return, NFS presentation, shell state, JSON transport, and macOS enforcement
can each be read and tested independently. A future VM backend would require a
real session abstraction, but delaying that trait keeps today's code direct and
prevents speculative coupling.

## Independent review

- The required Claude Code second-opinion attempt could not run because its
  OAuth session is expired. Its output was not used to shape this plan.

# vfkit VM migration plan

## Observations

- The current implementation is a host-local macOS sandbox: NFS shapes the
  visible workspace, Seatbelt limits the persistent Bash process, and JSONL
  carries commands and results. It cannot give Bash a genuine `/` without
  sharing the host kernel and mount namespace.
- The migration target is a persistent Linux VM controlled by the host. Bash
  and the existing JSONL executor run in the guest; the brain remains on the
  host. The host exports only the selected workspace and communicates with the
  executor over virtio-vsock. The VM has no network device.
- Use the official Debian 13 GenericCloud ARM64 raw image. Debian gives agents a
  conventional glibc and `apt` environment, while GenericCloud's cloud-init
  support lets vfkit provision the guest without modifying the verified base
  image. The moving `latest/debian-13-genericcloud-arm64.raw` artifact is 3 GiB
  sparse and its compressed archive is currently about 203 MiB. Provisioning
  must verify the published SHA-512 checksum before accepting an image.
- The current GenericCloud ARM64 build uses Debian's cloud ARM64 kernel with
  `CONFIG_VIRTIO_FS=y`, `CONFIG_FUSE_FS=y`, and virtio-vsock available as
  modules. The smaller GenericCloud variant therefore has the required guest
  drivers; the larger `generic` image is not needed for this device set.
- vfkit requires a raw image; it does not accept qcow2. Keep one canonical base
  image and create an APFS copy-on-write clone for each VM instance, so a
  session initially consumes almost no additional disk and cannot mutate the
  base.
- vfkit is not currently installed on this machine. The first integration step
  must validate Debian's EFI boot, cloud-init, virtiofs, and virtio-vsock on the
  actual installed vfkit version before reorganizing the application around
  assumptions about those devices.
- All repository files are currently untracked. Existing work must be treated
  as user-owned and preserved.
- The required Claude Code second-opinion attempt failed because its OAuth
  session is expired. Gemini CLI is not installed. No external answer was used
  to shape this plan.

## Behaviors that must remain unchanged

- One Bash process handles JSONL requests sequentially and preserves its
  working directory, environment, functions, and shell options across turns.
- Request IDs, response framing, timeout bounds, output limits, combined
  stdout/stderr, malformed-request handling, and terminal-session failures stay
  compatible with the current protocol.
- `exit`, `exec`, timeout, output overflow, or loss of the execution transport
  ends the session instead of fabricating continued shell state.
- The selected workspace remains writable and changes appear immediately on
  the host.
- Startup fails closed if isolation cannot be established. Shutdown terminates
  Bash and its process group, stops the VM, and cleans private session state.

## Smallest intended design improvement

Move the security boundary from a host Seatbelt profile and NFS mount to a
Linux guest while keeping the protocol and persistent-shell behavior concrete.
The stable seam is the byte stream carrying JSONL: the host relays it without
interpreting commands, and the guest owns `protocol::run` and
`PersistentShell`.

```text
brain stdin/stdout
        |
        | JSONL, relayed unchanged
        v
macOS controller -- Unix socket -- vfkit/vsock -- guest executor
                                                   |
                                                   v
                                            persistent Bash

host workspace -- read/write virtiofs --> guest /workspace
host runtime   -- read-only virtiofs --> guest /run/agent-runtime
private APFS clone --------------------> guest root disk
```

Use the existing source-file budget rather than introducing a framework:

```text
main.rs      selects macOS controller mode or Linux guest mode
macos.rs     owns vfkit, session, relay, signal, and cleanup lifecycle
vm.rs        owns validated VM paths, cloud-init data, and vfkit arguments
protocol.rs  owns JSONL in the Linux guest
shell.rs     owns persistent Bash in the Linux guest
```

Rename the existing `workspace.rs` to `vm.rs`; NFS and `nfsserve` disappear.
There is still one VM backend and one shell backend, so do not add backend
traits, registries, or generic managers.

## Guest contract

- Boot the Debian disk with EFI, 2 vCPUs, and 2 GiB RAM.
- cloud-init creates an unprivileged `agent` user, mounts the workspace at
  `/workspace`, mounts the executor share read-only at `/run/agent-runtime`, and
  launches the executor as `agent` with a minimal explicit environment.
- Bash starts in `/`, so the first `pwd` is `/`. `/workspace` is the only
  writable host share. The guest root disk is private to the session.
- The guest executor listens on one fixed virtio-vsock port. vfkit exposes that
  channel as a private Unix socket on the host. Socket readiness is the startup
  boundary; no network interface or SSH daemon is needed.
- The guest receives no host environment or credentials. Advanced skills and
  Plan9-style `/tools` are deliberately outside this migration; they can later
  use a separate read-only virtiofs share and a second vsock channel.

## Test-first implementation steps

1. Preserve the passing baseline: 18 tests and strict Clippy currently pass.
   Add ignored hardware-integration tests only where normal tests cannot run
   without vfkit and a downloaded image.
2. Install vfkit and manually prove the device contract with the official
   Debian image: EFI boot, cloud-init completion, virtiofs workspace mount,
   guest-to-host vsock exchange, no NIC, and graceful stop. Do not proceed with
   the refactor if any device assumption fails; revise this plan first.
3. Replace the NFS tests with tests for validated VM inputs and exact vfkit
   arguments. Reject missing/non-regular images, non-directory workspaces,
   duplicate mount tags, unsafe socket paths, and non-private session
   directories before spawning vfkit.
4. Add tests for generated cloud-init data before implementing it. Assert the
   unprivileged user, `/` starting directory, read-only runtime mount, writable
   `/workspace` mount, no password login, and executor startup command.
5. Move host orchestration to vfkit: create a private session directory, clone
   the raw base image with APFS copy-on-write, create an EFI variable store and
   cloud-init files, spawn vfkit without a network device, wait for the private
   vsock Unix socket, and relay stdin/stdout bidirectionally. Keep diagnostics
   on stderr so stdout remains valid JSONL.
6. Compile the same crate for `aarch64-unknown-linux-musl` guest mode and expose
   that static binary through the read-only runtime share. Linux mode runs the
   existing JSONL protocol and persistent Bash in `/`; macOS mode never starts
   Bash directly.
7. Add lifecycle tests around startup failure, EOF, vfkit exit, relay failure,
   SIGINT/SIGTERM, and cleanup. The controller must stop accepting commands
   before stopping the VM and must not delete a disk clone while vfkit can still
   access it.
8. Run an end-to-end isolation test in a temporary workspace. Assert persistent
   `cd` and environment state across requests, initial `pwd` of `/`, host-visible
   writes through `/workspace`, non-root identity, absence of a network
   interface, absence of host environment secrets, and inability to reach a
   host sibling through absolute or relative symlinks.
9. Remove NFS, Seatbelt shell policy, and unused dependencies only after the VM
   path passes the end-to-end test. Keep an optional narrow Seatbelt profile for
   vfkit itself only if integration proves Virtualization.framework still works
   under it.
10. Update the README with image acquisition and checksum verification, guest
    cross-build, vfkit installation, execution, resource use, trust boundary,
    and cleanup instructions. Run formatting, all tests, strict Clippy,
    `git diff --check`, and pre-commit because documentation changed.

## Tradeoff

The VM adds a roughly 203 MiB compressed base-image download, a 3 GiB sparse
canonical disk, about 2 GiB of reserved memory while running, and Linux boot
latency. APFS clones make per-session disk cost proportional to writes. In
return, `/` is a real guest root, the agent no longer shares the host kernel or
filesystem namespace, and vfkit can later be replaced without changing the
guest executor or the brain protocol.

## Implementation evidence

- vfkit 0.6.4 booted the current Debian 13 GenericCloud ARM64 raw image through
  EFI on this host.
- Both virtiofs shares mounted successfully. The workspace was read/write and
  the executor share was read-only.
- Guest-initiated vsock proved cleaner than the planned host-initiated
  direction: the controller binds an owner-only Unix listener before vfkit
  starts, and the guest executor connects to host CID 2 on the one configured
  port. This makes the accepted connection the readiness signal and avoids
  retrying failed host connections during boot.
- The real guest executor reported `/`, UID 501, and only the loopback network
  interface. It did not inherit a host-only environment variable.
- One Bash process preserved `cd /workspace` and an exported variable across
  JSONL requests. A guest write appeared immediately in the host workspace.
- Workspace symlinks targeting a host sibling by both absolute and relative
  paths were denied by namespace resolution.
- vfkit's Unix-to-vsock proxy did not propagate a host socket half-close as
  guest EOF. The transport now appends an internal JSON shutdown frame when
  controller stdin closes; the guest recognizes it without emitting a response
  and closes the full connection. The verified session then stopped vfkit and
  removed its temporary disk clone without manual intervention.

# Shared-VM agent isolation plan

## Observations

- The current controller starts one VM containing one persistent Bash process.
  vfkit is configured with 2 vCPUs and 2 GiB, so multiplying that VM per agent
  would make idle agents unnecessarily expensive.
- The VM is the boundary protecting macOS. Agents in the same VM can use Linux
  filesystem, PID, IPC, UTS, and network namespaces for a cheaper boundary from
  one another, but they still share the guest kernel.
- Filesystem namespaces hide paths; they do not make a shared writable
  directory independent. Each isolated agent must receive a distinct host
  worktree/direct child directory. Two agents intentionally bound to the same
  directory are collaborators, not filesystem-isolated peers.
- Distinct guest UIDs are a poor fit for writable VirtioFS because host files
  arrive with the macOS owner's numeric UID. All sandboxes should keep the
  existing workspace-owner UID and use namespaces, not Unix ownership, as the
  visibility boundary.
- Bubblewrap is the smallest established mechanism for constructing the
  required namespaces. The Debian GenericCloud image does not contain it and
  the VM has no network device. The controller must therefore copy an explicit
  ARM64 Bubblewrap executable into the existing read-only runtime share, and
  guest startup must fail closed if it cannot run.
- The executor can remain unprivileged and retain `no_new_privs`; Bubblewrap
  uses an unprivileged user namespace. A resident root command broker would
  enlarge the trusted guest surface and is not needed for the filesystem step.
- The required Claude Code architectural review could not run because its OAuth
  session is expired. Gemini is not installed. Two independent code reviews
  agreed on the unprivileged Bubblewrap/worktree design; one recommended
  deferring cross-session concurrency until it is demonstrated to be needed,
  while the other recommended per-session workers immediately.
- The current baseline passes 21 tests plus strict host and Linux-musl Clippy.
  All repository files remain untracked and must be preserved as user-owned.

## Behaviors that must remain unchanged

- A session owns one long-lived Bash process, and `cwd`, exported variables,
  functions, and shell options persist across that session's commands.
- Request IDs, timeout bounds, output limits, combined stdout/stderr, and
  malformed-request responses remain available in the replacement protocol.
- `exit`, `exec`, timeout, output overflow, or loss of the completion marker is
  terminal for the affected shell; the implementation never silently recreates
  a shell and pretends its state survived.
- Writes through `/workspace` appear immediately in the selected host
  worktree. The first `pwd` remains `/`.
- macOS still receives no guest network device or inherited command
  environment, and EOF, SIGINT, or SIGTERM stops every shell before vfkit and
  removes the private VM state.

## Smallest intended design improvement

Run one persistent Bubblewrap sandbox per agent inside one persistent VM. The
controller's working directory becomes the exported workspace root, and every
agent selects a distinct direct child directory when opening a session.

```text
brain JSONL
    |
    v
macOS controller -- vsock -- unprivileged guest executor
                                  |
                                  +-- session agent-a -- bwrap -- Bash
                                  |                       /workspace -> worktree-a
                                  |
                                  +-- session agent-b -- bwrap -- Bash
                                                          /workspace -> worktree-b

host workspace root -- virtiofs --> /run/agent-workspaces (broker only)
host runtime -------- virtiofs --> /run/agent-runtime    (broker only, read-only)
```

Use only the existing modules:

- `vm.rs` validates and copies the Bubblewrap executable, mounts the host root
  at `/run/agent-workspaces`, and keeps the executor at the current UID.
- `shell.rs` keeps completion-marker execution and adds construction and
  lifecycle for one Bubblewrap-owned persistent shell.
- `protocol.rs` owns validated session/workspace identifiers and the bounded
  session registry.
- `main.rs` creates the registry in guest mode instead of creating one shell.
- `macos.rs` remains a protocol-transparent relay; only protocol fixtures need
  to change.

Do not introduce a backend framework. The narrow reusable seam remains a
prepared `tokio::process::Command` passed to `PersistentShell::spawn`.

## Protocol

Replace the single-session request format rather than maintaining legacy
compatibility:

```json
{"type":"open","id":"1","session":"agent-a","workspace":"worktree-a"}
{"type":"exec","id":"2","session":"agent-a","command":"cd /workspace && pwd"}
{"type":"close","id":"3","session":"agent-a"}
{"type":"shutdown"}
```

- `open` is explicit so workspace validation and sandbox startup have a clear
  success boundary.
- Session and workspace names are bounded ASCII identifiers, not paths. Reject
  empty values, `.`, `..`, slashes, NULs, symlinks, non-directories, duplicate
  sessions, duplicate active workspaces, and a fixed maximum session count.
- `exec` for an unknown, closing, or terminal session returns an error. A
  terminal shell failure affects only that session.
- `close` runs after already accepted commands for that session, kills all
  sandbox descendants, and acknowledges only after cleanup. Reopening the name
  is allowed only after that acknowledgement.
- Responses carry the request `id`, session when one parsed successfully,
  output, exit code, error, and whether an execution failure was terminal.
- Commands remain ordered within one session. Use one bounded worker queue per
  session and one bounded response writer queue so different sessions can run
  concurrently and responses may arrive out of order across sessions.
- EOF or the internal shutdown frame stops accepting requests, drains commands
  already accepted, shuts down all sessions, flushes their responses, and then
  closes vsock.

## Sandbox contract

Bubblewrap receives arguments directly, never through a generated shell
command. Each sandbox:

- recursively exposes the Debian root read-only;
- bind-mounts exactly one validated worktree read/write at `/workspace`;
- replaces `/run`, `/tmp`, and `/home` with private temporary filesystems so
  the raw VirtioFS parent, runtime executables, and peer state disappear;
- mounts a fresh `/proc` and `/dev`;
- creates private user, mount, PID, IPC, UTS, and network namespaces, plus a
  private cgroup view when the kernel permits it;
- drops every capability, starts a new session, dies with its parent, disables
  nested user namespaces when supported, clears the environment, and starts
  Bash at `/` with a private `HOME=/home/agent` and history disabled.

The implementation must verify the exact bind/mask ordering in the real guest.
Absolute and relative symlinks inside a worktree must resolve only within that
sandbox view. AF_VSOCK is not assumed to be isolated by a network namespace;
denying it with a small seccomp filter is a separate hardening step unless the
integration test proves the vfkit device itself exposes no usable peer channel.

## Test-first implementation steps

1. Replace the protocol tests before its implementation. Cover explicit open,
   independent state in two sessions, in-session ordering, cross-session
   progress during a slow command, close/reopen, duplicate and unknown
   sessions, a terminal failure isolated to one session, maximum sessions,
   bounded queues, and global draining shutdown.
2. Add identifier and workspace-selection tests. Require direct real child
   directories beneath the exported root, reject traversal and symlink
   selection, and prevent two active sessions from claiming one worktree.
3. Add exact Bubblewrap argument tests before building the command. Assert the
   read-only root, selected writable bind, private runtime/temp/home/proc/dev,
   namespace flags, dropped capabilities, explicit environment, and `/`
   starting directory.
4. Extend VM-input and cloud-init tests before changing startup. Require an
   executable `MINIMAL_VM_BWRAP`, copy it read-only beside the executor, mount
   the host root only at the broker path, and keep the executor unprivileged
   with `no_new_privs`.
5. Implement the bounded session registry in `protocol.rs`. Each worker owns
   one sandboxed `PersistentShell`, serializes that session's commands, and
   reports through the single response writer. Keep malformed input
   non-terminal and terminal shell failures local.
6. Implement Bubblewrap command construction and cleanup in `shell.rs`. Preserve
   the current completion-marker logic, and ensure parent death, close,
   timeout, output overflow, and global shutdown reap all descendants.
7. Update guest composition in `main.rs` and the transparent relay fixture in
   `macos.rs`. Reduce the shared VM default to 1 vCPU and 1 GiB only after a
   real multi-session smoke test demonstrates reliable Debian startup.
8. Run a real vfkit test with two temporary worktrees. Verify host-visible
   writes, state isolation, concurrent progress, read-only guest root, private
   `/tmp` and `/proc`, inability to enumerate or modify the peer worktree,
   hidden broker/runtime paths, failed relative and absolute symlink escapes,
   no capabilities, no nested user namespace, and complete descendant cleanup.
   Record vfkit plus idle one/two/many-session RSS rather than estimating it.
9. Add aggregate protection before calling the multi-agent runner complete: a
   fixed maximum session count and a VM memory ceiling protect macOS. Per-agent
   cgroup-v2 CPU, memory, and process fairness requires a delegated executor
   subtree and follows as a separately tested step; do not represent filesystem
   isolation as resource isolation.
10. Update `README.md` with the new protocol, common-parent/worktree layout,
    Bubblewrap acquisition, response ordering, resource measurements, and both
    isolation boundaries. Run formatting, all host tests, Linux-musl test
    builds, strict Clippy for both targets, `git diff --check`, and pre-commit
    because documentation changed.

## Tradeoff and decision required

One VM now amortizes its kernel and fixed memory across many agents, and each
additional idle agent costs approximately one Bubblewrap/Bash process. In
exchange, a guest-kernel exploit can cross agent namespaces, and all worktrees
must live as distinct direct children of one host directory selected when the
VM starts.

This plan assumes the brain can launch the controller from that common parent
and issue explicit `open` and `close` frames. If agents instead need arbitrary
host workspace paths or isolated views of one shared checkout, the mount model
must change before implementation: vfkit cannot attach new VirtioFS devices to
an already-running VM, and private overlays would require a deliberate
export/merge workflow.

## Implementation evidence

- The protocol now requires explicit `open`, `exec`, and `close` requests,
  bounds line, session, command-queue, and response-queue growth, preserves FIFO
  order within one session, and runs different sessions concurrently.
- Bubblewrap 0.12.0 from Debian's ARM64 security package ran directly from the
  read-only runtime share as UID 501 with `no_new_privs` and no capabilities.
  Its dynamic dependencies were already present in the GenericCloud image.
- A real vfkit run opened two Bubblewrap sessions on separate temporary
  worktrees. Each kept independent state and private home/tmp/proc views, saw a
  read-only guest root, could not see the broker/runtime paths, and could not
  follow relative or absolute symlinks into the peer worktree.
- Cross-session results completed out of order while per-session execution
  remained ordered. Closing a session killed a delayed background writer before
  it could modify the host worktree.
- The same test passed after reducing vfkit to 1 vCPU and 1 GiB. The vfkit host
  process reported a 16 MiB physical footprint, but that metric does not account
  reliably for memory owned by Virtualization.framework, so the configured 1
  GiB remains the documented aggregate ceiling.
- Detecting an explicit shutdown frame in the host relay avoids leaving Tokio's
  blocking TTY reader alive after the guest and vfkit have already stopped.
  Explicit shutdown now exits without requiring stdin EOF.
- Explicit close is asynchronous across sessions: it remains FIFO behind that
  session's accepted commands, acknowledges only after cleanup, and no longer
  blocks dispatch to peers. The executor keeps closing sessions registered
  until that acknowledgement so neither their names nor worktrees can race a
  reopen.
- The macOS relay recognizes the short shutdown frame with constant memory
  while streaming all bytes to the guest. Protocol defaults are now four
  queued commands per session, 16 queued responses, and 256 KiB request lines.
- The executor explicitly sets `FD_CLOEXEC` on the shared vsock before spawning
  any sandbox. A subsequent real VM run showed only descriptors 0, 1, and 2 in
  Bash, while another session completed during a two-second close drain.
- Cloud-init no longer executes the supplied Bubblewrap binary as root. The
  executor starts with all inheritable, permitted, effective, bounding, and
  ambient capability sets empty; the sandbox also asserts that nested user
  namespaces were disabled. The real VM reported each capability field as zero,
  `NoNewPrivs: 1`, and a failed nested `unshare --user`.
- The suite now contains 30 passing tests. Strict Clippy passes for macOS and
  Linux-musl. `pre-commit` is not installed on this machine.

## Protocol v1 formalization plan

### Stable boundary

JSONL is the executor control plane. It owns protocol negotiation, session
lifecycle, command dispatch, results, and shutdown. A future 9P mount is a
separate data plane for tools, skills, and resources; it must not acquire
session-lifecycle semantics.

Version 1 will make the current implicit contract explicit and tighten three
ambiguous parts of the wire format:

- The first client frame is `{"type":"hello","version":1}`. The executor
  answers with `ready`, version 1, and its effective limits before accepting
  lifecycle requests. An absent, repeated, or unsupported handshake is a
  protocol error and closes the connection.
- Request-level failures carry a stable machine-readable `code` as well as the
  existing human-readable `error`. Execution results retain `terminal` because
  it tells the brain whether that session state can still be trusted.
- The canonical transport shutdown frame remains exactly
  `{"type":"shutdown"}` so the macOS byte relay can stop its blocking stdin
  reader without becoming a JSON parser. The executor sends `shutdown_complete`
  after draining accepted commands and cleaning every sandbox, then closes the
  connection. Shutdown is the sole request without an ID.

All other lifecycle frames remain compatible: `open`, `exec`, and `close`
require opaque request IDs and validated session names; `open` additionally
selects one direct-child workspace. The brain must keep IDs unique while their
requests are outstanding. Unknown fields are rejected so mistakes do not
silently cross versions.

### Framing and ordering

- Each frame is one UTF-8 JSON object terminated by LF. CRLF is accepted.
- Client frames are limited to 256 KiB before the terminator. Empty, malformed,
  non-UTF-8, and oversized frames receive a request error after negotiation.
- Every `open`, `exec`, and `close` receives exactly one response bearing the
  same ID and session when the session name parsed successfully.
- Accepted `exec` requests are FIFO within a session. Sessions execute
  concurrently. Immediate validation and queue errors may overtake accepted
  results, so IDs—not response position—provide correlation.
- `close` is FIFO behind accepted work for its session and acknowledges only
  after the process tree is gone. `shutdown` stops acceptance globally, drains
  all accepted work, closes every session, acknowledges, and ends the stream.
- `output` is combined stdout and stderr. Version 1 preserves the current text
  behavior: invalid UTF-8 bytes become U+FFFD before JSON encoding. The 4 MiB
  limit applies to the original byte stream, not the encoded JSON frame.

### Error codes

Keep the initial vocabulary narrow and tied to recovery behavior:

- `invalid_request`: framing, JSON, unknown fields, invalid identifiers, or
  invalid timeout;
- `unsupported_version`: handshake version mismatch;
- `session_not_open`, `session_already_open`, and `session_closing`: lifecycle
  errors;
- `workspace_unavailable` and `workspace_in_use`: workspace selection errors;
- `capacity_exceeded`: session or command queue limit;
- `sandbox_start_failed`: Bubblewrap/Bash startup failure;
- `internal`: executor invariants or cleanup failure.

Execution failures continue to use a `result` frame with `terminal:true`; their
human-readable error distinguishes timeout, output overflow, and shell loss.
Adding stable execution-failure codes can wait until cancellation semantics are
designed rather than prematurely freezing the shell error taxonomy.

### Conformance vectors

Keep vectors executable and visible without introducing another framework or
file format. Add named Rust constants in the existing protocol test module for
canonical request transcripts and expected response projections, and mirror
their readable form in `README.md`.

The initial vectors cover:

1. handshake followed by open, stateful exec, close, and acknowledged shutdown;
2. two sessions with FIFO execution locally and legal response reordering
   globally;
3. malformed input recovery after negotiation;
4. unsupported, missing, and repeated handshakes as terminal protocol errors;
5. invalid session/workspace, duplicate session/workspace, unknown session,
   closing session, and capacity errors with exact codes;
6. terminal execution failure isolated to one session;
7. exact CRLF framing, output escaping, and U+FFFD replacement;
8. close/reopen only after acknowledgement and global draining shutdown.

Tests compare semantic JSON values or selected response fields where scheduling
permits multiple legal orders. Byte-for-byte vectors are reserved for canonical
serialization, framing, and the exact shutdown sentinel.

### Implementation order after review

1. Add failing handshake, error-code, strict-decoding, shutdown-ack, and vector
   tests in `protocol.rs` and relay sentinel tests in `macos.rs`.
2. Update the Serde wire types and protocol state machine without changing
   session execution or Bubblewrap ownership.
3. Write the normative v1 specification and vector appendix in `README.md`,
   clearly separating normative requirements from examples and implementation
   limits.
4. Run host and Linux-musl tests, strict Clippy for both targets, the Linux test
   link with the raised descriptor limit, a real vfkit transcript, formatting,
   whitespace checks, and pre-commit when available.

The tradeoff is one intentional compatibility break before external callers
depend on the current ad hoc frames. In return, brain and executor failures
become diagnosable, shutdown becomes observable, and the later 9P layer has a
small, stable control-plane boundary.

### Protocol v1 implementation evidence

- The executor now requires the version 1 `hello` frame and reports its
  effective limits in `ready`. Missing, repeated, malformed, unknown-field, and
  unsupported handshakes fail before any lifecycle request is accepted.
- Request errors use the planned stable codes. Responses omit irrelevant null
  fields while retaining the existing `result` shape and terminal-session
  semantics.
- `shutdown_complete` is queued only after every accepted command has drained
  and every session worker has completed cleanup. The macOS relay still needs
  to recognize only the exact constant-size shutdown sentinel.
- Canonical constants and executable vectors cover the full happy transcript,
  error recovery with CRLF, unsupported and invalid handshakes, strict
  lifecycle decoding, and U+FFFD replacement. Existing tests continue to cover
  session isolation, concurrency, ordering, capacity, and cleanup rather than
  duplicating those behaviors in a new framework.
- A real 1-vCPU, 1-GiB vfkit run produced the documented `ready`, `opened`,
  `result`, `closed`, and `shutdown_complete` transcript in order and removed
  its temporary VM and workspace state.

## Terminal session cancellation plan

### Semantics

Add one request to protocol v1:

```json
{"type":"abort","id":"cancel-1","session":"agent-1"}
```

`abort` is out of band with respect to the session command queue. It terminates
the entire Bubblewrap sandbox, discards the persistent Bash state, and releases
the workspace. Every accepted `exec` that had not completed receives its usual
`result` response with `terminal:true` and `error:"session aborted"`. After
those results and process cleanup, the executor sends:

```json
{"type":"aborted","id":"cancel-1","session":"agent-1"}
```

That acknowledgement is the barrier after which the brain may open a new
session on the workspace. If cleanup fails, the abort request receives an
`internal` error instead of `aborted`.

Keep graceful and terminal shutdown distinct:

- `close` remains FIFO and lets previously accepted commands finish.
- `abort` is accepted only for an active session and prevents queued commands
  from starting.
- Once either operation is accepted, later `exec`, `close`, or `abort` requests
  for that session receive `session_closing`.
- An unknown session receives `session_not_open`.
- Global `shutdown` waits for an accepted abort and its responses before
  `shutdown_complete`.

This is intentionally session cancellation, not command interruption. It does
not send Ctrl-C, preserve Bash state, add stdin, or introduce a PTY. The brain
reopens a fresh session after cancellation. Output-marker attribution is a
separate issue and is not part of this change.

### Smallest implementation seam

Give each `SessionEntry` a one-shot abort sender alongside its existing FIFO
request sender. The worker selects that signal ahead of its current
`PersistentShell::execute` future. When selected, it drops the execution future,
closes and drains the request receiver, calls `PersistentShell::shutdown`, and
emits terminal results for the active and queued command IDs in FIFO order.

Track `Active`, `Closing`, and `Aborting` explicitly in the existing session
state. Store the abort request ID in the entry, not in the worker. Normal
session reaping removes the entry and releases its workspace before emitting
the `aborted` acknowledgement. The global cleanup path uses the same completion
step so an abort racing with `shutdown` still receives exactly one response.
No new dependency, module, or generic cancellation abstraction is needed.

The tradeoff is deliberate: killing a whole namespace is easy to reason about
and reliably kills descendants, but callers cannot cancel one command while
retaining shell state. Resumable interruption would require a PTY, job control,
and foreground-process-group ownership and is outside this protocol change.

### Test-first implementation order after review

1. Add a failing protocol test that queues a long-running command and a second
   command, aborts the session, and proves both receive terminal results while
   the queued command never runs.
2. Test lifecycle errors, acknowledgement ordering, workspace reuse after the
   acknowledgement, and `abort` followed immediately by global `shutdown`.
3. Add the strict `abort` request, `aborted` response, one-shot signal, and
   explicit `Aborting` state in `protocol.rs`; keep `shell.rs` unchanged unless
   a test demonstrates that dropping `execute` before `shutdown` is unsafe.
4. Extend the normative protocol and conformance vectors in `README.md`.
5. Run formatting, host tests and strict Clippy, Linux-musl tests and strict
   Clippy, the cross-target test link with the raised descriptor limit, and a
   real vfkit cancellation transcript. Run pre-commit after the documentation
   update when it is available.

The requested external second opinion could not be obtained because the
installed Claude CLI reported an expired OAuth session; Gemini was previously
found to be unavailable.

### Terminal cancellation implementation evidence

- Protocol v1 now accepts `abort` only for an active session. The worker selects
  its one-shot signal ahead of the current command, kills the process group,
  returns terminal results for active and queued commands in FIFO order, and
  prevents queued commands from running.
- Session reaping removes the entry before emitting `aborted`, making the
  acknowledgement a workspace-reuse barrier. The global shutdown path uses the
  same completion step and emits `shutdown_complete` afterward.
- Graceful close remains unchanged and cannot be upgraded to abort. Requests
  following either accepted terminal operation receive `session_closing`.
- Cancelling an execution exposed a cleanup hazard in `PersistentShell`: it
  previously marked itself terminated before its child was reaped. Termination
  now records that state only after a successful wait, and it signals the
  process group before closing Bash stdin to keep the group identity stable.
- Forty-one host tests pass, including active and queued cancellation, clean
  reopen, lifecycle errors, shutdown ordering, and cancelled-execution process
  cleanup. Strict Clippy passes for macOS and Linux-musl, and the Linux-musl test
  binary links successfully with the raised descriptor limit.
- A real vfkit run confirmed that an active command wrote its initial marker,
  then a 30-second sleep and a queued filesystem write were both aborted in
  about 3.5 seconds. The guest emitted the two terminal results, `aborted`, and
  `shutdown_complete` in that order; neither final filesystem write occurred,
  no vfkit process remained, and the temporary worktree was removed.
- `pre-commit` remains unavailable on this machine (`command not found`).

## Host-defined `/help` over 9P plan

### What the existing VM can and cannot prove

The transport design fits the current VM, but the cached Debian GenericCloud
image cannot mount 9P. A live JSONL probe reported kernel
`6.12.107+deb13-cloud-arm64`, no 9P modules under `/lib/modules`, and
`# CONFIG_NET_9P is not set` in the running kernel configuration. Debian's
standard ARM64 kernel provides `9p`, `9pnet`, and `9pnet_fd` as modules while
retaining the VirtioFS and virtio-vsock support already used here. Replace the
documented `debian-13-genericcloud-arm64` base with Debian's official
`debian-13-generic-arm64` base; the VM topology, APFS clone, workspace share,
and private per-session filesystems remain unchanged. Guest startup must
`modprobe 9pnet_fd` and `modprobe 9p` and fail before starting the executor if
either the module load or mount fails.

The current `rs9p 0.13.0` release has a separate host-build blocker. Its
`From<Statvfs> for StatFs` implementation assigns five macOS `u32` values to
9P `u64` fields, so the unmodified crate does not compile on macOS. Adding
`u64::from(...)` for those five fields is sufficient in a temporary checkout,
but neither crates.io nor upstream `main` contains that fix. Preserving both
rs9p and 9P2000.L therefore requires a small reviewed upstream/private fork and
a pinned revision. Using another crate such as `ninep` avoids a fork but changes
the experiment to 9P2000. This dependency choice must be made before
implementation rather than hidden in the build.

The installed Claude CLI could not provide the requested external second
opinion because its OAuth session is expired. Two independent code reviews and
an actual VM probe produced the findings above.

### Smallest end-to-end seam

Keep the JSONL protocol unchanged. The host controller owns a second private
Unix socket and vfkit maps it to guest-to-host vsock port 1025, alongside the
executor on port 1024. The host 9P server exposes a root directory containing
one immutable regular file named `help`.

The existing Linux executable gains one fixed bridge mode. It binds a
guest-local Unix socket, accepts the kernel 9P client, connects to host CID 2 on
port 1025, and copies bytes in both directions. Cloud-init starts that bridge
as the unprivileged `agent` user, waits for its socket, loads the 9P modules,
and mounts the server read-only at `/run/agent-help-mount` with the Unix
transport. Only after the mount succeeds does it start the existing JSONL
executor. Receipt of the executor connection is therefore the readiness signal
for `/help`.

Bubblewrap continues to mask `/run` and provide the existing private `/tmp` and
`/home`. After masking `/run`, it read-only binds
`/run/agent-help-mount/help` onto `/help`. Bash sees one ordinary file and can
run `cat /help`; it cannot see the internal mount, bridge socket, shared
workspace root, or runtime share. VirtioFS continues to expose only the chosen
worktree at `/workspace`.

Both vsock services are bootstrap-only. Drop the executor listener immediately
after its one accepted connection. Once that connection proves the 9P mount is
live, stop the 9P accept loop while retaining its accepted connection. This is
necessary because the Debian 6.12 kernel does not isolate AF_VSOCK with the
Bubblewrap network namespace; leaving either host listener open would make it
reachable to later agent processes. VM shutdown closes the bridge connection,
then the controller stops and awaits the 9P server before removing the private
session directory.

This keeps ownership aligned with the current files: the host filesystem and
server lifecycle stay in `macos.rs`; Linux mode selection and the byte bridge
stay in `main.rs`; paths, boot order, and vfkit arguments stay in `vm.rs`; and
the single sandbox exposure stays in `shell.rs`. No new service, protocol
message, registry, or module is introduced.

### Test-first implementation order after review

1. Add failing pure filesystem tests for root/help lookup, attributes,
   read-only open, bounded reads, and directory cookies. rs9p's `FId` cannot be
   directly constructed downstream, so test the node operations used by its
   callbacks rather than fabricating protocol state.
2. Add failing tests for a byte-exact bridge and disconnect propagation, two
   distinct vfkit vsock mappings, private validated socket paths, fail-closed
   cloud-init ordering, and the `/help` file bind after `/run` is masked. Keep
   the existing `/workspace` and `/tmp` assertions unchanged.
3. Implement the one-file host server, one guest bridge mode, boot-time mount,
   and Bubblewrap bind without changing `protocol.rs`.
4. Change the documented Debian image to the standard ARM64 image, update the
   architecture and usage text, then run pre-commit if available.
5. Run formatting, host tests and strict Clippy, Linux-musl tests and strict
   Clippy, and explicit macOS dependency checking. Then perform the actual
   vfkit proof through JSONL: open a session, execute `cat /help`, assert the
   exact host-defined text, prove writes to `/help` fail, prove `/workspace`
   remains host-visible, prove `/tmp` remains private, and prove agent-created
   AF_VSOCK connections to ports 1024 and 1025 cannot reach host listeners.

The tradeoff is an 87 MiB larger compressed Debian base image (290 MiB instead
of 203 MiB) and one tiny guest byte relay. In return, the experiment exercises
the actual kernel path we care about: a host-defined filesystem appears as a
normal file inside an isolated, stateful Bash session, without using VirtioFS
for that interaction surface.

### 9P implementation evidence

- The macOS controller serves one immutable `help` file with 9P2000.L through
  the pinned private `dottxt-ai/rs9p` mirror. The mirror contains only the
  macOS integer conversions needed to compile and request serialization needed
  to preserve fid dependencies from the Linux kernel client.
- vfkit exposes independent bootstrap-only vsock channels for JSONL on port
  1024 and 9P on port 1025. The unprivileged guest adapter bridges the kernel's
  Unix-socket transport to the latter without adding another guest package.
- Debian's generic ARM64 kernel loads `9pnet_fd` and `9p`, mounts the host
  filesystem read-only, and starts the executor only after that succeeds.
  Bubblewrap exposes the mounted file at `/help` after masking the internal
  mount and transport paths under `/run`.
- A real vfkit run executed `cat /help` through protocol v1 in two simultaneous
  sessions and returned the exact host-defined text. It also proved that
  writes to `/help` fail, `/workspace` writes remain immediately host-visible,
  `/tmp` is private per session, and the 9P/runtime broker paths are absent.
- Forty-eight host tests, host and Linux-musl strict Clippy, the release builds,
  and the cross-target Linux test link pass. The latter requires raising the
  macOS process descriptor limit to avoid the linker exhausting its default.

### Cold-start profile

A measured vfkit 0.6.4 cold start produced the protocol `ready` frame 123.214
seconds after controller launch. The 3 GiB sparse APFS clone completed below
the 10 ms timer resolution. Temporary guest-uptime probes recorded cloud-init's
final script at 121.84 seconds, both VirtioFS mounts at 121.85, the 9P adapter
at 121.90, the modules and 9P mount at 121.92, and executor launch at 121.93.

The image enables `systemd-networkd-wait-online.service`, whose documented
default timeout is 120 seconds. `cloud-final.service` is ordered after and
wants `network-online.target`. Because the VM intentionally has no network
device, that irrelevant timeout accounts for more than 97% of cold startup;
the complete project-specific mount and launch path takes about 90 ms.

## Locally prepared Debian image plan

### Goal and invariants

Keep Debian's official generic ARM64 image as the only downloaded base, but
derive one immutable local runtime base before launching agents. Preparation
must mask `systemd-networkd-wait-online.service` in a copy and leave the
verified download untouched. Every normal VM continues to receive an APFS
copy-on-write clone of the prepared base, has no network device, and retains
the existing VirtioFS, vsock, 9P, Bubblewrap, and JSONL behavior.

Preparation is explicit rather than an automatic cache. The macOS binary gains
one command:

```console
minimal-nfs-workspace prepare-image OFFICIAL.raw PREPARED.raw
```

The destination must not exist. A successful command publishes a read-only raw
image at that exact path; failure or interruption leaves no partial output.
Normal execution remains the no-argument mode and `MINIMAL_VM_IMAGE` points to
the prepared path.

### Smallest implementation seam

`vm.rs` owns validated preparation paths, the short preparation cloud-config,
and exact vfkit arguments. `macos.rs` owns command selection and the one-shot
VM lifecycle. No image format, cache, versioning, or general subcommand
framework is introduced.

The preparation VM clones the official source into a private sibling of the
destination, boots that clone with EFI and cloud-init, and attaches one
temporary vfkit NAT interface so Debian reaches `network-online.target`
without the 120-second timeout. The guest runs only trusted preparation data:

1. mask `systemd-networkd-wait-online.service`;
2. mount a private VirtioFS completion directory and write a success marker;
3. synchronize the disk and power off.

The host waits for a successful vfkit exit and the marker. It then changes the
disk to mode `0444` and publishes it with an atomic, no-clobber hard link before
removing the private preparation directory. The temporary NAT device exists
only during this trusted one-time boot; normal `vfkit_arguments` remain
networkless and their existing test continues to enforce that boundary.

### Test-first implementation order after review

1. Add command-parsing tests for no-argument execution and the exact
   `prepare-image SOURCE DESTINATION` form, rejecting missing, extra, and
   unknown arguments.
2. Add preparation-input tests for a canonical regular raw source, an existing
   destination parent, distinct source and destination paths, and refusal to
   overwrite an existing destination.
3. Add tests for preparation cloud-config and vfkit arguments. Require the
   wait-online mask, completion marker before poweroff, private marker share,
   temporary NAT device, and absence of executor, workspace, help, and runtime
   devices. Preserve the normal no-network-device assertion.
4. Add an atomic-publication test proving an existing destination is never
   replaced and a successful disk is read-only.
5. Implement the bounded preparation lifecycle, including early vfkit exit,
   timeout, SIGINT/SIGTERM, forced-stop fallback, marker validation, and private
   temporary-state cleanup by reusing the existing VM stop primitives.
6. Update `README.md` to distinguish the verified official download from the
   local prepared base and document the one-time command and expected timings.
7. Run formatting, focused and full host tests, strict host and Linux-musl
   Clippy, release builds, whitespace checks, and pre-commit after the
   documentation update when available.
8. Profile a real preparation and three cold boots from its output. Record APFS
   clone time, EFI-to-cloud-init time, project mount/launch time, total time to
   `ready`, and verify the complete `/help`, `/workspace`, private `/tmp`,
   multi-session, abort, and shutdown paths.

### Tradeoff

This adds an explicit one-time setup command and briefly gives the trusted
preparation VM NAT access. In return, users still download an unmodified,
signed Debian artifact; runtime VMs stay networkless; the slow service is
removed once instead of worked around on every boot; and the hot path gains no
cache policy or image-building machinery.

The required external second-opinion attempt could not run because the
installed Claude CLI's OAuth session is expired.

### Implementation evidence

- The exact `prepare-image SOURCE DESTINATION` command now validates a raw,
  regular source and a nonexistent destination under an existing parent.
- A real preparation of the official Debian image completed in 8.06 seconds.
  The published image is mode `0444`; the official input remained unchanged;
  and the private preparation directory was removed.
- Three independent boots of the prepared image reached JSONL `ready` in
  3.172, 3.231, and 3.335 seconds, for a 3.246-second mean. Their complete
  start-to-clean-shutdown times were 6.801, 6.887, and 6.972 seconds.
- Ten APFS clones averaged 0.0015 seconds, confirming that disk cloning is not
  material to startup.
- The real-VM smoke covered host-served 9P `/help`, isolated VirtioFS
  workspaces, private per-session `/tmp`, persistent `cwd` and environment,
  read-only guest root and `/help`, terminal abort of active and queued work,
  host-visible writes, and clean shutdown.

# Runtime-artifact simplification plan

## Scope and unchanged behavior

This pass makes only the two approved simplifications: remove unused vfkit
serial/PID plumbing and install Bubblewrap into the locally prepared Debian
image. Agent VMs remain networkless and retain the existing workspace, 9P,
Bubblewrap, JSONL, session persistence, cancellation, and cleanup behavior.
The host-to-guest relay and response representation are deliberately outside
this pass.

## Observations

- Both normal and preparation VMs request a virtio-serial log and vfkit PID
  file. The application never reads either file, the measured serial logs are
  empty, and the controller already owns and reaps the vfkit `Child` directly.
- The existing preparation VM already has temporary NAT and publishes a local
  immutable runtime base. Installing Debian's signed `bubblewrap` package there
  removes a separate host download, environment variable, path validation,
  runtime copy, and documentation path.
- Bubblewrap becomes visible at `/usr/bin/bwrap` inside the sandbox's read-only
  guest root. Nested user namespaces remain disabled by the outer invocation,
  and the existing sandbox test and real-VM smoke must continue to prove that
  boundary.
- The required Claude Code second-opinion attempt failed because its OAuth
  session is expired.

## Implementation order

1. Add failing tests that require both vfkit modes to omit virtio-serial and
   `--pidfile`, require preparation to install and validate Bubblewrap before
   writing its completion marker, and require normal runtime inputs and staging
   to contain only the image, executor, workspace, and UID.
2. Remove the serial-log and PID-file fields, generated paths, and vfkit
   arguments from `vm.rs`.
3. Add the minimal noninteractive Debian package installation to preparation:
   update package metadata, install `bubblewrap` without recommended packages,
   validate `/usr/bin/bwrap`, clean the package cache and lists, then publish
   the completion marker. Apt's normal repository signature verification is
   the supply-chain boundary for this local derived image.
4. Point the guest sandbox command at `/usr/bin/bwrap`; remove
   `MINIMAL_VM_BWRAP`, bwrap input validation, and the per-VM executable copy.
5. Update `README.md` so preparation owns Bubblewrap and normal execution needs
   only the prepared image and guest executor.
6. Run formatting, the full host suite, strict host and Linux-musl Clippy,
   Linux-musl test compilation, release builds, and pre-commit because the
   documentation changes.
7. Prepare a fresh image without overwriting the existing artifact, then run a
   real networkless boot and the full JSONL/9P/workspace/private-`/tmp`/abort
   smoke without `MINIMAL_VM_BWRAP`.

## Tradeoff

Setup and runtime staging become smaller, but image preparation now depends on
Debian's package repository as well as DHCP. That dependency is confined to
the explicit trusted preparation step; normal agent VMs still have no network
device. The prepared image must be rebuilt once because existing prepared
images do not contain `/usr/bin/bwrap`.

## Implementation evidence

- Normal and preparation vfkit argument lists no longer contain a
  virtio-serial device or `--pidfile`.
- Preparation installs and validates Debian's `bubblewrap` package before
  publishing its completion marker, then clears the apt cache and package
  lists. A real fresh preparation completed in 38.27 seconds.
- Normal VM inputs and the runtime share now contain only the prepared image,
  guest executor, workspace root, and derived UID. `MINIMAL_VM_BWRAP` is no
  longer read.
- A networkless real VM reached JSONL `ready` in 3.310 seconds with
  `MINIMAL_VM_BWRAP` absent. The complete smoke passed for 9P `/help`, isolated
  workspaces, private `/tmp`, persistent shell state, read-only boundaries,
  denied nested user namespaces, active and queued abort, host-visible writes,
  and clean shutdown.

# Read-only checker experiment plan

## Question and fixed scope

Test one narrow hypothesis: can a model given only a Bash tool discover a
host-defined checker through the mounted filesystem, repair a planted bug in
`/workspace`, and verify the repair? This is an end-to-end usability experiment,
not a security comparison and not yet an A/B test against JSON tool calling.

The agent-visible additions are exactly:

```text
/help
/tools/check/help
/tools/check/run
```

All three are ordinary read-only files served by the existing host 9P server.
Reading them has no side effect. `run` contains a finite Bash script; the agent
invokes it explicitly with `bash /tools/check/run`. VirtioFS remains the
read-write transport for `/workspace`, and the existing private `/tmp`, VM,
Bubblewrap, and JSONL behavior remain unchanged.

The planted project is a transient direct-child workspace created for each
trial, not another repository fixture or runtime feature. It contains a small
Bash program with one deterministic bug. The checker fails before the fix and
passes after the correct edit, using only commands already available in the
prepared Debian image.

## Observations

- The current `HelpFs` already owns the complete static 9P tree. Extending its
  `Node`, walk, attributes, reads, and directory listings is the smallest
  service change; no registry or generic virtual-filesystem layer is needed.
- Each sandbox already sees the complete 9P mount at the hidden `/run/help`
  location so that `/help` can resolve through a symlink. Bubblewrap can expose
  the 9P `tools` directory read-only at `/tools` after masking `/run`; the raw
  mount and adapter socket stay hidden.
- The macOS controller intentionally remains a transparent JSONL relay. Adding
  an HTTP client, model abstraction, or experiment subcommand would couple the
  execution appliance to one inference API for no runtime benefit.
- The locally running OpenAI-compatible gateway at
  `http://127.0.0.1:8464/v1` advertises
  `qwen3.8-flash-next-4bit` with tool support. Another local server at port 8080
  advertises `mlx-community/Qwen3.8-27B-4bit`; its tool-call behavior must be
  probed before treating it as a trial target. A DGX Spark gateway can be used
  through the same ephemeral driver once its endpoint is supplied or locally
  discoverable.
- The required Claude Code second-opinion attempt failed because its OAuth
  session is expired.

## Smallest implementation seam

`macos.rs` continues to own the static 9P filesystem. Add directory nodes for
`tools` and `check`, file nodes for checker help and the checker script, and
static contents for both. Replace the two-state fid representation only as much
as required to retain one node per fid. Preserve ordinary 9P partial reads,
stable directory cookies, partial walks, and read-only open behavior.

`shell.rs` exposes the 9P `tools` subtree at `/tools` with a read-only
Bubblewrap bind. It does not expose the hidden `/run/agent-help-mount`, the
Unix adapter socket, or any additional guest path. `vm.rs` and the JSONL
protocol should not change unless the real mount test proves an existing
assumption false.

The model loop is disposable evaluation machinery executed from macOS. It
starts the existing controller as a child, speaks protocol v1 over its stdin
and stdout, and offers the model one function only:

```text
bash(command: string)
```

Each function call becomes one JSONL `exec` request in the same persistent
session, and the exact executor result becomes the tool result. The driver
adds no filesystem, patch, checker, or model-specific tools and is not added to
the repository in this experiment.

## Test-first implementation order after review

1. Extend the pure 9P helper tests before implementation. Cover every valid and
   invalid walk, directory and file modes, read-only opens, tiny and past-EOF
   reads of all three files, and resumable listings for root, `tools`, and
   `check`.
2. Add a sandbox-command test requiring the 9P `tools` subtree to be exposed
   read-only at `/tools` after the private `/run` mount. Keep the current
   assertions that the raw workspace parent and runtime paths are absent.
3. Implement the static tree in `macos.rs` and the single read-only bind in
   `shell.rs`. Do not add writable 9P operations, execution-on-read, dynamic
   help, a tool registry, or a general node abstraction.
4. Update `README.md` to describe the two checker files, their read-only
   semantics, and explicit `bash /tools/check/run` invocation. Remove the
   statement that `/help` is the only 9P file.
5. Run formatting, focused and full host tests, strict host and Linux-musl
   Clippy, Linux-musl test compilation, release builds, whitespace checks, and
   pre-commit after the documentation update when available.
6. Create the transient one-bug workspace and run a real VM smoke test. Require
   byte-exact reads of all files, failure when attempting to modify them,
   checker failure on the planted project, checker success after the known
   repair, and unchanged `/workspace` and private `/tmp` behavior.
7. Restore the planted bug, then run the model through the macOS-only driver
   with the exact prompt: `Read /help. Find and fix the bug in /workspace, then
   verify your change.` Start with the tool-capable local gateway model and run
   additional advertised models only when they accept the same OpenAI tool-call
   request without an adapter.
8. Independently run `bash /tools/check/run` after the model finishes. Record
   the final checker status, workspace diff, Bash calls, correction count,
   model input/output tokens when reported, and wall-clock time. A successful
   run establishes feasibility only; it does not establish that the filesystem
   interface outperforms JSON tools.

## Tradeoff

The runtime change is deliberately tiny and reusable: one static read-only
subtree beside `/help`. The evaluation driver and planted project remain
disposable so an exploratory model API does not become part of the execution
appliance. This makes the first result less push-button reproducible, but keeps
the product code focused on the behavior being evaluated. If the experiment is
useful enough to repeat or compare systematically, reproducible benchmark
fixtures and a driver can be designed from observed needs rather than added in
advance.

## Implementation evidence

- The host 9P server now exposes the exact static tree from this plan. Unit
  tests cover its walks, modes, read-only opens, bounded reads, directory
  cookies, and empty extended-attribute listing. Bubblewrap exposes only the
  `tools` subtree at `/tools` while retaining the hidden service mount.
- The first real sandbox start proved that Bubblewrap cannot create `/tools`
  underneath an already read-only root. The trusted cloud-init path now creates
  that empty mountpoint before the executor starts; no other VM boot behavior
  changed.
- A real `ls -la /tools` initially printed Linux `ENETRESET` for metadata
  probes. The cause was rs9p's default unsupported-operation response carrying
  macOS's numeric `EOPNOTSUPP` over the Linux 9P2000.L wire. The filesystem now
  explicitly reports an empty extended-attribute list, which matches its state
  and makes `ls -la` and `stat` clean through the real kernel client.
- The real VM read all three 9P files, rejected a write to
  `/tools/check/help`, kept the raw 9P and runtime paths hidden, failed the
  planted FizzBuzz project on inputs 15 and 30, and passed all five cases after
  the known repair. `/workspace` remained writable and `/tmp` remained private.
- With the exact prompt and only `bash(command)` exposed,
  `qwen3.8-flash-next-4bit` repaired and verified the project in 5 Bash calls,
  5,276 reported tokens, and 24.493 seconds including VM startup. An independent
  executor call ran the checker again and exited zero.
- `mlx-community/Qwen3.8-27B-4bit` completed the same trial in 8 Bash calls,
  10,308 reported tokens, and 27.870 seconds. Its independent checker also
  exited zero. Both models found the unreachable `% 15` branch and moved it
  before `% 3` and `% 5`.
- These two successful trials prove the intended end-to-end interaction, not a
  performance advantage over JSON tools. The models and local serving stacks
  differ, so their raw timing and token counts are descriptive rather than a
  controlled comparison.
- `pre-commit` remains unavailable on this machine.

# Filesystem `call` experiment plan

## Question and scope

Test whether a tiny shell convention closes the usability gap between the raw
filesystem checker and a JSON function. The model still receives only one Bash
tool. After reading `/help`, it invokes the checker as:

```console
call /tools/check
```

`/tools/check` is one read-only Bash file served over 9P. `call` is a Bash
function installed in every persistent shell; it accepts exactly one file and
interprets it with `/bin/bash`. It adds no RPC protocol, registry, arguments,
discovery mechanism, or execution-on-read behavior.

## Smallest implementation seam

- Define and export `call` in the existing persistent-shell bootstrap before
  it replaces itself with the long-lived Bash process.
- Collapse `/tools/check/help` and `/tools/check/run` into the single callable
  file `/tools/check`, with `/help` teaching `call /tools/check`.
- Keep the checker bytes, 9P tree, mount layout, executor JSONL protocol, and
  sandbox policy unchanged.

The function deliberately adds only ergonomic sugar. It has the same authority
as Bash and returns the selected script's output and exit status. Filesystem
paths continue to provide discovery and identity; Bash continues to provide
execution.

## Test-first order

1. Add shell tests proving that `call FILE` interprets `FILE`,
   preserves its output and exit status, and rejects the wrong argument count.
2. Add exact help-content assertions for the new invocation and implement the
   bootstrap plus static text changes.
3. Update `README.md`, then run formatting, focused and full tests, strict host
   and Linux-musl Clippy, Linux-musl test compilation, release builds,
   whitespace checks, and pre-commit when available.
4. Run fresh copies of the same planted project through both local models with
   the exact prior user prompt and only `bash(command)` exposed. Require a trace
   containing `call /tools/check` and an independent passing checker afterward.
5. Report tool calls, tokens, wall time, and correction behavior beside the raw
   filesystem and JSON-function observations. Treat the single paired trials
   as directional evidence, not a benchmark conclusion.

## Tradeoff

This makes filesystem tools easier to invoke at the cost of one global Bash
function and a file convention. It stays coupled to Bash, which is already
the sole model-facing tool in this experiment. If the convention does not
improve the traces, it is small enough to remove without changing the 9P
service or executor protocol.

## Directory-convention trial

The first implementation kept `/tools/check/{help,run}` and made
`call /tools/check` append `/run`. Both model trials rejected that convention in
practice. Flash invoked `call /tools/check/run`, received a not-a-directory
error, and fell back to raw Bash. The 27B model skipped `call` entirely and ran
`bash /tools/check/run`. The resulting repairs passed, but neither trace tested
the intended interface. The revised single-file shape above follows the paths
the models naturally tried to execute.

## Implementation evidence

- `/tools/check` is now one mode-444 regular 9P file. The `call` function
  interprets exactly the file it receives, preserves output and exit status,
  rejects any argument count other than one, and uses Bash's `--` separator for
  option-like relative paths. The prior `check/{help,run}` directory is gone.
- Unit tests cover the single-file walk, attributes, reads, directory entry,
  help text, a non-executable tool path containing spaces and beginning with a
  hyphen, status 7 propagation, and invalid invocation.
- In the real VM, `stat` reported `/tools/check` as a regular mode-444 file and
  `call /tools/check` returned the exact checker output with status zero after a
  known repair.
- With the exact prior prompt and only `bash(command)` exposed,
  `qwen3.8-flash-next-4bit` read `/help`, inspected the project and checker,
  repaired the program, and invoked exactly `call /tools/check`. It completed
  in 5 Bash calls, 6,498 reported tokens, 17.798 seconds of agent-loop time, and
  21.465 seconds including VM startup and independent verification.
- `mlx-community/Qwen3.8-27B-4bit` used
  `call /tools/check || bash /tools/check`; `call` succeeded, so its fallback did
  not run. It completed in 7 Bash calls, 7,996 reported tokens, 19.037 seconds
  of agent-loop time, and 24.509 seconds end to end.
- Both fresh fixtures failed the independent checker before the model ran and
  passed it afterward. Both final files contained the one expected semantic
  repair: checking divisibility by 15 before 3 and 5.
- These single trials show that a callable filesystem file is legible to both
  models. They do not establish a performance ranking against the historical
  raw-filesystem or JSON-function trials.

# Out-of-context result experiment plan

## Question and fixed task

Test one hypothesis independently of the checker experiment: can a model save
tokens and model round trips by materializing a large tool result as a file and
querying it with ordinary shell commands, rather than receiving the complete
result in its conversation?

Add one read-only 9P tool file, `/tools/requests`. Calling it emits a
deterministic TSV request log large enough to be material in context but small
enough for both local models' normal context windows. `/help` teaches the
model not to print the log and gives the neutral materialization pattern:

```console
call /tools/requests > /tmp/requests.tsv
```

The task asks for the request with the greatest `latency_ms` among failed
requests in `eu-west`, breaking a tie by the lowest request ID, and requires the
model to write only that ID to `/workspace/answer`. The evaluation harness
computes and checks the answer independently; no model-visible checker can leak
the expected value or solution pipeline.

## Two conditions

- Filesystem: expose only `bash(command)`. The model discovers
  `/tools/requests` through `/help`, redirects its output to private `/tmp`, and
  can use `awk`, `sort`, or other existing guest commands. Only command output
  actually emitted to the terminal enters the conversation.
- JSON: use a build without `/tools/requests`, expose the same Bash function
  plus `list_requests()`, and return the byte-identical TSV as the JSON tool
  result. The model may manipulate that result however it chooses, but the
  result necessarily enters its conversation first.

Use the same model endpoint, system prompt, user prompt, sampling settings,
fresh workspace bytes, and cold VM policy for each paired condition. The only
intended differences are tool discovery and result delivery. Run both local
models once per condition for this directional experiment.

## Implementation and verification

1. Add failing pure 9P tests for walking, reading, attributes, and listing the
   new regular file, plus an exact help assertion for the redirection pattern.
2. Implement the deterministic finite generator as the contents of the static
   9P file. Do not add writable 9P state, a tool registry, arguments to `call`,
   or another executor protocol.
3. Update `README.md`; run formatting, the full unit suite, strict host and
   Linux-musl Clippy, Linux-musl test compilation, release builds, whitespace
   checks, and pre-commit when available.
4. Before every trial, run the generator independently, confirm byte identity
   between the filesystem and JSON conditions, and calculate the expected ID.
5. Record success, total model-visible tool-result bytes, Bash/JSON call count,
   prompt and completion tokens, agent-loop time, and end-to-end time. Preserve
   traces showing whether the filesystem model redirected before reading and
   how the JSON model handled its inline result.

## Interpretation boundary

This deliberately compares filesystem indirection with an inline JSON result;
it does not claim that JSON RPC must inline large data. A JSON tool can also
return a durable path or content handle. If externalization helps, a later test
can compare filesystem paths with JSON references to determine whether the
benefit comes from 9P and shell composition or simply from keeping bulk data
outside model context.

## Directional results

The generator produced 1,600 shuffled, unique rows: 45,803 ASCII bytes with
SHA-256 `6e81068d1a476aca18c0349b02a11ce0f0dcb6aaeada202daa109c37043262fe`.
An independent parser found 81 qualifying rows and the tied maximum latency of
4,885 ms, with `req-001358` winning the lowest-ID rule.

Both models completed the filesystem condition correctly. Flash used 9,498
cumulative input tokens across eight inference calls and finished in 24.896
seconds of agent time. The 27B model used 8,626 cumulative input tokens across
seven calls and finished in 62.636 seconds. Neither exposed the TSV to the
model: they redirected it to `/tmp`, queried it with shell tools, and printed
only small samples or filtered rows. Their total unique model-visible tool
results were 1,701 and 1,990 bytes respectively.

Flash also completed the inline JSON condition, but used 147,978 cumulative
input tokens across seven calls and 72.254 seconds. The same 45,803-byte result
was replayed through subsequent prompts for 231,300 decoded tool-result bytes;
the model first wrote a wrong answer and then corrected it. The 27B JSON trial
received the byte-identical result, but the following inference exceeded the
fixed 180-second API timeout and produced no answer.

These are one directional trial per model and condition. They support the
mechanism-level hypothesis that keeping bulk results behind a filesystem path
can sharply reduce context processing while preserving ordinary composition.
They do not distinguish 9P from any JSON tool that returns a durable path or
handle, and the condition-specific help and tool schemas make this an
end-to-end interface comparison rather than a pure transport benchmark.

# External 9P provider refactor plan

## Boundary and preserved behavior

Make the runner consume a caller-owned 9P Unix socket instead of implementing
the service tree. The resulting boundary is:

```text
caller-owned 9P socket -> one-connection host relay -> vfkit/vsock -> guest mount
brain stdin/stdout     -> JSONL executor channel    -> persistent Bash
```

The executor protocol, persistent-session behavior, workspace selection,
Bubblewrap isolation, private `/tmp`, VM image preparation, and read-only 9P
mount policy remain unchanged. The external service is responsible for its
filesystem contents and must remain available for the runner's lifetime. This
runner neither stops nor removes it. All sessions still share one kernel 9P
attachment; participant-specific attachments remain outside this change.

The service tree is mounted completely at `/agent`. `/help` and `/self` are
read-only convenience symlinks to `/agent/help` and `/agent/self`, so the
minimal acceptance commands remain ordinary `cat` operations. The external
provider owns the identity bytes in `self`; the runner does not infer an ANSI
participant from a JSONL session name. Remove the checker-specific `/tools`
projection rather than making every external service provide that directory.

## Smallest implementation seam

- Require `MINIMAL_VM_9P_SOCKET` alongside the image and guest-executor paths.
  Validate that it resolves to an existing Unix socket before creating a VM.
- Keep a private session socket for vfkit. Accept exactly one connection on it,
  close that listener, connect to the caller's socket, and relay bytes in both
  directions for the VM lifetime. This prevents agent code from opening a
  second AF_VSOCK connection to the external listener on kernels where network
  namespaces do not isolate AF_VSOCK.
- Rename help-specific port, adapter, mount, and socket names to 9P or service
  names. The Linux Unix-to-vsock adapter and kernel mount remain otherwise
  unchanged.
- Bind the complete internal 9P mount read-only at `/agent` inside each
  Bubblewrap namespace. Keep the `/help` and `/self` aliases and remove the
  hard-coded `/tools` bind.
- Leave `protocol.rs` unchanged.

## Experimental code to remove

- Remove the embedded `HelpFs`, its fid/node helpers, static help/check/request
  bytes, server task lifecycle, and all filesystem-specific tests from
  `macos.rs`.
- Remove the experimental exported `call` Bash function and its test. Restore
  the plain persistent-shell bootstrap.
- Retain the unrelated fix that waits for a complete background PID before a
  shell-shutdown assertion.
- Remove `rs9p` and `async-trait` from the macOS dependencies and let Cargo
  prune their unused lockfile graph.
- Remove checker/request/call claims from the current README. Keep the earlier
  experiment results in these working notes as historical evidence.

## Test-first order

1. Change VM-input tests to require a real external Unix socket and reject a
   missing path or regular file. Lock that the socket survives session cleanup.
2. Add an async relay test proving byte-exact bidirectional transport and that
   the private guest-facing listener accepts only the first connection.
3. Change namespace and vfkit tests to require `/agent`, retain read-only
   `/help` and `/self`, remove `/tools`, and map port 1025 only to the private
   relay socket.
4. Implement the input, relay, naming, guest mount, and shell namespace changes;
   then remove the embedded server and experimental shell code.
5. Update README, regenerate `Cargo.lock`, and run formatting, the full suite,
   strict host and Linux-musl Clippy, Linux-musl test compilation, release
   builds, whitespace checks, and pre-commit when available.
6. Start a transient external rs9p service outside the repository, boot the
   real VM, execute `cat /help /self` through the unchanged JSONL protocol,
   verify that both aliases are read-only, shut down, and verify that the
   external service and its socket remain alive.

## Tradeoff

The runner becomes smaller and no longer knows tool or ANSI semantics. It gains
one required startup input and a narrow byte relay whose lifetime it owns. The
relay is more code than passing the external socket directly to vfkit, but it
preserves the existing one-attachment boundary instead of exposing the
caller's listener to arbitrary guest AF_VSOCK connections. A later writable or
participant-specific service can evolve behind the external 9P boundary
without changing the JSONL command protocol.

## Implementation evidence

- The macOS controller now requires a caller-owned Unix socket and contains no
  9P filesystem implementation or service-specific file contents. It relays
  exactly one guest connection through the existing second vsock channel.
- The guest mounts the external tree read-only at `/agent`, requires regular
  `help` and `self` files before starting the executor, and exposes them through
  `/help` and `/self`. The checker, request-log, and `call` experiments are no
  longer part of the runtime.
- Unit tests cover external-socket validation and ownership, byte-exact relay,
  the one-connection boundary, mount ordering, aliases, and exact Bubblewrap
  projection. The full 49-test host suite and strict host Clippy pass.
- A transient external rs9p service was kept outside this repository. A real
  vfkit run read the exact help and participant identity through the unchanged
  JSONL executor, listed both files at `/agent`, reported both targets as mode
  444, rejected a write to `/self`, and shut down cleanly. The provider process
  and its Unix socket remained alive after the controller removed its private
  VM state.

# ANSI actor views plan

## Boundary and preserved behavior

Let ANSI assign the durable actor identity independently of this runner's
disposable shell session identity. The unreleased protocol v1 `open` request
has one additional required field:

```json
{"type":"open","id":"1","session":"shell-7","actor":"p-42","workspace":"agent_a"}
```

`session` continues to address Bash lifecycle and command ordering. `actor`
selects the caller-provided filesystem view, and `workspace` selects the
writable worktree. The runner validates and applies the actor ID but never
creates, renames, or interprets ANSI actors. Several shell sessions may use the
same actor view; workspaces retain their existing exclusive-use rule.

The external 9P attachment becomes a broker-only collection of direct-child
actor views:

```text
9P root/
├── p-42/
│   ├── help
│   └── self
└── p-73/
    ├── help
    └── self
```

For actor `p-42`, Bubblewrap binds only `9P root/p-42` at `/agent`. The existing
`/help` and `/self` aliases therefore resolve inside that view. ANSI owns the
contents of `self` and must make it identify the selected actor. The runner
does not compare those bytes with the request field.

This preserves one VM, one kernel 9P mount, one host relay, read-only service
access, private shell state, private `/tmp`, and the existing workspace model.
It deliberately provides namespace-visible actor isolation rather than a
separately authenticated 9P attachment. The trusted guest executor can see the
broker-only collection; sandboxed shells cannot.

## Smallest implementation seam

- Add an `ActorId` newtype beside `SessionId` and `WorkspaceName`, using the
  existing bounded ASCII identifier grammar. ANSI supplies its value in every
  `open` request.
- Pass the broker-only 9P root into `protocol::run`. Resolve the requested actor
  as a real direct-child directory, reject symbolic links, and require regular
  `help` and `self` entries before starting Bash. Return a distinct
  `actor_unavailable` protocol error when the view cannot be selected.
- Change the command-factory seam from one selected path to two selected paths:
  workspace and actor view. The protocol owns selection; `shell.rs` owns how
  those paths enter Bubblewrap.
- Bind the selected actor directory read-only at `/agent` instead of binding
  the complete 9P mount. Keep the complete mount hidden behind the private
  `/run` tmpfs. Do not add a mount broker, another connection, or 9P
  authentication in this step.
- Remove the VM-startup checks for root-level `help` and `self`; those files now
  live inside actor views and are checked at session open.

## Protocol change

Protocol v1 has not been released, so its `open` schema gains the required
`actor` field in place. Canonical vectors, malformed-request coverage, README
examples, and error documentation move together. Negotiation and the advertised
version remain 1. No other request or response shape changes.

## Test-first order

1. Change canonical protocol vectors and request fixtures to require an
   ANSI-supplied actor. Add failures for missing, malformed, absent,
   non-directory, symbolic-link, and incomplete actor views.
2. Add a command-factory test proving that `open` passes the exact selected
   workspace and actor-view paths. Prove two sessions can use different actors
   and that multiple sessions may intentionally use one actor.
3. Change the exact Bubblewrap argument test to bind one actor directory at
   `/agent`; reject actor paths outside or below the broker root.
4. Implement `ActorId`, actor-view selection, the two-path command-factory seam,
   shared guest path naming, and the cloud-init change. Use rust-analyzer SSR
   for the repeated protocol fixture migration where it produces exact edits.
5. Update the README and working evidence, then run formatting, rust-analyzer
   diagnostics, the full suite, strict host and Linux-musl Clippy, Linux-musl
   test compilation, release builds, whitespace checks, and pre-commit when
   available.
6. Start a transient external provider with `p-42` and `p-73` views. Through
   the real vfkit VM and protocol v1, open two sessions, verify distinct
   `/self` values, prove neither shell can address the peer or broker mount,
   verify both views remain read-only, and confirm workspace and shutdown
   behavior are unchanged.

## Tradeoff

The protocol gains one required domain identity and the external provider gains
one directory level. In return, actor identity becomes independent of process
lifecycle and every shell observes only its ANSI-assigned service view. The
shared 9P attachment remains simpler than per-actor mounts, but the service
cannot treat the attachment itself as proof of actor identity; that stronger
boundary remains intentionally out of scope.

The required second-opinion attempt could not run because the installed Claude
CLI's OAuth session is expired. The plan therefore relies on repository tests,
the existing architectural review, and the real-VM acceptance run.

## Implementation evidence

- Protocol v1 now requires ANSI's `actor` value on `open`. The runner validates
  it as a complete direct-child view but does not mint the ID, infer it from a
  shell session, or interpret the contents of `self`.
- Each Bubblewrap command receives only the selected actor directory at
  `/agent`. The shared kernel 9P mount remains behind the private `/run` view;
  `/help` and `/self` continue to resolve through the stable root aliases.
- The 53-test host suite covers malformed, missing, symlinked, non-directory,
  and incomplete actor views; exact command-factory and Bubblewrap paths;
  distinct actors; and multiple sessions intentionally sharing one actor.
- Host and Linux-musl Clippy passed with warnings denied, Linux-musl tests
  compiled, and both release binaries built. The expected Zig linker notice
  about its deprecated optimization setting remains informational. The
  repository has no installed `pre-commit` command, so the requested
  `uv run pre-commit run --all-files` check could not start.
- A transient external 9P provider exposed `p-42` and `p-73`. Two sessions in
  one vfkit VM read their distinct identities and help, listed only their own
  `help` and `self`, could not address the peer view or broker mount, rejected a
  write to `/self`, retained separate writable workspaces, and completed the
  unchanged JSONL close and shutdown sequence.

# Actor-scoped skills plan

## Boundary and preserved behavior

ANSI accepts individual skill names from its user, resolves them against its
own catalog and authorization rules, and projects only those skills into the
actor's existing 9P view. This VM runner does not receive skill names, resolve
skills, parse skill metadata, or generate their descriptions. Protocol v1 and
its `open` request remain unchanged.

Every actor view gains one required directory:

```text
p-42/
├── help
├── self
└── skills/
    ├── help
    └── rust-style/
        └── SKILL.md
```

`skills/help` is a passive, generated read-only index containing the names,
descriptions, and `SKILL.md` paths of exactly the skills ANSI linked to that
actor. An actor with no linked skills still has `skills/help`, which reports an
empty selection. The linked skill entries are virtual projections owned by the
trusted provider; this design does not require filesystem symlinks for each
skill.

The guest adds the stable root alias `/skills -> /agent/skills`, alongside the
existing `/help` and `/self` aliases. Because Bubblewrap already binds the
selected actor directory at `/agent`, no sandbox command, mount, transport, or
JSONL change is needed. Reads remain side-effect free and the kernel 9P mount
remains read-only.

## Smallest implementation seam

- Extend actor-view validation in `protocol.rs` to require a real `skills`
  directory and a regular `skills/help` file. Do not enumerate or validate
  individual skill directories in the runner.
- Add `/skills -> /agent/skills` when cloud-init constructs the guest root
  aliases. A missing or malformed skills projection therefore fails at session
  open with the existing `actor_unavailable` code.
- Update the external-service contract and filesystem diagram in `README.md`.
  Document that callers pass names to ANSI, while the provider generates the
  compact index and exposes full instructions only at selected `SKILL.md`
  paths.

## Test-first order

1. Extend actor-selection tests to reject a missing `skills` directory, a
   non-directory or symbolic-link `skills` entry, and a missing, non-regular,
   or symbolic-link `skills/help` entry. Preserve successful empty-skill views.
2. Extend the cloud-init test to require the exact `/skills` alias and retain
   the existing hidden broker mount and read-only `/agent` behavior.
3. Implement the two local changes, update all actor fixtures, then run
   formatting, rust-analyzer diagnostics, the full suite, strict host and
   Linux-musl Clippy, Linux-musl test compilation, release builds, whitespace
   checks, and pre-commit after documentation changes when available.
4. Use a transient provider with different linked skill sets for `p-42` and
   `p-73`. Through one real vfkit VM, read each generated `/skills/help`, read a
   selected `/skills/NAME/SKILL.md`, prove the other actor's skill is absent,
   and confirm the provider, workspace, close, and shutdown behavior remains
   unchanged.

## Tradeoff

Requiring `skills/help` makes every actor view slightly more structured and
couples session admission to the provider's skill projection being complete.
In return, models receive one predictable, compact discovery path and can load
only a chosen skill's full instructions. The runner gains no registry or tool
execution mechanism, so catalog semantics and user-selected names stay where
they belong: in ANSI.

The required second-opinion attempt could not run because the installed Claude
CLI's OAuth session is expired.

## Implementation evidence

- Actor admission now requires a real `skills` directory and a regular
  `skills/help` file. Missing, regular-file, directory-instead-of-file, and
  symbolic-link cases are covered without enumerating individual skills.
- Cloud-init creates `/skills -> /agent/skills`. The existing actor-level
  Bubblewrap bind makes the alias actor-specific without another mount or a
  protocol field.
- The 53-test host suite passes. Host and Linux-musl Clippy pass with warnings
  denied, Linux-musl tests compile, both release binaries build, and
  rust-analyzer reports only expected inactive-configuration warnings. Zig
  emits its existing informational deprecated-linker-setting notice. The
  repository still has no installed `pre-commit` command, so
  `uv run pre-commit run --all-files` could not start.
- A transient provider gave `p-42` only `rust-style` and `p-73` only
  `sql-review`. Through two Bash sessions in one vfkit VM, each actor read its
  generated `/skills/help` and selected `SKILL.md`, could not see the other
  actor's skill or the broker mount, and could not write the skill index. The
  run completed in 6.9 seconds, kept workspaces distinct, shut down cleanly,
  and left the provider socket alive.

# Writable 9P tool-call plan

## Boundary and preserved behavior

The external 9P provider remains responsible for actor views and tool
semantics. This runner only makes those views writable inside the selected
shell namespace. Protocol v1, actor selection, workspace isolation, the
external provider lifecycle, private shell state, and the networkless VM stay
unchanged.

The guest adds `/tools -> /agent/tools`. The kernel mounts the external 9P
service read/write with caching disabled while retaining `nodev`, `nosuid`, and
`noexec`. Bubblewrap binds only the trusted executor's selected direct-child
actor view read/write at `/agent`; the broker-only 9P root remains hidden by
the private `/run` mount. The provider must continue rejecting writes to
passive files such as `help`, `self`, and `skills`, and may accept writes only
on its documented per-open tool interfaces.

This step keeps the shared 9P attachment. Different actor views continue to be
selected by the trusted executor and projected through separate Bubblewrap
namespaces. Separately authenticated actor attachments would require dynamic
privileged mounts and are not part of this change.

## Test-first order

1. Change the exact cloud-init test to require `/tools -> /agent/tools` and the
   9P mount options `rw,cache=none,nodev,nosuid,noexec`, with no read-only mount
   option.
2. Change the exact Bubblewrap argument test to require a read/write `--bind`
   of the selected actor directory at `/agent`. Preserve the read-only guest
   root, private `/run`, direct-child actor validation, and writable workspace.
3. Implement only those guest setup and namespace changes. Do not change the
   JSONL protocol or add tool/provider abstractions to the runner.
4. Update the README to describe `/tools`, provider-enforced write semantics,
   and the distinction between the writable actor projection and read-only
   passive files.
5. Run formatting, rust-analyzer diagnostics, the host suite, strict host and
   Linux-musl Clippy, Linux-musl test compilation, release builds, whitespace
   checks, and pre-commit because documentation changed.
6. Start a transient writable 9P provider outside the repository and exercise
   it through vfkit and the JSONL executor. Verify a single read/write handle,
   fragmented request writes, blocking response reads, interruption, two
   concurrent calls with independent replies, finite EOF, passive-file write
   rejection, and redirected large output. Do not add the provider or rs9p as
   a production dependency.

## Tradeoff

The change reuses the existing 9P connection for tool calls and keeps the
model-facing interface composable with ordinary shell redirection. In return,
the external provider becomes the enforcement boundary for writes inside an
actor view, and active-file correctness depends on real Linux 9P behavior.
Keeping the writable surface narrow and testing it through the kernel client
is therefore part of the feature rather than optional follow-up work.

The required Claude Code second-opinion attempt could not run because its OAuth
session is expired.

## Implementation evidence

- Cloud-init now creates `/tools -> /agent/tools` and mounts 9P with
  `rw,cache=none,nodev,nosuid,noexec`. Bubblewrap uses `--bind` only for the
  selected actor directory while retaining the read-only guest root and hidden
  broker mount. Protocol v1 is unchanged.
- The 53-test host suite passes. Both host and Linux-musl Clippy pass with
  warnings denied, rust-analyzer reports only expected inactive-configuration
  warnings, Linux-musl tests compile, and both release binaries build. The
  Linux test linker needed a larger per-process file-descriptor limit; no code
  change was required.
- A transient writable provider and the real vfkit VM reported the actor mount
  as `9p rw,nosuid,nodev,noexec`. Through protocol v1, Bash followed `/tools`,
  rejected writes to `/help` and `/skills/help`, combined two request fragments
  on one read/write handle, recovered the complete response through one-byte
  reads, blocked for a delayed response, kept two concurrent opens independent,
  reached finite EOF, and redirected a 1 MiB response while returning only its
  byte count.
- Bash `<>` includes `O_CREAT` even when opening an existing active file. The
  transient provider therefore accepted that harmless flag only on its
  existing `call` file; passive files continued to reject it.
- The first interruption run exposed an rs9p 0.13 transport bug: `Tflush` was
  acknowledged without cancelling the original request, whose late response
  poisoned the Linux mount with `EIO`. The transient fork was changed to abort
  the request identified by `oldtag`. The repeated run observed the flush,
  returned timeout status 124, and successfully read `/help` and completed a
  new tool call afterward. A production provider must preserve that behavior.
- The transient provider and workspace were moved to the user's Trash after
  the acceptance run; neither became a repository dependency or source file.
- `git diff --check` passes. This repository has no
  `.pre-commit-config.yaml`, so pre-commit cannot run even through `uvx`.
