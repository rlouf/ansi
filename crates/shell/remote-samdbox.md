# Remote sandbox execution

Last verified: 2026-09-11.

## Goal

Run model-generated shell commands in a remote sandbox while preserving the
current session semantics:

- commands execute sequentially;
- `cd`, exported variables, shell functions, and shell options survive across
  turns;
- the controller receives an exit code and bounded combined output;
- timeouts and output overflow terminate a compromised session;
- workspace files survive for the intended lifetime;
- provider credentials never enter the untrusted environment.

The local workspace symlink is not useful remotely. An absolute symlink is resolved
inside the remote filesystem, where the host working directory does not exist.
Remote backends need an explicit workspace transfer or persistent storage
mechanism.

## Architecture

The stable seam is a stateful command session:

```text
model loop
    |
    | execute(command, timeout)
    v
command protocol
    |
    v
command session
    |-- local Bash under Seatbelt
    |-- Modal Sandbox command worker
    `-- Daytona process session
```

A backend session should own these operations:

```text
create(workspace, policy) -> session handle
attach(session handle)    -> live session
execute(command, timeout) -> exit code + output
persist_workspace()       -> durable checkpoint
suspend()                 -> stop billing for active compute when possible
terminate()               -> destroy the execution environment
```

Persist a provider-neutral record in the controller database:

```text
agent_session_id
|-- provider
|-- provider_sandbox_id
|-- provider_command_session_id, if reconnectable
|-- workspace storage or snapshot ID
|-- lifecycle state
|-- creation and expiry times
`-- lease owner and command sequence
```

Only one controller may execute a command in a session at a time. A lease or
per-session queue prevents output interleaving and conflicting filesystem
writes. Requests should have stable command IDs so retries can distinguish an
unknown result from a command that has not run.

## Workspace model

Use `/workspace` as the project root inside every remote environment. Unlike
the local Seatbelt experiment, the remote root belongs to the sandbox, so an
agent can inspect `/` without gaining access to the controller host.

There are three useful persistence levels:

1. **Live session state:** the running shell, current directory, environment,
   jobs, and open descriptors.
2. **Workspace state:** source files and build artifacts that survive a stopped
   or replaced sandbox.
3. **Base environment:** operating-system packages and toolchains shared by
   many sessions through an image or snapshot.

Do not use the live shell as the only source of truth. Checkpoint the workspace
at explicit turn, task, and shutdown boundaries.

## Modal

### Execution model

Modal Sandboxes are isolated containers built on gVisor. A Sandbox can execute
arbitrary commands with `Sandbox.exec`, which returns a process handle exposing
stdin, stdout, stderr, return code, and timeout controls. A running Sandbox can
be recovered later with `Sandbox.from_id`.

Each `Sandbox.exec("bash", "-c", command)` call creates a fresh process. It does
not preserve `cd`, exported variables, shell functions, or shell options. To
match the current behavior, start one command worker inside the Sandbox and
keep one Bash process beneath it:

```text
Modal Sandbox
`-- command worker
    `-- persistent Bash
        |-- turn 1: cd /workspace
        `-- turn 2: pwd
