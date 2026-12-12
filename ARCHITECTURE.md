# How a prompt becomes a turn

[Contributor map, vocabulary and focused tests](docs/development/README.md)

This is the second chapter. The [README](README.md) is the first: it shows
what ansi does. This one follows a single prompt through the code and names
each crate and module at the moment it enters the story. Read it top to
bottom once; afterwards the module headers should carry you on their own.

## A person types

Someone in a terminal types `ansi 'Fix the failing parser tests'`. The
`ansi` binary (`src/main.rs`, `src/cli`) reads the words and decides this is
one foreground turn in the current session. It does not yet know where that
session lives, so it speaks to the **interpreter** (`crates/interpreter`), the
vocabulary shared by every user interface and the host that runs sessions:
requests in, events and outcomes out. A line editor, a REPL, a JSONL pipe, and
the Agent Client Protocol server (**acp**, `crates/acp`, `src/cli/acp.rs`,
which connects editors such as Zed, Toad, JetBrains, and Neovim over stdio)
all drive it the same way, and it has no opinion about terminals.

The terminal (`ansi-cli`) and editor (`ansi-acp`) share the typed session
client in `ansi-remote`. It speaks the versioned namespace via `ansi-client`
and the synchronous 9P codec in `ansi-transport`. Wire records and pure
transcript projections live in `ansi-protocol`. Both the host's journal
readers and the clients use the same projection functions.

With `--connect`, neither frontend opens a store, loads a project, or starts
a companion process. The first send names a declared agent. The runtime
pins the revision and resolves the working directory. The client subscribes
to progress before submission and cancels by the reserved run ID.

The default `ansi-runtime` also contains local workspace handlers. The CLI
parses the command, handles namespace operations, ACP and remote sessions
directly, and replaces itself with its sibling for workspace-dependent work.
This preserves local onboarding, offline inspection, plugin management, the
full local REPL and shell integration. The local handlers use the existing
project and launch machinery in `crates/frontend`. The headless build omits
these CLI handlers.

Local ACP asks the sibling runtime to prepare a session. Its private startup
pipe carries launch settings and a pinned binding. All prompts, progress,
cancellation and history use 9P. Closing the pipe releases an ephemeral
owner. Detached runtimes outlive clients. Runtime startup strips inherited
session and plugin credentials. Rust embedders can still use
`ansi_host::InteractiveHost` with `LocalServer`.

## The socket

The runtime serves one socket, and what it serves is a filesystem. The
**ninep** crate (`crates/ninep`) speaks both 9P2000.L and plain 9P2000, the
protocol Plan 9 used to make everything a file and Linux still mounts, over
the vendored `rs9p` codec (`vendor/rs9p`). A tree of actors, one per session,
hangs from its root, and each entry in it is a directory named on demand, a
view computed when opened, a control file that acts on each line written to
it, an executable stub backed by a typed action, or a stream, a file that
grows while it is read and lets a reader wait at its end. The tree is a
contract, [`spec/namespace-v1.md`](spec/namespace-v1.md) (extending
[`spec/namespace-v0.md`](spec/namespace-v0.md)), served with `ansi-namespace-v1`
in a `version` file and held to a live runtime by `tests/namespace.rs` against
`spec/vectors/namespace/tree.json`; [`spec/README.md`](spec/README.md) says
which changes keep a version and which need a new one. The same tree is bound
twice. On its private socket, the one forwarded into the VM, a connection
attaches at the root and must walk to an actor whose unguessable name it was
given: the name is the guest's credential, and the root cannot be listed. On
the runtime's own socket, the one a frontend opens, a connection attaches by
session id, and the host resolves the id to the actor, creating one when the
session has not begun; or it attaches by no name at the root, where the host
mounts what only a trusted client may see.

