# How a prompt becomes a turn

This is the second chapter. The [README](README.md) is the first: it shows
what ansi does. This one follows a single prompt through the code, and names
each crate and module at the moment it enters the story. Read it top to
bottom once; afterwards the module headers should carry you on their own.

## A person types

Someone in a terminal types `ansi 'Fix the failing parser tests'`. The
`ansi` binary (`src/main.rs`, `src/cli`) parses the words, decides this is
one foreground turn in the current session, and does not yet know where that
session lives. It asks the **interpreter** (`src/interpreter`), which is the
boundary between any user interface and the host that runs sessions. The
interpreter has no opinion about terminals; it speaks in requests, events,
and outcomes, so a line editor, a REPL, and a JSONL pipe all drive it the
same way.

To run a session the interpreter needs a **host** (`src/host`). The host
is the native application: everything that touches the operating system,
the database, sockets, and the model provider. The interactive frontend
(`host/interactive.rs`) opens a **backend** (`host/backend.rs`), and here
the first rule of the house appears: a frontend reaches its runtime only
over the ipc-v0 protocol, whether that runtime lives in another process, on
another machine, or inside this very process behind a **local server**
(`host/local_server.rs`). There is one client path, and it is the socket.

## The socket

The protocol is the **ipc** crate (`crates/ipc`, specified in
[`spec/ipc-v0.md`](spec/ipc-v0.md)): JSON-RPC over newline-delimited frames,
with a session state machine that both ends drive. The host's side of the
socket is `host/local_socket.rs`. It accepts connections, hands each request
to the application state, and pushes committed events and live progress to
the connections that subscribed to that session, announcing a gap by cursor
when its buffer overtakes a slow reader. The client side is `host/remote.rs`,
a blocking client with the same push buffers and the same gap discipline.

The **server** (`host/server.rs`) is what answers on the application socket.
It owns one runtime for one state directory and translates each method into
runtime work. Two kinds of request never meet: reads go to a pool of
read-only database connections (`host/journal_read.rs`), and writes go to
the runtime actor. A frontend's read therefore completes while the actor is
busy committing someone else's turn.

## The runtime

The **runtime** (`host/runtime.rs`) is a handle to one actor thread and a
handful of worker threads. The actor (`runtime/actor.rs`) owns the writing
database connection and a mailbox. Every command that changes durable state
passes through that mailbox, in order, and the actor drains the mailbox in
batches: handle what has queued, refresh once, wake the observers once.
Refreshing means renewing leases, recording the results of finished
children, advancing due work, planning outbound deliveries, and filling the
lanes with claimable work. Session lifecycle operations, admission of
children, questions, cancellation, and executor leases live beside it in
`runtime/session_control.rs`; outbound effects in `runtime/egress.rs`; and
the operations a model invokes through its mounted filesystem, which take
the same claim-and-attempt lane as everything else, in `runtime/exec.rs`.

Under the actor sits the **dispatch** crate (`crates/dispatch`). Dispatch is
the durable truth: an SQLite file holding the event journal, the queue of
items awaiting an agent, the claims workers hold on them, the attempts each
claim produced, sessions, waits, locks, and effects. The **journal** crate
(`crates/journal`) defines what an event is, independent of storage, and the
**substrate** crate (`crates/substrate`) gives large payloads and retained
artifacts content addresses, so the journal stays small and every object is
verifiable. Nothing above dispatch writes to the database directly; nothing
below dispatch knows about agents.

Our prompt reaches dispatch as a session message. It becomes an event in the
journal, then a queue item bound to the session, in the interactive lane so
that a person's turn never waits behind scheduled work. The actor's next
refresh claims it.

## The agent

A claim becomes a run in `runtime/agent_execution.rs`. The actor spawns a
worker thread carrying the task: the pinned project revision
(`host/project_revision.rs`, compiled by the **manifest** crate from
`ansi.toml` and agent files), the session's prior turns projected into a
timeline (`host/timeline.rs`), and an event sink through which everything
the run does is sent back to the actor to be journaled.

The run itself is the **agent** crate (`crates/agent`). It knows how to
build a prompt, call a model, read tool calls, and loop. It depends on the
executor, journal, and substrate crates and on nothing else of ansi's; the
model gateway, the command runner, the observer, and the draft recorder are
all injected, so it never sees the database or a socket. The model
lives on the host, reached through a gateway that records each call.
Commands run in a shell provided by the **executor** crate
(`crates/executor`) and, by default, inside a Linux VM managed by the
**shell** crate (`crates/shell`), one VM shared by the runtime with a
persistent Bash per session. Into that VM the host serves a small
filesystem over 9P (`crates/ninep`), composed per session by
`host/environment` from the services in `host/services` and the mounted
operations in `host/filesystem`:
help, the session's own view, skills, and mounted tools, including MCP
servers (`crates/mcp`) and installed plugins (`crates/plugin`,
`host/plugins`). The model reads a file to learn and writes a file to act.
Its own children are files too (`host/agents.rs`): `/agents` lists them,
a JSON line written to `/agents/new` admits one with the same tree limits
and lineage the CLI enforces, and each child's `status`, `messages`,
`pending`, and `ctl` are computed from the journal when opened. A model
delegates by writing a file, not by knowing a command line. What remains of
this direction is the other door: the frontend still reaches the same
journal over ipc rather than mounting this filesystem.

Every model call, tool call, and shell command becomes an event in the
journal, with its large bodies in the substrate. Progress that is not worth
keeping, the streamed text of a thought, is pushed as a transient
observation instead.

## Back to the screen

The server's notifier reads newly committed events through the reader pool
and pushes each to the connections subscribed to its session. The backend
drains them, and when a gap arrives it rereads the journal from the last
cursor it saw, so a frontend that fell behind catches up rather than
guessing. The **projection** (`host/projection.rs`) turns events into the
transcript a person reads, one implementation used both live and by
`ansi sessions show`, so a replayed turn never differs from the turn the
person saw. The **ui** (`src/ui`) draws it: the activity line while the
agent works, the summary when it finishes, the answer on stdout when the
output is a pipe.

The turn ends. The prompt returns. The journal remembers all of it, and the
next `ansi '…'` continues the same session.

## What the story requires of the code

- **Dependencies point down the story.** `interpreter` is the shared
  vocabulary: `ui` and `host` both depend on it and never on each other,
  and `cli` is the only module that composes all three. `host` depends on
  the crates; `agent` on `executor`, `journal`, and `substrate` only;
  `dispatch` on `journal` and `substrate`. A module never imports from a
  later chapter.
- **One read path, one write path.** Reads use `JournalRead` and
  `Projection`; writes go through the actor's mailbox. A frontend never
  opens the database, and the actor never answers a read for a frontend.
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
  shared fixtures in `tests/support`.
- **Failures convert, they are not re-typed.** A lower-level error crosses
  a boundary through `From`, keeping its message, never through a closure
  that stringifies it.
- **Nothing reaches across.** Visibility is the narrowest that compiles:
  `pub(super)` for a parent, `pub(in crate::host)` for a layer, `pub` only
  for what another crate or the binary needs.
- **Main is always green.** A change lands with lint clean and the full
  suite passing, in its own worktree and branch, one logical change per
  commit, and the commit message tells the reader what was wrong and what
  is true now.
