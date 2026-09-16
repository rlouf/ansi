# Where the story still stops to explain

[ARCHITECTURE.md](ARCHITECTURE.md) tells how a prompt becomes a turn. Writing
it exposed five places where the sentence had to stop and explain an
exception. Each is a design smell, and each has a fix. This is the order
they were taken in, why that order, what landed on 2026-09-16, and what the
doing changed about the plan.

| Item | Landed as | Deviation |
|---|---|---|
| 1. One word per thing | code says child and tree limits; journal keeps `ansi.job.*` | attempt stays dispatch's word for a numbered try; run is the host's identity for it |
| 2. Five plots in one chapter | `runtime/session_control/{admit,cancel,executors,questions,recover,results}.rs` | none |
| 3. Actor-held state | the actor publishes an executor view after each batch; list, show, questions answer from the reader pool | no durable lease rows: the live handles die with the runtime and the journal already records executor open and close |
| 4. Two streams | one ordered client stream of events, observations, and gaps | wire method names unchanged; the merge is in the client and the spec text |
| 5. Two front doors | `/agents` over 9P: list, `new`, `status`, `messages`, `pending`, `config.json`, `ctl` | the frontend still speaks ipc; reading `/agents/self` as a 9P client is the remaining half |
| 6. One protocol | not started | follows 5; plugins serve 9P over stdio, then `crates/ipc` is deleted |

## 1. One word per thing, one layer down

**What stops the story.** Dispatch says *attempt*; the runtime says *run*;
`run_id_for_attempt` exists to translate between them. Higher up, *job*,
*child*, and *delegation* name the same delegated session, and the journal
records it as `ansi.job.*`.

**Decision needed first.** Which word wins in each pair, and whether journal
event names are frozen vocabulary or renamable behind a read alias. The
recommendation: *run* everywhere above dispatch, *attempt* nowhere outside
it; *child* for a session another session created, with `Delegation`
keeping its name as the record of how a child was admitted; `ansi.job.*`
event names stay as written in the journal and are read through one
mapping so no old journal breaks.

**Steps.** Rename identifiers with the compiler as the guide, one pair per
commit. Add the event-name mapping in the projection and the job index so
the code reads `child` while the journal keeps `job`. Update
ARCHITECTURE.md's vocabulary rule to name the winners.

**Done when** `grep -w attempt src/host` and `grep -w job src/host` return
only the journal mapping and dispatch's own types.

## 2. Five plots in one chapter

**What stops the story.** "Session lifecycle, admission of children,
questions, cancellation, and executor leases live in `session_control.rs`"
is a list of five files pretending to be one, 1,600 lines long.

**Steps.** The same mechanical split used for `runtime.rs`, located by
item signatures so it survives concurrent edits: `session_control/admit.rs`,
`questions.rs`, `cancel.rs`, `executors.rs`, `recover.rs`, with the action
dispatcher left in the parent. Visibility narrows to `pub(super)`; nothing
new becomes public.

**Done when** no file under `runtime/` exceeds 800 lines and the parent's
header can describe each child in one clause.

**Depends on** nothing, but do it after item 1 so the new files are born
with the right words.

## 3. The actor holds state the journal doesn't

**What stops the story.** "Reads never touch the actor" is almost true.
`show`, `list`, and the question views still go through it because executor
leases and active-agent bookkeeping live only in the actor's memory.

**Steps.** Record executor leases as durable rows in dispatch, keyed by
session and run, with the same renew-and-expire discipline claims already
have. Move the read-only session-control actions onto the reader pool.
Leave the actor owning only what must be serialized: claims, commits, and
lane filling.

**Done when** every `SessionAction` that does not mutate is answered by
`JournalReaders`, and the actor's mailbox carries writes only. The test
from the reader-pool change, a read answering while the actor sleeps,
extends to `show` and `list`.

**Depends on** item 2, so the moved actions are already in their own file.

## 4. Two streams where one would do

**What stops the story.** Committed events and transient progress travel
on separate channels with separate buffers and separate gap notices. Two
subscriptions, two recoveries, two places to get wrong.

**Steps.** Give transient observations a place on the same cursor-ordered
stream as committed events, marked as not retained: they take a cursor,
they are pushed through the one subscription, and the journal never stores
them. The client keeps one buffer, one `after_cursor`, one gap notice, and
one recovery: reread committed events from the last cursor, accept that
transient ones between are gone. Remove `ansi.progress`, `ProgressPush`,
and the second half of `PushBuffers`.

**Done when** `spec/ipc-v0.md` describes one subscription, and the gap test
in `tests/host_agent_runtime.rs` needs no second stream to be complete.

**Depends on** item 3 only in that both touch `server.rs`; order them so
the diffs do not overlap.

## 5. Two front doors to one house

**What stops the story.** A frontend reaches the journal over ipc; the
model reaches it over 9P. Same journal, two protocols, two ways to
subscribe, two ways to fall behind.

**Steps.** Build `/agents` as designed in observations.md: create, steer,
and observe sessions through files, backed by the same session-control
actions and the reader pool. Then serve the session's own view through
the same filesystem, so a frontend reads what the model reads rather than
speaking a second protocol. ipc shrinks to the transport that carries 9P
frames and nothing more.

**Done when** the frontend's progress view is a file it reads, the model
delegates by writing `/agents/new`, and the `client_methods` list in the
ipc handshake is empty.

**Depends on** items 3 and 4: one read path and one stream are what make a
single door possible.

**Landed:** the `/agents` half, including the dynamic 9P entries it needed
(`Listing`, `View`, `Control` in `crates/ninep`) and a fix to the vendored
rs9p readdir decoder. Creation and steering carry a namespace origin the
runtime trusts as the session acting for itself and the socket refuses.
**Open:** the frontend's half. Not a mount: macOS has no kernel 9P client,
and none is needed. The frontend opens the socket it already opens and
speaks 9P through the userspace client in `crates/ninep`, walking paths
and reading files the way a program reads descriptors. The shape it reads
is the shape a child already has, one level up:

