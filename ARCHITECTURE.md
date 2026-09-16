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
the house's first rule appears: a frontend reaches its runtime only over
the ipc-v0 protocol, whether that runtime lives in another process, on
another machine, or inside this very process behind a **local server**
(`host/local_server.rs`). There is one client path, and it is the socket.

## The socket

The protocol is the **ipc** crate (`crates/ipc`, specified in
[`spec/ipc-v0.md`](spec/ipc-v0.md)): JSON-RPC over newline-delimited
frames, with a session state machine both ends drive. The host's end is
`host/local_socket.rs`. It accepts connections, hands each request to the
application state, and pushes to each connection only what that connection
subscribed to, one session's committed events and live observations, in
one order. When its buffer overtakes a slow reader it says so, naming the
last cursor it delivered, rather than dropping silently. The client's end
is `host/remote.rs`: one ordered buffer of pushes, one gap notice when it
overflows, the same discipline seen from the other side.

The **server** (`host/server.rs`) answers on the application socket. It owns
one runtime for one state directory and translates each method into
runtime work, and it keeps two kinds of request apart. Reads go to a pool
of read-only database connections (`host/journal_read.rs`), and the
session actions that only look, listing sessions, showing one, reading its
questions, go there too, with a view of the actor's executor leases the
actor publishes after every batch. Writes go to the runtime actor. A
frontend's read therefore completes while the actor is busy committing
someone else's turn.

## The runtime

The **runtime** (`host/runtime.rs`) is a handle to one actor thread and a
few worker threads. The actor (`runtime/actor.rs`) owns the writing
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
`runtime/egress.rs`; operations a model invokes through its mounted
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
project's declarations), the session's prior turns projected into a
timeline (`host/timeline.rs`), and an event sink through which everything
the run does is sent back to the actor to be journaled.

The run itself is the **agent** crate (`crates/agent`). It knows how to
build a prompt, call a model, read tool calls, and loop. It depends on the
executor, journal, and substrate crates and on nothing else of ansi's; the
model gateway, the command runner, the observer, and the draft recorder are
injected, so it never sees the database or a socket. The model lives on the
host, reached through a gateway that records each call. Commands run in a
shell provided by the **executor** crate (`crates/executor`) inside a Linux
VM managed by the **shell** crate (`crates/shell`), one VM shared by the
runtime with a persistent Bash per session; the host names the VM's
controller once, at the process boundary, and the tests name a stand-in
that runs the same protocol against a host Bash instead.

Into that VM the host serves a small filesystem over 9P (`crates/ninep`),
composed per session by `host/environment` from the services in
`host/services` and the mounted operations in `host/filesystem`: help, the
session's own view, skills, mounted tools including MCP servers
(`crates/mcp`) and installed plugins (`crates/plugin`, `host/plugins`), and
the session's children (`host/agents.rs`). The model reads a file to learn
and writes a file to act. `/agents` lists its children; a JSON line written
to `/agents/new` admits one, with the same tree limits and lineage the CLI
enforces, because the namespace is the session acting for itself; each
child's `status`, `messages`, `pending`, and `config.json` are computed from
the journal when opened, and its `ctl` takes a follow-up or a cancellation.
A model delegates by writing a file, not by knowing a command line.

Every model call, tool call, and shell command becomes an event in the
journal, with its large bodies in the substrate. Progress not worth
keeping, the streamed text of a thought, is pushed as a transient
observation on the same stream as the events, and is gone if the stream
gaps, which is what transient means.

## Back to the screen

The server's notifier reads newly committed events through the reader pool
and pushes each to the connections subscribed to its session. The backend
drains its one stream in order, and when a gap arrives it rereads the
journal from the last cursor it saw, so a frontend that fell behind catches
up rather than guessing. The **projection** (`host/projection.rs`) turns
events into the transcript a person reads, one implementation used both
live and by `ansi sessions show`, so a replayed turn never differs from
the turn the person saw. The **ui** (`src/ui`) draws it: the activity line
while the agent works, the summary when it finishes, the answer on stdout
when the output is a pipe.

The turn ends. The prompt returns. The journal remembers all of it, and the
next `ansi '…'` continues the same session.

## The door that remains

The model reaches the journal through files; the frontend reaches it
through ipc. Same journal, two doors. The second door is now the one to
close: `attach` should read `/agents/self`, the session's own view in the
shape a child already has, as a 9P client over the socket it already
opens, and ipc should shrink to the transport that carries those frames.
No mount is involved, so no kernel client is needed. That is the open half
of the last item in PLAN.md, and it earns its own paragraph here when it
lands.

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