The **server** (`host/server.rs`) owns one runtime for one state directory,
binds that socket, and mounts the root (`host/server/root.rs`): `status`,
`ctl`, `now`, and `version`; `consumers/` for external consumer cursor
checkpoints; `journal/` with one event, one object, and one queue item per
path, every attempt, `publish`, `requeue`, `stream`, and `query`, the one file
that takes a question, because a filtered read of events is the one thing a
directory cannot answer; `sessions/`, every session as the directory
`/sessions/self` shows it, with `index` (one line per session for a picker or
resume to read at once instead of walking each directory);
`project/revisions` and `project/record`; `plugins/lease` and
`plugins/release`. It keeps two kinds of request apart. Reads go to a pool of
read-only database connections (`host/journal/journal_read.rs`), and the
server parses each session command once. A list or show uses the reader
pool. Writes go to the [runtime actor](docs/development/actor.md). A frontend's read
therefore completes while the actor is busy committing someone else's turn.

What a frontend states about a session, its name, a fork at one of its
turns, the shell bound to it, a command that shell ran, goes to the
session's `ctl` as one line each, and the actor judges it there: a taken
name is refused once, by the one place that sees every name. No client
appends a session fact of its own making, and no client opens the store to
write: the CLI's rename and the integrated shell's bind and record start a
runtime when none serves. What a lost runtime left open, a tool call or an
agent command without a result, the next runtime closes when it starts,
so the model sees it on its next turn and nothing is re-run. The root's
`journal/publish` routes outside events through the project rules. A
targeted publication can queue a follow-up, steer an active worker or
cancel the session. See [runtime ownership](docs/development/ownership.md)
for the selector rules and the paths these commands take.

The client's end is the same crate's `Client`, inside the backend. It
attaches at the session's directory, writes the turn to `ctl`, and follows
`events` from the cursor it last saw, on a thread that parks at the end of
the file until the next line arrives. There is no subscription to open, no
notification to decode, and no gap for committed events to fall into,
because the journal is append-only and a read at a position returns what
was there. Observations, the text a run streams before it commits
anything, ride the same file in order as lines without a cursor, and are
gone if the reader falls behind, which is what transient means.

## The runtime

The **runtime** (`host/runtime.rs`) is a handle to one actor thread and a
few worker threads. The actor (`runtime/actor.rs`) owns the writing
database connection and a mailbox. Every command that changes durable
state passes through that mailbox in order, and the actor drains the
mailbox in batches: handle what has queued, refresh once, and wake the
observers once. Refreshing means renewing
leases, recording the results of finished children, advancing due work,
and filling the lanes with claimable work.

Maintenance failures publish an in-memory health snapshot, independent of
the database, and a diagnostic on stderr (the runtime log for a daemon).
The actor retries after one second, doubling the delay up to thirty seconds,
while continuing to handle commands. It resumes claiming work after the
maintenance pass succeeds. A failed lease renewal cancels the affected worker;
its completion waits until the interruption and cancellation are durable.
If both an agent's outcome and its fallback failure cannot be saved, the actor
retains the outcome and claim for retry without rerunning the worker. Health
includes both errors and the queue item. Agent-reported failures retain their
original detail and failure code while their persistence is retried. After lease
expiry, a durable cancellation lets abandoned-attempt recovery finish the item
instead of replaying the result.
Routing runs separately after completion commits, including during shutdown, so
a routing failure cannot turn a saved success into a failed completion.
Matching `ansi.*` events to waits also runs after persistence. Its journal cursor
advances only after matching succeeds; replay on restart recovers an interrupted
match without rerunning the producer or duplicating a continuation.
If shutdown is requested while outcomes or cancellations remain unpersisted,
exited workers do not block shutdown; the runtime reports the unpersisted outcome
as an error. Retained outcomes are
in memory and do not survive shutdown or process failure.
The root `status` document retains health and identity when counters cannot
be read, reporting `runtime: null` and `runtime_error` instead of empty counts.

