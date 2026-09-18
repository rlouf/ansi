# ANSI shell execution backend

This experiment runs several isolated, persistent Bash sessions inside one
small Linux VM on Apple Silicon macOS or Linux with KVM. The brain stays on the host and exchanges
newline-delimited JSON with the guest over stdin and stdout.

See [Linux setup](LINUX.md) for QEMU/KVM installation and launch instructions.
The standalone walkthrough below describes the macOS vfkit backend.

```text
brain stdin/stdout
        |
        | JSONL
        v
macOS controller -- executor socket -- vfkit/vsock -- Linux executor
       |                                                 |
9P service -- private relay -- vfkit/vsock -- broker-only actor views
                                                         |
                           +-----------------------------+------------------+
                           |                                                |
                     Bubblewrap A                                     Bubblewrap B
                     persistent Bash                                 persistent Bash
                           |                                                |
host workspace root -- VirtioFS -- worktree-a                    worktree-b

private APFS disk clone -----------------------------------------> guest /
```

The controller's working directory is a common root containing one selected
worktree per agent. Each shell sees only its selected worktree at `/workspace`
and its ANSI-assigned actor view at `/agent`. `/help`, `/self`, `/skills`, and
`/tools` are stable aliases into that view. The 9P provider decides which files
accept writes; passive help, identity, and skill files remain read-only. A shell
starts at `/` and retains its own directory and environment state. The VM
receives no network device or inherited host environment.

The shell root is assembled from a curated `/bin` and the shared libraries
those binaries require. It does not expose the VM's Debian filesystem.
`src/toolset.sh` selects the commands: Bash, common file/text/archive utilities,
`jq`, `rg`, `fd`, `ast-grep`, and `call`. Add commands there to extend the toolset;
VM startup fails if a selected executable or linked library is missing.
`/usr/bin` and `/usr/local/bin` alias the same curated `/bin` for shebang
compatibility. The generated root is mounted read-only; workspace scripts can
still execute, and each session keeps private writable scratch directories.

## ANSI workspace integration

This crate was imported from `macstudio:~/projects/shell`, including its
uncommitted working-tree changes, on 2026-09-13. Source HEAD was
`88fd4f3` (`Add ANSI actor filesystem views`). Design notes are retained
alongside this README. The original checkout is unchanged.

The Cargo package and its executable are both `ansi-shell`. The same binary
is the host controller on macOS and Linux, and the Linux guest executor when
invoked with a guest-mode argument.
From the ANSI repository root:

```sh
cargo test -p ansi-shell
cargo build -p ansi-shell --release
cargo zigbuild -p ansi-shell --release --target aarch64-unknown-linux-musl
```

Binaries are in the workspace root's `target/` directory. In the standalone
commands below, add `-p ansi-shell` to Cargo invocations and resolve `target/`
relative to the workspace root. Existing `MINIMAL_VM_*` environment variables
are unchanged. The controller still requires an external 9P provider; importing
it does not yet connect ANSI's agent loop to this executor.

## Requirements