```
agents/
  help
  new                write a JSON line to admit a child
  self/              the session that is looking
    config.json      agent, cwd, revision, limits
    status           idle | running turn 3 | waiting on question
    ctl              {"op":"send","text"} | {"op":"cancel"} | {"op":"answer","id","text"}
    pending          questions asked and not yet answered, one per line
    messages         turn, input, answer per line
    events           the journal, one event per line, read offset = cursor
    turns/<n>/       input, answer, status, events, progress
    agents/          the children, this same listing one level down
  <child>/           a child's self, the same files
```

The tree is rooted at whoever is looking: the model sees itself at
`/agents/self`, and a frontend attaching to a session gets the namespace
rooted there, so `attach` and the model use the same paths and no session
id appears in one. Below the root `self` is not repeated; `/agents/reviewer`
already is the reviewer's self, and its `agents/` lists the grandchildren.

Two files carry what ipc carries today. `events` makes the 9P read offset
the journal cursor: a reader that last saw cursor 41 reads at offset 41,
and because the journal is append-only that read returns the same bytes
forever, which is the consistent boundary the reader pool exists for. A
read past the end parks until the next event commits; the parked request is
the subscription and `Tflush` is how a reader leaves. `progress` takes the
same cursor numbering but keeps only a ring of recent lines; a read at an
offset the ring no longer holds returns one `{"gap":true,"after":n}` line
and continues. One numbering, one file retained, one not: item 4's stream
as two files. `events` is the source; `status`, `pending`, and `messages`
are projections computed from it when opened and store nothing it does
not. Whether `messages` should exist at all, or whether `turns/<n>/answer`
already says everything a parent needs, is an open question to settle when
this lands rather than now.

Then each command is a file operation. `ansi 'prompt'` writes `ctl`, takes
the turn id from the reply, and reads `turns/<n>/events` from offset 0
until the completed event. `attach` opens `status`, `events` at the last
cursor it saw, and `progress`. `sessions show --turn 3` reads
`turns/3/messages`. Answering a question is a line in `ctl`, as steering a
child already is.

What `crates/ninep` lacks: `View::read` returns the whole content and
ignores the offset. It needs a third entry beside `View` and `Control`, a
`Stream` with `read_from(cursor, wait)` and a flush hook, so a growing file
is served by offset and a read at the end can park. rs9p already routes
reads per fid, so parking is holding a reply, not a new protocol. The
`Agent` listing in `host/agents.rs` becomes the session view, served as
`self` for the session and as `<name>` under its parent, and
`ansi.journal.read`, `ansi.sessions`, `session.send`, and
`ansi.events.subscribe` each have a file they turn into.

## 6. One protocol

**What stops the story.** Item 5 empties ipc's client role, but ipc-v0 has
two audiences. The other is the launched peer: a plugin the runtime starts,
which speaks JSON-RPC on its stdin and stdout, publishes events with
`events.publish`, and answers the provider methods the runtime calls on it.
The control socket `ansi serve` uses, with `ansi.runtime.serve`,
`ansi.plugin.lease`, `ansi.plugin.release`, `ansi.project.record`, and
`ansi.project.revision`, belongs to that side too. As long as it exists,
the tree carries two protocols, two specs, and two framings for the same
idea: a process exposing things to read and things to write.

**Steps.** In order, each a landing on its own.

1. Item 5 lands: the frontend reads `/agents/self` and the `client_methods`
   list in the handshake is empty.
2. Plugins serve 9P over their stdio. A plugin exports a small tree the
   host mounts under `/tools/<plugin>`, which is already how MCP servers
   appear to the model except that the host stops translating. A provider
   call is a write to the plugin's `call` file; an event the plugin
   publishes is a line it writes into `events` on the host's side of the
   same connection; the `--describe` manifest becomes
   `/tools/<plugin>/manifest`, read once at mount. The control socket
   becomes the tree the frontend attaches to, with a `ctl` at the root for
   `serve` and `shutdown`. `initialize` is `Tversion` and `Tattach`; `ping`
   is a stat of the root.
3. Delete rather than shrink: `crates/ipc` (2,421 lines), `spec/ipc-v0.md`,
   `host/remote.rs`, `host/local_socket.rs`, and `host/control.rs`.

**Done when** `crates/ninep` is the only protocol in the tree, and what
remains is one dialect, one socket path, and one launcher.

**Check before step 2.** That rs9p's server accepts an arbitrary async
read and write pair rather than only a socket, so a plugin's pipes can
carry it. If it does not, a socketpair handed to the child at launch does
the same job.

**Also worth doing, for clients in other languages.** The guest mounts
9P2000.L, the Linux dialect, and rs9p as vendored answers only that. Most
third-party clients speak plain 9P2000. Accepting both is a fallback in the
`Tversion` handshake plus the plain dialect's open and stat messages, not a
second server, and it is what makes "a frontend in any language" true
rather than mostly true.

**Depends on** item 5.

## Order and shape

1, 2, 3, 4, 5, 6. The first two are renames and splits, safe to land any
day with the suite green. The third changes what the actor is for and
should land alone. The fourth changes the wire and the spec together. The
fifth is the product's own direction and earns its own chapter in
ARCHITECTURE.md when it lands. The sixth removes the second protocol and
is the point at which the story no longer has a door to explain.

Every step: its own worktree and branch, lint clean, full suite green,
one logical change per commit, and a sentence in ARCHITECTURE.md updated
the same day so the story never lags the code.