Beside the actor sits **session control** (`runtime/session_control.rs`),
the dispatcher for everything a client may ask of a session, with one file
per concern: admitting a child under its tree limits (`admit.rs`), cancelling
a turn and the subtree it started (`cancel.rs`), recording session facts
(`facts.rs`), what a
restarted runtime does with the children the previous one left behind
(`recover.rs`), and joining finished children back into their parents
(`results.rs`). External HTTP/1.1 + SSE ingress, declarative HMAC-SHA256
plugin webhooks (`server/http/hmac.rs`), cursor checkpoints
(`consumers/<name>/cursor`), and supervised plugin listeners
(`server/listeners.rs`) live in the thin `hyper`-based HTTP bridge
(`server/http.rs`, configured via `[http]` in `ansi.toml`, parsed by
`frontend/project/config.rs`), translating directly onto the runtime's 9P root
socket without entering the VM.

Under the actor sits the **dispatch** crate (`crates/dispatch`), the durable
truth: an SQLite file holding the event journal, the queue of items
awaiting an agent, the claims workers hold on them, the attempts each claim
produced, sessions, waits, locks, and effects. The **journal** crate
(`crates/journal`) defines what an event is, independent of storage, and the
**substrate** crate (`crates/substrate`) gives large payloads and retained
artifacts content addresses, so the journal stays small and every object
is verifiable. Nothing above dispatch writes to the database directly;
nothing below dispatch knows about agents.

Our prompt reaches dispatch as a session message. It becomes an event in
the journal, then a queue item bound to the session, in the interactive
lane so that a person's turn never waits behind scheduled work. The
actor's next refresh claims it.

## The agent

A claim becomes a run in `runtime/agent_execution.rs`, which dispatches to
either the native agent loop (`agent_execution/native.rs`) or an external
harness hosted inside the VM (`agent_execution/external.rs`, used by
`ansi run claude`, `ansi run codex`, and `runner: claude | codex` agents).
The actor spawns a worker thread carrying the task: the pinned project
revision (`frontend/project/revision.rs`, compiled by the **manifest** crate
from `agents/<slug>.md` files or `agents/<slug>/AGENT.md` directories, with
optional `~/.ansi/agents/` fallback, `extends:` inheritance, and
content-addressed directory assets in `bin/`, `hooks/`, and private `skills/`),
the session's prior turns projected into a timeline (`host/journal/timeline.rs`),
and an event sink through which everything the run does is sent back to the
actor to be journaled.

The native run itself is the **agent** crate (`crates/agent`). It knows how to
build a prompt, call a model, read tool calls, evaluate optional pure
lifecycle hooks (`CommandHooks` and `PreFinishCheck`), and loop. It depends on
the `executor`, `journal`, and `substrate` crates and on nothing else of
ansi's; the model gateway, the command runner, the observer, and the draft
recorder are injected, so it never sees the database or a socket. The model
lives on the host, reached through a gateway that records each call. Commands
and optional agent hooks (`pre-command`, `post-command`, `pre-finish`, in
`runtime/agent_execution/hooks.rs`) run in a shell provided by the
**executor** crate (`crates/executor`) inside a Linux micro-VM managed by the
**shell** crate (`crates/shell`) — `vfkit` on Apple Silicon macOS or QEMU/KVM
on Linux, booted over a cached read-only OCI rootfs fetched by the **oci**
crate (`crates/oci`).
One VM is shared by the runtime, with a persistent Bash per session confined
inside Bubblewrap (`crates/shell/src/shell.rs`) with `--unshare-net` and
`--cap-drop ALL`. When hosting external harnesses (`claude`, `codex`),
`crates/shell/src/llm_bridge.rs` relays a sandbox-local loopback listener over
vsock to the host's allowlisted HTTP/1.1 reverse proxy
(`host/namespace/llm_proxy.rs`), which injects API keys or Codex auth on the
host so neither credentials nor general internet access enter the VM. The host
names the VM's controller once, at the process boundary, and the tests name a
stand-in that runs the same protocol against a host Bash instead. That
protocol, one JSON line each way, is the **shell-protocol** crate
(`crates/shell-protocol`), which the host, the controller, and the tests'
stand-in (`tests/support/shell_controller.rs`, built as
`ansi-test-shell-controller`) all compile against.