```

The existing random-marker protocol can move into that worker. The worker
accepts a command, writes one parseable wrapper line to Bash, reads until the
private completion marker, and returns the status and bounded output.

If one controller process remains attached for the entire session, it may keep
the `ContainerProcess` streams directly. If controllers are stateless or can
restart, expose the command worker through an authenticated HTTP or WebSocket
endpoint inside the Sandbox. Modal documents reattachment to a Sandbox, but
does not document reconstructing a lost `ContainerProcess` stream handle.

References:

- [Modal Sandboxes and lifecycle](https://modal.com/docs/guide/sandboxes)
- [Running commands in Sandboxes](https://modal.com/docs/guide/sandbox-spawn)
- [Modal networking and security](https://modal.com/docs/guide/sandbox-networking)

### Workspace persistence

Options, from simplest to most durable:

- Use the Sandbox filesystem API to upload the initial project and download
  changed files.
- Mount a Modal Volume at `/workspace`; use a per-session subpath so one agent
  cannot see another session's files.
- Create a directory or filesystem snapshot when replacing a Sandbox.

Modal Volume changes are committed in the background. Volume v2 also supports
an explicit `sync /workspace`, which should be run at checkpoint boundaries.
Avoid concurrent writers to the same files because volume conflict semantics
can be last-write-wins.

Filesystem snapshots preserve files, not ordinary live Bash state. Restoring a
filesystem snapshot requires starting a new command worker and therefore begins
a new shell state. Modal's experimental memory snapshots can preserve process
memory, but they have stricter limitations and should not be the core session
contract.

References:

- [Modal Sandbox filesystem API](https://modal.com/docs/guide/sandbox-files)
- [Modal Volumes](https://modal.com/docs/guide/volumes)
- [Modal Sandbox snapshots](https://modal.com/docs/guide/sandbox-snapshots)

### Lifecycle

Modal Sandboxes default to a five-minute maximum lifetime and can be configured
for up to 24 hours. Persist the Sandbox ID while it is live. For sessions longer
than 24 hours, checkpoint `/workspace`, terminate the old Sandbox, create a new
one from the stored volume or snapshot, and start a fresh command worker.

This preserves filesystem state, but not ephemeral shell variables. Anything
that must survive replacement should be represented in files or reconstructed
by a session bootstrap script.

### Security configuration

- Keep Modal credentials in the trusted controller.
- Use `block_network=True` when commands need no network access.
- Otherwise configure a narrow outbound domain or CIDR allowlist.
- Do not inject general-purpose secrets into the agent environment.
- Set CPU, memory, Sandbox lifetime, per-command timeout, and output limits.
- Terminate the Sandbox when command framing is lost or the worker becomes
  unhealthy.

Modal Sandboxes cannot access other Modal workspace resources by default.
Inbound connectivity is also disabled unless explicitly exposed. Outbound
public internet access is allowed by default, so it must be restricted
explicitly for untrusted agents.

### Integration cost

Modal documents Python, JavaScript, and Go Sandbox SDKs, not a Rust SDK. The
pragmatic integration is a small trusted Python or Go gateway that owns Modal
handles and exposes the provider-neutral session API to the Rust controller.
Keep this gateway outside the untrusted Sandbox.

## Daytona

### Execution model

Daytona provides a process module with built-in stateful shell sessions. The
controller can create a named session, execute commands in it, inspect commands,
stream logs, send command input, and delete the session. This maps directly to
the required `CommandSession` behavior and removes the need to implement a
custom persistent Bash worker for the first version.

Conceptual Python flow:

```python
from daytona import Daytona, SessionExecuteRequest

daytona = Daytona()
sandbox = daytona.create()
sandbox.process.create_session("agent")

