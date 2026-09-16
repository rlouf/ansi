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
| 5. Two front doors | `/agents` over 9P: list, `new`, `status`, `messages`, `pending`, `config.json`, `ctl` | the frontend still speaks ipc; mounting the filesystem for it is the remaining half |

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
actions and the reader pool. Then serve the session's own view to the
frontend through the same filesystem, so `attach` mounts what the model
sees rather than speaking a second protocol. ipc shrinks to the transport
that carries 9P frames and nothing more.

**Done when** the frontend's progress view is a file it reads, the model
delegates by writing `/agents/new`, and the `client_methods` list in the
ipc handshake is empty.

**Depends on** items 3 and 4: one read path and one stream are what make a
single door possible.

**Landed:** the `/agents` half, including the dynamic 9P entries it needed
(`Listing`, `View`, `Control` in `crates/ninep`) and a fix to the vendored
rs9p readdir decoder. Creation and steering carry a namespace origin the
runtime trusts as the session acting for itself and the socket refuses.
**Open:** the frontend's half, where `attach` mounts the session's view
instead of speaking ipc, and the `client_methods` list shrinks to nothing.

## Order and shape

1, 2, 3, 4, 5. The first two are renames and splits, safe to land any day
with the suite green. The third changes what the actor is for and should
land alone. The fourth changes the wire and the spec together. The fifth
is the product's own direction and earns its own chapter in
ARCHITECTURE.md when it lands.

Every step: its own worktree and branch, lint clean, full suite green,
one logical change per commit, and a sentence in ARCHITECTURE.md updated
the same day so the story never lags the code.