Into that VM the host serves a small filesystem over 9P (`crates/ninep`),
composed per session by `host/namespace/environment` from the services in
`host/namespace/services` and `host/server/agents`. Under `ansi-namespace-v1`,
every read is a file and every action is an executable command
(`#!/run/ansi-invoke`, rendered from a JSON Schema by `crates/ninep/src/action/`
and executed by `crates/ninep/src/invoke.rs`) backed by a hidden protocol tree
under `.actions/{group}/{name}`:

- `/help`, `/self`, `/now`, and `/version` orient the session.
- `/skills/` (`host/namespace/services/skills.rs`) and optional read-only
  `/agent/bin` (`host/namespace/services/bins.rs`, mounted when an agent or
  permitted skill supplies `bin/` helpers).
- `/tools/<plugin>/<tool>` (`host/namespace/services/mcp.rs`,
  `host/namespace/services/web.rs`, `crates/plugin`, `crates/plugin-client`,
  `host/plugins`) exposes granted MCP tools and `web/search` as ordinary
  commands whose async invocations are coordinated on the host by
  `host/broker/` (`ActionBroker`) through `host/namespace/actions/`.
- `/context/` (`host/namespace/services/context.rs`) exposes session working
  memory (`status`, `pins`, `current.json`, `pins.json`, and a non-listable,
  session-confined `objects/<b3:...>`) alongside executable `compact`,
  `restore`, `pin`, and `unpin` commands that reshape future prompts without
  mutating the journal.
- `/events/` (`host/namespace/services/events.rs`) exposes `trigger.json`,
  `pending`, `schemas/`, and executable `publish`, `wait`, and `cancel`
  commands for staging downstream workflow events.
- `/sessions/` (`host/server/agents/`) exposes `/sessions/self`, child
  sessions, and executable `spawn`, `send`, and `cancel` commands
  (with raw `sessions/new` and `sessions/{id}/ctl` retained for frontends).
  The turn is the unit: each child's `turns/N/` holds `input`, `status`,
  `progress` while it runs, and `answer`, whose read waits until the answer is
  committed, so waiting for a child is `cat`.
- `/agents/<slug>/` (`host/namespace/services/agent_mounts.rs`) mounts other
  authored agents' `sessions` (read-only) and files (`AGENT.md`, `bin/`,
  `hooks/`, `skills/`) when explicitly granted via `mounts:` in frontmatter,
  enforcing a no-privilege-escalation invariant on edits.

Every model call, tool call, and shell command becomes an event in the
journal, with its large bodies in the substrate. Progress not worth
keeping, the streamed text of a thought, is pushed as a transient
observation on the same stream as the events, and is gone if the stream
gaps, which is what transient means.

## Back to the screen

The actor's wake after each batch releases the backend's parked read, and
the lines it gets are the observations the run reported and the events just
committed, in that order, so a turn never looks finished with progress
still to come. The **projection** (`session/projection.rs`) turns
events into the transcript a person reads, one implementation used both
live and by `ansi show` (and replayed over `ansi acp`), so a replayed turn
never differs from the turn the person saw. The **ui** (`crates/ui`) draws
it: the activity line and toggleable live peek while the agent works, the
summary and token meter when it finishes, the answer on stdout when the
output is a pipe.

The turn ends. The prompt returns. The journal remembers all of it, and the
next `ansi --continue '…'` continues the same session.

## One door

