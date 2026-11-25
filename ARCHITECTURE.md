# How a prompt becomes a turn

This is the second chapter. The [README](README.md) is the first: it shows
what ansi does. This one follows a single prompt through the code and names
each crate and module at the moment it enters the story. Read it top to
bottom once; afterwards the module headers should carry you on their own.
Where the story still has to stop and explain an exception, [PLAN.md](PLAN.md)
says what was done about it and what remains.

## A person types

Someone in a terminal types `ansi 'Fix the failing parser tests'`. The
`ansi` binary (`src/main.rs`, `src/cli`) reads the words and decides this is
one foreground turn in the current session. It does not yet know where that
session lives, so it speaks to the **interpreter** (`src/interpreter`), the
vocabulary shared by every user interface and the host that runs sessions:
requests in, events and outcomes out. A line editor, a REPL, and a JSONL
pipe all drive it the same way, and it has no opinion about terminals.

To run a session the interpreter needs a **host** (`src/host`), the native
application: everything that touches the operating system, the database,
sockets, and the model provider. The interactive frontend
(`host/interactive.rs`) opens a **backend** (`host/backend.rs`), and here
the house's first rule appears: a frontend reaches its runtime only through
the runtime's namespace, a filesystem served over 9P, whether that runtime
lives in another process, on another machine, or inside this very process
behind a **local server** (`host/local_server.rs`). There is one client
path, and it is the socket.

## The socket

The runtime serves one socket, and what it serves is a filesystem. The
**ninep** crate (`crates/ninep`) speaks 9P2000.L, the protocol Plan 9 used
to make everything a file and Linux still mounts, over the vendored rs9p
codec. A tree of actors, one per session, hangs from its root, and each
entry in it is a directory named on demand, a view computed when opened, a
control file that acts on each line written to it, or a stream, a file
that grows while it is read and lets a reader wait at its end. The tree
is a contract, [`spec/namespace-v0.md`](spec/namespace-v0.md), served with
its version in a `version` file and held to a live runtime by
`tests/namespace.rs`; [`spec/README.md`](spec/README.md) says which changes
keep a version and which need a new one. The same tree is bound twice. On its private socket, the one forwarded into the VM,
a connection attaches at the root and must walk to an actor whose
unguessable name it was given: the name is the guest's credential, and the
root cannot be listed. On the runtime's own socket, the one a frontend
opens, a connection attaches by session id, and the host resolves the id to
the actor, creating one when the session has not begun; or it attaches by
no name at the root, where the host mounts what only a trusted client may
see.

The **server** (`host/server.rs`) owns one runtime for one state directory,
binds that socket, and mounts the root (`host/root.rs`): `status` and
`ctl`; `journal/` with one event, one object, and one queue item per path,
every attempt, `publish`, `requeue`, `stream`, and `query`, the one file that takes a question,
because a filtered read of events is the one thing a directory cannot
answer; `sessions/`, every session as the directory `/agents/self` shows
it, with `index`, one line per session for a picker or a resume to read
at once instead of walking each directory; `project/revisions` and `project/record`; `plugins/lease` and
`plugins/release`.
It keeps two kinds of request apart. Reads go to a pool of read-only
database connections (`host/journal_read.rs`), and the session actions that
only look, listing sessions, showing one, reading its questions, go there
too, with a view of the actor's executor leases the actor publishes after
every batch. Writes go to the runtime actor. A frontend's read therefore
completes while the actor is busy committing someone else's turn.