- Apple Silicon running macOS 13 or newer
- an APFS volume shared by the image cache and macOS temporary directory
- [vfkit](https://github.com/crc-org/vfkit)
- Rust with the `aarch64-unknown-linux-musl` target
- [cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) and Zig for the
  static guest build
- the official Debian 13 generic ARM64 raw image

Install the local tooling:

```console
brew install vfkit zig
rustup target add aarch64-unknown-linux-musl
cargo install cargo-zigbuild
```

vfkit is the runtime dependency. Zig and cargo-zigbuild are needed only when
building a new guest executor.

## Prepare the Debian image

Download the latest Debian 13 generic ARM64 archive and its published
SHA-512 list from the same release directory:

```console
image_cache="$HOME/Library/Caches/ansi-shell"
image_base_url="https://cloud.debian.org/images/cloud/trixie/latest"
mkdir -p "$image_cache"
curl --fail --location \
  --output "$image_cache/debian-13-generic-arm64.tar.xz" \
  "$image_base_url/debian-13-generic-arm64.tar.xz"
curl --fail --location \
  --output "$image_cache/SHA512SUMS" \
  "$image_base_url/SHA512SUMS"
expected_checksum=$(awk '$2 == "debian-13-generic-arm64.tar.xz" { print $1 }' \
  "$image_cache/SHA512SUMS")
actual_checksum=$(shasum -a 512 \
  "$image_cache/debian-13-generic-arm64.tar.xz" | awk '{ print $1 }')
test -n "$expected_checksum"
test "$actual_checksum" = "$expected_checksum"
tar -xJf "$image_cache/debian-13-generic-arm64.tar.xz" \
  -C "$image_cache"
mv "$image_cache/disk.raw" \
  "$image_cache/debian-13-generic-arm64.official.raw"
chmod 0444 "$image_cache/debian-13-generic-arm64.official.raw"
```

The current archive is approximately 290 MiB. The expanded disk is a 3 GiB
sparse raw image. Keep this verified official image read-only. The generic
kernel includes the 9P modules required for `/help`; the smaller GenericCloud
kernel does not.

## Build

Build the static Linux executor and the macOS controller from this project:

```console
cargo zigbuild --release --target aarch64-unknown-linux-musl
cargo build --release
```

## Prepare the runtime image

Derive the local runtime base once from the verified official image:

```console
image_cache="$HOME/Library/Caches/ansi-shell"
./target/release/ansi-shell prepare-image \
  "$image_cache/debian-13-generic-arm64.official.raw" \
  "$image_cache/debian-13-generic-arm64.prepared.raw"
```

The destination must not exist. The command boots an APFS clone, briefly gives
that trusted preparation VM a NAT interface, installs Debian's signed
`bubblewrap` package, masks `systemd-networkd-wait-online.service`, and
publishes the result read-only only after the guest synchronizes the disk and
powers off successfully. Apt performs its normal repository signature
verification. The command does not modify the official image.
On the profiled machine, preparation including the package installation took
38.27 seconds.

Normal agent VMs clone this prepared base and still receive no network device.
To rebuild it, remove or rename the old prepared image explicitly and rerun the
command; the tool never overwrites an existing destination.

## Run

Create a common directory containing the agent worktrees. Session and actor names
must contain only ASCII letters, digits, `-`, and `_`:

```console
mkdir -p /path/to/agent-worktrees
git worktree add /path/to/agent-worktrees/agent_a agent-a-branch
git worktree add /path/to/agent-worktrees/agent_b agent-b-branch
```

Change to that common parent and start the controller with explicit runtime
paths:

```console
cd /path/to/agent-worktrees
export MINIMAL_VM_IMAGE="$HOME/Library/Caches/ansi-shell/debian-13-generic-arm64.prepared.raw"
export MINIMAL_VM_EXECUTOR="/path/to/ansi/target/aarch64-unknown-linux-musl/release/ansi-shell"
export MINIMAL_VM_9P_SOCKET="/path/to/service.sock"
/path/to/ansi/target/release/ansi-shell
```

The 9P service must bind `MINIMAL_VM_9P_SOCKET` before the controller starts and
stay alive for the VM's lifetime. Its root contains one direct-child directory
per ANSI actor. Every actor directory contains regular `help` and `self` files,
plus a real `skills` directory with a regular `skills/help` file. The
controller does not implement, stop, or remove the service. It accepts one
guest connection through a private per-VM relay, then closes that relay's
listener. This makes the single mounted attachment the only attachment
available through the VM's vsock port.

ANSI accepts individual skill names from its user, resolves those names against
its own catalog and authorization rules, and projects only the selected skills:

```text
p-42/
├── help
├── self
└── skills/
    ├── help
    └── rust-style/
        └── SKILL.md
```

The provider generates `skills/help` from the names and descriptions of exactly
those linked skills. It gives the model a compact index with paths such as
`/skills/rust-style/SKILL.md`; full instructions enter context only when the
model reads that file. An empty selection still provides `skills/help`. Skill
selection does not enter the executor's JSONL protocol.

The provider may also expose actor-specific tool interfaces under `tools/`,
available to the shell through `/tools`. The kernel mount and selected actor
projection permit reads and writes without caching, but retain `nodev`,
`nosuid`, and `noexec`. The provider must reject writes to passive files and
accept them only on documented active interfaces. This runner transports those
file operations without interpreting tool names or requests. Providers that
support Bash `<>` on an existing active file must tolerate its harmless
`O_CREAT` flag without allocating another object. A 9P flush must cancel or
suppress the pending response; sending the old response after acknowledging
the flush corrupts subsequent Linux client requests.

Keep that process and its stdin open across agent turns. One VM remains alive,
and every opened agent session owns one Bash process that preserves its current
directory, exported variables, functions, and shell options. On the tested
vfkit 0.6.4 setup, three independent cold starts reached the protocol's `ready`
frame in 3.172, 3.231, and 3.335 seconds: a 3.246-second mean. Opening an
additional session does not boot another VM.

The startup profile attributes that time as follows:

| Measurement | Time |
|---|---:|
| APFS clone of the 3 GiB sparse base, 10-run mean | 0.0015 s |
| Controller start to JSONL `ready`, 3-run mean | 3.246 s |
| Controller start through clean VM shutdown, 3-run mean | 6.887 s |

Before preparing the image, the same path took 123.214 seconds because
`cloud-final.service` waited for `systemd-networkd-wait-online` to time out in
the networkless VM. Masking that service in the prepared base removes roughly
120 seconds. The disk clone is immaterial; the remaining time is EFI, Linux,
cloud-init, the VirtioFS and 9P mounts, and executor startup.

The controller creates an owner-only temporary directory, clones the base
disk, copies the guest executor into a read-only runtime share, supplies
cloud-init configuration, and starts vfkit with 1 vCPU and 1 GiB RAM.
The guest creates a locked, non-sudo `agent` user matching the workspace-root
owner's numeric UID. It mounts the common workspace root at a broker-only path
and mounts the caller's 9P service through a separate vsock channel. Only after
both mounts succeed does it start the executor with an empty, explicit
environment and `no_new_privs`, with its inheritable, permitted, effective,
bounding, and ambient capability sets cleared.

## Executor protocol v1

The executor control plane is UTF-8 JSONL: one JSON object per line, terminated
by LF. CRLF is accepted. Except for the shutdown sentinel described below,
object key order is insignificant. Unknown fields are rejected, and request
lines are limited to 256 KiB before the terminator.

The first frame must negotiate version 1:

```json
{"type":"hello","version":1}
```

The executor replies with its effective limits:

```json
{"type":"ready","version":1,"limits":{"max_sessions":16,"max_queued_commands_per_session":4,"max_request_bytes":262144,"max_output_bytes":4194304,"default_timeout_ms":300000,"max_timeout_ms":900000}}
```

A missing, repeated, malformed, or unsupported handshake returns one `error`
and closes the connection. No lifecycle request is accepted before `ready`.

| Request | Required fields | Successful response |
|---|---|---|
| `open` | `id`, `session`, `actor`, `workspace` | `opened` |
| `exec` | `id`, `session`, `command`; optional `timeout_ms` | `result` |
| `close` | `id`, `session` | `closed` |
| `abort` | `id`, `session` | `aborted` |
| `shutdown` | none | `shutdown_complete` |

Request IDs are opaque strings and must be unique while outstanding. Session
and actor names contain 1–64 ASCII letters, digits, hyphens, or
underscores. Workspace selectors are relative paths (up to 4096 bytes), including
spaces and nested directories. Empty, dot, and parent components are rejected.
Resolved workspaces must remain beneath the exported workspace root. An actor must be a complete direct-child view of the external
9P root. ANSI assigns actor IDs; this runner does not derive them from sessions.

### Canonical lifecycle vector

Client frames:

```json
{"type":"hello","version":1}
{"type":"open","id":"1","session":"agent","actor":"p-42","workspace":"alpha"}
{"type":"exec","id":"2","session":"agent","command":"printf 42"}
{"type":"close","id":"3","session":"agent"}
{"type":"shutdown"}
```

Executor frames:

```json
{"type":"ready","version":1,"limits":{"max_sessions":16,"max_queued_commands_per_session":4,"max_request_bytes":262144,"max_output_bytes":4194304,"default_timeout_ms":300000,"max_timeout_ms":900000}}
{"type":"opened","id":"1","session":"agent"}
{"type":"result","id":"2","session":"agent","exit_code":0,"output":"42"}
{"type":"closed","id":"3","session":"agent"}
{"type":"shutdown_complete"}
```

This vector is executed by the Rust test suite and compared as semantic JSON,
so alternative key order and insignificant whitespace are valid.

### Terminal cancellation vector

Client frames:

```json
{"type":"hello","version":1}
{"type":"open","id":"open","session":"agent","actor":"p-42","workspace":"alpha"}
{"type":"exec","id":"active","session":"agent","command":"sleep 30; touch active-finished"}
{"type":"exec","id":"queued","session":"agent","command":"touch queued-ran"}
{"type":"abort","id":"abort","session":"agent"}
{"type":"shutdown"}
```

Executor frames:

```json
{"type":"ready","version":1,"limits":{"max_sessions":16,"max_queued_commands_per_session":4,"max_request_bytes":262144,"max_output_bytes":4194304,"default_timeout_ms":300000,"max_timeout_ms":900000}}
{"type":"opened","id":"open","session":"agent"}
{"type":"result","id":"active","session":"agent","error":"session aborted","terminal":true}
{"type":"result","id":"queued","session":"agent","error":"session aborted","terminal":true}
{"type":"aborted","id":"abort","session":"agent"}
{"type":"shutdown_complete"}
```

The suite executes this vector and verifies that neither command's final
filesystem write occurs.

### Ordering and lifecycle

Accepted commands are FIFO within a session. Different sessions run
concurrently, while validation and queue errors are returned immediately; all
responses must therefore be correlated by `id` and `session`, not position.

`close` is ordered behind work already accepted for its session without
blocking other sessions. `closed` means the Bash process and its descendants
are gone and the session name and worktree may be reused. Wait for it before
reopening either.

`abort` bypasses the session queue. It kills an active session, discards its
Bash state, and prevents queued commands from starting. The active command and
each queued command receive a `result` with `terminal:true` and
`error:"session aborted"` in FIFO order. `aborted` follows those results and
means the process tree is gone and the session name and worktree may be reused.

Choose `close` to finish accepted work or `abort` to cancel it. Once either is
accepted, further `exec`, `close`, or `abort` requests for the session return
`session_closing`; an accepted close cannot be upgraded to an abort. Abort does
not preserve shell state or emulate Ctrl-C.

The canonical shutdown frame is exactly `{"type":"shutdown"}`. It stops new
requests, drains accepted commands and abort responses, closes every sandbox,
emits `shutdown_complete`, and ends the stream. If controller stdin reaches
EOF, the macOS relay appends this frame. An unexpected executor-side EOF still
performs cleanup but cannot acknowledge it.

### Errors and output

Request errors have a stable `code` and human-readable `error`; `id` and
`session` are included when the request was decoded far enough to recover them.

| Code | Meaning |
|---|---|
| `invalid_request` | Invalid framing, JSON, fields, identifier, or timeout |
| `unsupported_version` | Unsupported handshake version |
| `session_not_open` | The requested session does not exist |
| `session_already_open` | The session name is already active |
| `session_closing` | The session has begun closing |
| `actor_unavailable` | The actor view is missing, incomplete, not a directory, a symlink, or outside the root |
| `workspace_unavailable` | The workspace is missing, not a directory, a symlink, or outside the root |

| `capacity_exceeded` | A session or command queue limit was reached |
| `sandbox_start_failed` | Bubblewrap or Bash could not start |
| `internal` | Session cleanup failed |

After negotiation, malformed requests are non-terminal. A timeout, output
overflow, `exit`, `exec`, lost shell marker, or accepted abort instead returns
a `result` with `terminal:true` for affected commands. Only that session loses
its shell state.

`output` combines stdout and stderr. Its 4 MiB limit applies before JSON
encoding. Invalid UTF-8 bytes are replaced with U+FFFD in protocol v1.

For a finite batch:

```console
printf '%s\n' \
  '{"type":"hello","version":1}' \
  '{"type":"open","id":"1","session":"agent-a","actor":"p-42","workspace":"agent_a"}' \
  '{"type":"exec","id":"2","session":"agent-a","command":"pwd; ls /workspace"}' \
  '{"type":"close","id":"3","session":"agent-a"}' |
  /path/to/ansi/target/release/ansi-shell
```

SIGINT and SIGTERM also clean up the VM and its private disk clone.

## Isolation boundary

The VM protects macOS. Inside it, every agent runs at the controller user's UID
in a separate Bubblewrap namespace with:

- the curated toolset root mounted read-only, with only selected binaries and
  their shared libraries;
- exactly one selected worktree mounted read/write at `/workspace`;
- exactly one ANSI-assigned 9P actor view mounted read/write at `/agent`, with
  file permissions enforced by the provider;
- `/help`, `/self`, `/skills`, and `/tools` aliases into that view, with passive
  files remaining read-only;
- private `/run`, `/tmp`, `/home`, `/proc`, and `/dev` views;
- separate user, mount, PID, IPC, UTS, and network namespaces, plus a private
  cgroup view when the guest kernel permits it;
- no capabilities, inherited `no_new_privs`, and disabled nested user
  namespaces;
- a new process session whose descendants die when the sandbox closes.

The trusted guest executor and 9P adapter alone see the common VirtioFS root at
`/run/agent-workspaces`, the read-only runtime share, and their vsock
connections. The transport descriptors are marked close-on-exec, and the 9P
relay accepts only the connection used by the kernel mount. Internal filesystem
paths are hidden. Relative and absolute symlinks in a worktree resolve in the
agent's namespace and cannot reveal a sibling worktree. `/tmp` is capped at
256 MiB, the private home at 64 MiB, and `/run` at 16 MiB per session; tmpfs
consumes memory only as pages are written.

The shared VM has an aggregate ceiling of 1 vCPU and 1 GiB RAM, so additional
idle agents do not reserve additional VM-sized allocations. The 16-session cap
prevents unbounded shell creation. These are aggregate limits, not per-agent
fairness: one agent can still exhaust the guest and disrupt its peers.

Agents share the guest kernel. A guest-kernel exploit can cross Bubblewrap
namespaces, but escaping to macOS still requires crossing the
Virtualization.framework boundary. Use separate VMs for mutually hostile
tenants or secrets that must not share a kernel. The selected worktree is
intentionally writable, so its agent can damage files inside it.

The prepared image, executor, and workspace root must exist before launch. The
executor must have an execute bit, the image must have a `.raw` extension, the
controller must not run as root, and vfkit device paths cannot contain
commas. Each selected workspace must resolve beneath the exported root; a
selected directory cannot itself be a symlink. Each actor view must also be a real direct-child directory containing
regular `help` and `self` files, a real `skills` directory, and a regular
`skills/help` file. Startup and session opening fail closed when a requirement
is not met, including when Bubblewrap is absent or the 9P modules cannot load.

## Verify

```console
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo clippy --target aarch64-unknown-linux-musl --all-features -- -D warnings
cargo zigbuild --target aarch64-unknown-linux-musl --tests
```

The unit suite covers VM input validation, exact Bubblewrap namespace
construction, cloud-init generation, two distinct vsock channels, the
provider-controlled writable per-actor 9P projection, complete actor and
skill-index selection, one-connection byte-exact relay, external socket
validation and ownership, absence of a network device, private session paths,
APFS clone independence, Protocol v1 negotiation and conformance vectors,
strict bounded framing, stable errors, persistent state, cross-session
concurrency, non-blocking close with ordered cleanup, terminal abort and clean
reopen, local terminal failures, explicit close/reopen and acknowledged
shutdown, timeouts, output limits,
constant-memory host framing, early VM exit, and process cleanup.

A real integration run on vfkit 0.6.4 with 1 vCPU, 1 GiB RAM, and two worktrees
also verified initial `pwd` of `/`, UID 501 rather than root, all five capability
sets empty, `no_new_privs`, disabled nested user namespaces, no inherited vsock
descriptor, hidden broker/runtime paths, read-only guest root, private
home/tmp/proc views, immediate host-visible writes, denied peer access through
absolute and relative symlinks, cross-session concurrency during close,
background descendant cleanup, explicit shutdown without stdin EOF, graceful VM
stop, removal of private VM state, and the canonical Protocol v1 transcript.
The actor-view provider run additionally opened `p-42` and `p-73` in one VM,
read distinct `/help` and `/self` contents through JSONL, and hid the peer actor
and broker mount. A subsequent skills run projected only `rust-style` for
`p-42` and `sql-review` for `p-73`; each shell read its generated `/skills/help`
and selected `SKILL.md`, could not see the other skill, and could not write the
index. Both runs preserved distinct writable workspaces and left the
caller-owned service and socket alive after VM shutdown.

## Deliberate limits

- The controller expects an already-running 9P2000.L service. Service
  implementation and authentication are out of scope here. The provider owns
  writable application semantics and must enforce them independently of the
  guest mount.
- Actor views share one 9P attachment. Bubblewrap controls which view a shell
  can see; the attachment itself is not proof of actor identity.
- Per-agent cgroup CPU, memory, and process limits are not implemented yet; the
  VM and session count provide aggregate protection only.
- The base image is provided explicitly; the program does not download or
  update operating-system images.
- Output is converted to UTF-8 lossily, so the JSON protocol is not a binary
  transport.
- Background-process output emitted after a command marker may appear in the
  next response. All remaining shell processes are killed when the session
  ends.

### Terminal attachment

The controller also relays `terminal` requests for an open session:

```json
{"type":"terminal","id":"attach-1","session":"s1","generation":1,"action":"attach","rows":24,"columns":80}
{"type":"terminal","id":"poll-1","session":"s1","generation":1,"action":"poll","data":[112,119,100,13],"rows":24,"columns":80}
{"type":"terminal","id":"detach-1","session":"s1","generation":1,"action":"detach","rows":24,"columns":80}
```

These return ordinary `result` responses whose `output` is a JSON byte array.
Polling returns available terminal bytes, waiting at most 20 ms for output;
input is limited to 8192 bytes per request. Attach enables editing on the same
Bash PTY. Detach returns exit status 75 while waiting for a prompt boundary; the
client continues polling detach until status 0. Only explicit terminal Ctrl-C
interrupts the foreground command. Losing a connection leaves Bash intact and
does not return execution ownership to the agent.

Both `exec` and `terminal` carry a monotonic `generation` (legacy default 0).
The guest rejects stale generations when dequeuing and rejects executor commands
while terminal control is active. The host issues generations from the shell's
ownership lease and validates every terminal frame. The host lease is renewed by
terminal requests, expires after 15 seconds, and never resumes autonomous work
on expiry. A new attachment can claim an unowned shell; explicit detach returns
it to the executor with a new generation.

Multiple sessions may mount the same workspace. Each keeps its own Bash state;
filesystem edits are shared.