The model reaches the journal through files and executable actions backed by
`.actions/`. So does everyone else. `attach` reads `/sessions/self`, the
session's own view in the shape a child already has. `ansi ls`, `ansi spawn`,
and `ansi rename` reach a parent's `sessions/new` or a session's `ctl` and
read `status`; `ansi runtime status` and `ansi runtime stop` read the root's
`status` and write its `ctl`; the HTTP bridge and supervised plugin listeners
read `journal/stream` and write `journal/publish` and `consumers/<name>/ctl`.
A person's shell, holding a plugin lease, attaches to the private socket with
the lease's token as its name and reaches its session's tools the way the
guest does. The old frontend protocol (`ipc-v0`) and shell-to-tree broker are
gone. The only protocol in the tree is 9P, in both its dialects, and a client
in any language that can open a socket and pack little-endian integers is a
client of it without reading anything of ours but the `help` files.

## What the story requires of the code

- **The namespace is the API.** Every externally visible runtime operation
  must be expressible through the versioned 9P namespace. Frontends and
  protocol adapters translate into that namespace; they do not define a
  second set of runtime semantics. The CLI, ACP, HTTP bridge, and SDKs may
  provide idiomatic interfaces, protocol-specific authentication, framing,
  or presentation, but admission, authorization of runtime actions,
  lifecycle, persistence, ordering, cancellation, and recovery belong to
  the runtime. In the other direction, external capabilities enter an
  agent's namespace as resources or typed actions, not as separate agent
  execution paths. If an adapter needs a capability that the namespace
  cannot express, extend the namespace and its contract first, then make
  the adapter a client of it. Equivalent operations under equivalent
  authority must have equivalent runtime effects, regardless of frontend
  or transport. The host-independent `ansi-client` crate owns common
  namespace transport and streaming; the runtime owns one request boundary
  for addressed session controls and typed actions, and prepares shared
  turn inputs before invoking a harness. Live equivalence tests in
  `tests/namespace.rs` compare admitted journal intent across frontends.
  Internal implementation protocols (such as the VM shell
  controller) are not public runtime APIs and are outside this rule.
- **Keep frontends independently buildable.** CI builds each binary alone
  and rejects execution, storage, provider, validation and provisioning
  dependencies in the normal and build graphs of both clients and shared libraries.
  The CLI integration tests use the host as a development dependency.
  The `ansi` library in `crates/ansi` preserves the embedding API.
- **Keep runtime writes with the owner.** Session clients read through 9P. Live mutations go through the
  actor. Offline inspection and export run in the runtime companion with read-only access.
  Offline import runs in `ansi-runtime` under the exclusive database lease
  and refuses a database served by another runtime.
- **Every module opens with why.** The first comment says what the module
  is for and what would go wrong without it. Comments that restate the
  next line are deleted.
- **One word per thing.** A session is a conversation; a turn is one
  execution within it; a child is a session another session created, and
  the limits on how many children a tree may hold are its tree limits; a
  run is the host's identity for one try at a turn, and an attempt is
  dispatch's numbered record of that same try, which is why a run id is
  derived from an attempt id and the word attempt does not leave dispatch
  except as that count. Journal event names, idempotency keys, and wire
  fields keep their historical spelling, `ansi.job.*` among them; the code
  around them uses the words above.
- **Chapters stay short.** No source file over about 800 lines; unit tests
  beside the source in `<module>/tests.rs`, never inline past a screenful;
  shared fixtures in `tests/support`, including the host-side stand-in for
  the VM controller.
- **Failures convert, they are not re-typed.** A lower-level error crosses
  a boundary through `From`, keeping its message, never through a closure
  that stringifies it.
- **Nothing reaches across.** Visibility is the narrowest that compiles:
  `pub(super)` for a parent, `pub(crate)` within a crate, `pub` only for
  what another crate or the binary needs.
- **Trust is named at the boundary.** A request that acts as a session,
  from its own namespace, carries an origin the socket refuses from
  clients; the VM controller is resolved in one place, the shell backend's
  configuration point, whether the environment or a test names it, and
  nothing else reads the environment to decide what runs a command.
- **Main is always green.** A change lands with lint clean and the full
  suite passing, in its own worktree and branch, one logical change per
  commit, and the commit message tells the reader what was wrong and what
  is true now.