What a frontend states about a session, its name, a fork at one of its
turns, the shell bound to it, a command that shell ran, goes to the
session's `ctl` as one line each, and the actor judges it there: a taken
name is refused once, by the one place that sees every name. No client
appends a session fact of its own making, and no client opens the store to
write: the CLI's rename and the integrated shell's bind and record start a
runtime when none serves. What a lost runtime left open, a tool call or an
agent command without a result, the next runtime closes when it starts,
so the model sees it on its next turn and nothing is re-run. The root's
`journal/publish` is for what comes from outside, routed by the project's
rules, and refuses a fact that names a session.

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
few worker threads. Copy-on-write staged workspaces (backed by vendored
`vendor/stagefs`, with 3-way merge and WAL recovery so workspaces need not be
Git repositories), Git worktree export, write-scope glob validation, and
landing policies live in the **worktree** crate (`crates/worktree`), shared by
delegated child snapshots and event-driven daemon runs. The actor
(`runtime/actor.rs`) owns the writing
database connection and a mailbox. Every command that changes durable
state passes through that mailbox in order, and the actor drains the
mailbox in batches: handle what has queued, refresh once, wake the
observers once, publish its executor view once. Refreshing means renewing
leases, recording the results of finished children, advancing due work,
planning outbound deliveries, and filling the lanes with claimable work.

Beside the actor sits **session control** (`runtime/session_control.rs`),
the dispatcher for everything a client may ask of a session, with one file
per concern: admitting a child under its tree limits (`admit.rs`), cancelling
a turn and the subtree it started (`cancel.rs`), the executor leases a
child's shell holds (`executors.rs`), the questions a child asks and the
answers it gets (`questions.rs`), what a restarted runtime does with the
children the previous one left behind (`recover.rs`), and joining finished
children back into their parents (`results.rs`). Outbound effects live in
`runtime/egress.rs`, backed by the **adapter** crate (`crates/adapter`)
speaking `spec/adapter-v0.md` (stdio NDJSON with an optional shared
`[webhooks]` HTTP router configured in `ansi.toml`, parsed by
`host/project_config.rs`) so integrations in any language bridge ingress
and leased egress without entering the VM; operations a model invokes through its mounted
filesystem take the same claim-and-attempt lane as everything else in
`runtime/exec.rs`.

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

A claim becomes a run in `runtime/agent_execution.rs`. The actor spawns a
worker thread carrying the task: the pinned project revision
(`host/project_revision.rs`, compiled by the **manifest** crate from the
project's `agents/<slug>.md` files or `agents/<slug>/AGENT.md` directories,
with optional `~/.ansi/agents/` fallback, `extends:` inheritance, and
content-addressed directory assets in `bin/`, `hooks/`, and private `skills/`),
the session's prior turns projected into a
timeline (`host/timeline.rs`), and an event sink through which everything
the run does is sent back to the actor to be journaled.

The run itself is the **agent** crate (`crates/agent`). It knows how to
build a prompt, call a model, read tool calls, evaluate optional pure
lifecycle hooks (`CommandHooks` and `PreFinishCheck`), and loop. It depends on the
executor, journal, and substrate crates and on nothing else of ansi's; the
model gateway, the command runner, the observer, and the draft recorder are
injected, so it never sees the database or a socket. The model lives on the
host, reached through a gateway that records each call. Commands and optional
agent hooks (`pre-command`, `post-command`, `pre-finish`, in
`runtime/agent_execution/hooks.rs`) run in a
shell provided by the **executor** crate (`crates/executor`) inside a Linux
VM managed by the **shell** crate (`crates/shell`), one VM shared by the
runtime with a persistent Bash per session; the host names the VM's
controller once, at the process boundary, and the tests name a stand-in
that runs the same protocol against a host Bash instead. That protocol,
one JSON line each way, is the **shell-protocol** crate
(`crates/shell-protocol`), which the host and the controller both
compile against, and so does the tests' stand-in,
`tests/support/shell_controller.rs`, built as the test-only binary
`ansi-test-shell-controller`.