result = sandbox.process.execute_session_command(
    "agent",
    SessionExecuteRequest(command="cd /workspace", run_async=False),
)
```

For long-running commands, use asynchronous session execution, retain the
command ID, stream its logs, and send input through the session command input
API. Distinguish the SDK request timeout from command cancellation: Daytona's
documented `request_timeout` on session management bounds the client request
and does not necessarily cancel work already running in the sandbox.

References:

- [Daytona process and code execution](https://www.daytona.io/docs/process-code-execution)
- [Daytona Python process API](https://www.daytona.io/docs/en/python-sdk/sync/process/)

### Container or VM

Daytona offers multiple sandbox classes:

| Class | Best fit | Runtime persistence |
|---|---|---|
| Container | Fast, ordinary agent coding tasks | Filesystem survives stop/start; process memory does not |
| Linux VM | Stronger boundary and long-lived state | Supports pause/resume, hot snapshots, and forks |
| GPU | Accelerated workloads | Ephemeral on stop; persist results in a volume |

The default is a Linux container. If the purpose of moving away from Seatbelt
is specifically to obtain a VM boundary, create a Daytona Linux VM from a VM
snapshot such as `daytona-vm-small`. VM sandboxes can preserve the running
shell across pause/resume because memory is retained. They also support hot
snapshots and forks. Container sandboxes are cheaper and faster to start, but a
stop clears the process session even though files remain.

References:

- [Daytona sandbox classes](https://www.daytona.io/docs/sandboxes)
- [Daytona persistence](https://www.daytona.io/docs/en/persistence/)

### Workspace persistence

Daytona sandboxes preserve their filesystem by default. Stopping and restarting
a container or VM restores files, installed packages, repositories, and build
artifacts. Upload the initial project with the filesystem API or clone it with
the Git API, then use `/workspace` consistently.

Choose among:

- the sandbox's own persistent filesystem for one durable agent session;
- a cold snapshot to create later sandboxes from a filesystem checkpoint;
- a hot VM snapshot when process memory must be restored;
- a volume when data must outlive deletion of the sandbox or be shared.

The sandbox filesystem is deleted with the sandbox. Anything that must survive
explicit deletion belongs in a snapshot, volume, Git remote, or controller-side
artifact store.

References:

- [Daytona filesystem operations](https://www.daytona.io/docs/file-system-operations)
- [Daytona persistence](https://www.daytona.io/docs/en/persistence/)

### Lifecycle

Daytona container sandboxes default to auto-stop after inactivity; their
filesystem survives, but the process session must be recreated after restart.
VM sandboxes default to auto-pause, which preserves both filesystem and memory.

For containers:

```text
running -> stop -> start
shell state lost; workspace retained
```

For Linux VMs:

```text
running -> pause -> resume
shell state and workspace retained
```

Persist the Daytona sandbox ID and process session ID. On reconnect, check the
sandbox lifecycle state and the named process session before accepting another
command. If a container was stopped, start it and create a new process session.
If a VM was paused, resume it and verify the existing session before use.

### Security configuration

- Keep the Daytona API key in the trusted controller.
- Use `networkBlockAll` when commands need no network.
- Otherwise apply the narrowest domain or CIDR allowlist supported by the
  organization's Daytona tier.
- Treat the outbound proxy setting as routing, not isolation; pair it with
  firewall enforcement.
- Use per-session workspaces or volume subpaths.
- Set auto-stop or auto-pause, wall-clock TTL, CPU, memory, disk, command
  timeout, and output limits.
- Prefer Daytona's proxy-based secret injection when a command needs an
  approved remote credential without receiving the plaintext value.

Daytona's default network policy depends on the organization tier. The
controller must set and verify the desired policy instead of assuming that a
new sandbox has no outbound internet access.

References:

- [Daytona network limits](https://www.daytona.io/docs/en/network-limits/)
- [Daytona secrets](https://www.daytona.io/docs/en/secrets/)

### Integration cost

Daytona publishes Python, TypeScript, Ruby, Go, and Java SDKs as well as
Platform and Toolbox OpenAPI endpoints. There is no documented first-party
Rust SDK. Two reasonable choices are:

1. Call the documented HTTP APIs directly from a small Rust adapter generated
   or written against the narrow operations above.
2. Run a trusted Daytona SDK gateway, matching the gateway approach used for
   Modal.

Using one gateway for both providers keeps provider credentials and SDK churn
out of the Rust agent runner. Calling Daytona directly from Rust removes one
service hop but creates a provider-specific API client to maintain.

## Provider comparison

| Concern | Modal | Daytona |
|---|---|---|
| Default runtime | gVisor Sandbox container | Linux container |
| VM option | Not presented as a dedicated VM in the Sandbox API | Linux VM and Windows VM classes |
| Stateful shell API | Requires a retained process or custom command worker | Built-in process sessions |
| Reconnect unit | Sandbox ID | Sandbox ID plus process session ID |
| Filesystem across inactive periods | Volume or snapshot for replacement; live Sandbox up to 24 hours | Sandbox filesystem persists across stop/start |
| Memory across inactive periods | Experimental memory snapshots | VM pause/resume and hot snapshots |
| Durable shared storage | Modal Volume | Daytona Volume |
| Network lockdown | Block all, CIDR allowlist, or domain allowlist | Block all, CIDR allowlist, or domain allowlist, subject to tier |
| Documented Rust SDK | No | No; OpenAPI is available |

## Recommendation

For the first remote implementation, Daytona is the shorter path if persistent
agent sessions or a true Linux VM are the priority. Its process sessions already
provide the stateful command primitive, and its VM class supports pause/resume
without discarding shell memory.

Modal is attractive when the surrounding system already runs on Modal or when
gVisor isolation, Modal images, and Modal Volumes are sufficient. It needs one
additional component: a persistent command worker whose connection survives
controller turns.

Keep the external contract identical for both. Provider differences should be
contained within session creation, attachment, workspace checkpointing, and
lifecycle operations; the model-facing JSON command protocol should remain
unchanged.

## Validation checklist

Before allowing model-generated commands:

- verify that `cd /workspace` persists into the next command;
- verify that exported variables and shell options persist while the session is
  live;
- verify that two commands cannot execute concurrently in one session;
- verify that a command timeout kills the command and descendants;
- verify that output overflow terminates or quarantines the session;
- verify that workspace writes survive the selected checkpoint operation;
- verify behavior after controller reconnection;
- verify behavior after container stop/start or VM pause/resume;
- verify that the sandbox cannot access provider credentials;
- verify blocked network access and any explicit allowlisted destinations;
- verify cleanup of background processes, sessions, storage, and sandboxes.