Into that VM the host serves a small filesystem over 9P (`crates/ninep`),
composed per session by `host/environment` from the services in
`host/services` and the mounted operations in `host/filesystem`: help, the
session's own view, skills, optional read-only `/agent/bin` executables
(`host/services/bins.rs`, mounted only when an agent or permitted skill
supplies `bin/` helpers), optional read-only `/agent/evidence` digests during
`ansi learn` sessions (`host/services/evidence.rs`, driven by `host/learn/`
and `cli/learn.rs` over `StagedWorkspace` + `WriteScope`), mounted tools including MCP servers
(`host/mcp`) and installed plugins (`crates/plugin`, `host/plugins`),
`/events/` (`host/services/events.rs`) for inspecting the triggering event and
staging downstream events, waits, and cancellations atomically with workspace
landing (`runtime/agent_execution/workspace.rs`, backed by `runtime.delivery.*`
facts and startup crash recovery in `crates/dispatch`), and
the session's children (`host/agents`). The model reads a file to learn
and writes a file to act. `/agents` lists its children; a JSON line written
to `/agents/new` admits one, with the same tree limits and lineage the CLI
enforces, because the namespace is the session acting for itself. The turn
is the unit: each child's `turns/N/` holds the turn's `input`, its
`status`, its `progress` while it runs, and its `answer`, which a read waits
for until the answer is committed, so waiting for a child is `cat`. The
child's `status` is the one summary, its `config.json` how it was
admitted, and its `ctl` takes a follow-up or a cancellation, all computed
from the journal when opened. A model delegates by writing a file, and
waits by reading one, not by knowing a command line.

Every model call, tool call, and shell command becomes an event in the
journal, with its large bodies in the substrate. Progress not worth
keeping, the streamed text of a thought, is pushed as a transient
observation on the same stream as the events, and is gone if the stream
gaps, which is what transient means.

## Back to the screen

The actor's wake after each batch releases the backend's parked read, and
the lines it gets are the observations the run reported and the events just
committed, in that order, so a turn never looks finished with progress
still to come. The **projection** (`host/projection.rs`) turns
events into the transcript a person reads, one implementation used both
live and by `ansi sessions show`, so a replayed turn never differs from
the turn the person saw. The **ui** (`src/ui`) draws it: the activity line
while the agent works, the summary when it finishes, the answer on stdout
when the output is a pipe.

The turn ends. The prompt returns. The journal remembers all of it, and the
next `ansi '…'` continues the same session.

## One door

The model reaches the journal through files. So does everyone else now.
`attach` reads `/agents/self`, the session's own view in the shape a child
already has. `ansi sessions` writes a line to a parent's `agents/new` or a
session's `ctl` and reads a `status`; `ansi status` and `ansi stop` read
the root's `status` and write its `ctl`. A person's shell, holding a
plugin lease, attaches to the private socket with the lease's token as its
name and reaches its session's tools the way the guest does. The protocol
the frontend used to speak, ipc-v0, is gone with its crate, its spec, and
the three host modules that carried it, and the broker that stood between
a shell and the tree is gone with its socket. The only protocol in the tree
is 9P, in both its dialects, and a client in any language that can open a
socket and pack little-endian integers is a client of it without reading
anything of ours but the `help` files.

## What the story requires of the code

- **Dependencies point down the story.** `interpreter` is the shared
  vocabulary: `ui` and `host` both depend on it and never on each other,
  and `cli` is the only module that composes all three. `host` depends on
  the crates; `agent` on `executor`, `journal`, and `substrate` only;
  `dispatch` on `journal` and `substrate`. A module never imports from a
  later chapter.
- **One read path, one write path.** Reads use `JournalRead` and
  `Projection`, on the reader pool when they come over the socket; writes
  go through the actor's mailbox. A frontend never opens the database, and
  the actor answers no read for a frontend. What a read needs of the
  actor's memory, the actor publishes.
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
  `pub(super)` for a parent, `pub(in crate::host)` for a layer, `pub` only
  for what another crate or the binary needs.
- **Trust is named at the boundary.** A request that acts as a session,
  from its own namespace, carries an origin the socket refuses from
  clients; the VM controller is resolved in one place, the shell backend's
  configuration point, whether the environment or a test names it, and
  nothing else reads the environment to decide what runs a command.
- **Main is always green.** A change lands with lint clean and the full
  suite passing, in its own worktree and branch, one logical change per
  commit, and the commit message tells the reader what was wrong and what
  is true now.
