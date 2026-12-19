# ansi namespace, version 0 (`ansi-namespace-v0`)

Status: normative.

This specification defines the tree a runtime serves over 9P2000.L: the
paths a client can walk, whether each is a directory, a file to read, or a
control file that also takes writes, and what each one means. Frontends,
scripts, and the model inside the VM all read and steer ansi through these
paths, so they are a contract; how the runtime computes them is not.

The key words MUST, MUST NOT, SHOULD, and MAY are interpreted as described
in RFC 2119. [README.md](README.md) says what counts as a compatible change.

## 1. Attaching

A runtime serves one tree on two sockets.

- **The runtime's socket**, `RuntimePaths::socket()` beside the database,
  is for the host's own clients. Attaching with an empty name gives the
  root (§3). Attaching with a session id gives that session's namespace
  (§4); the runtime creates the session's actor if it has none yet.
- **The private socket**, forwarded into the VM, is for the guest. A client
  attaches at the root and MUST walk to the actor whose name it was given,
  `p-` and a UUID. That root MUST NOT be listable: the actor's name is the
  guest's credential. A plugin lease's token is a second name for its
  session's actor.

Paths below are relative to the attach point. `{session}`, `{turn}`,
`{queue_item}`, `{event}`, `{object}`, `{revision}`, and `{actor}` stand for
names the runtime generates.

Every file ends each record with a newline. A **document** is one JSON
object on one line. A **control file** accepts one line per write and
answers on the same open handle; a line it refuses is answered with an
error, not a partial effect. A **stream** is a file a read may wait at the
end of for more.

## 2. Version

`version` exists at the root and at the top of every session's namespace.
It reads `ansi-namespace-v0` and a newline. A client SHOULD read it on
attach and MUST refuse a version it does not know. A runtime from before
this file existed serves this layout; a client MAY treat a missing `version`
as `ansi-namespace-v0`.

## 3. The root

Served only to a client attached with an empty name on the runtime's own
socket.

| Path | Kind | Meaning |
|---|---|---|
| `version` | file | §2 |
| `now` | file | the host clock, RFC 3339 in UTC, read on each open |
| `status` | file | a document: which runtime this is (`instance_id`), and what it serves |
| `ctl` | control | `{"op":"serve"}` loads the workspace's agents and serves them; `{"op":"reload"}` loads them for future ingress; `{"op":"drain","for_ms":N}` holds new turns back for N milliseconds, except a delegated turn whose parent turn runs, and ends by itself; `{"op":"resume"}` ends a drain; `{"op":"shutdown"}` stops the host after replying |
| `journal/publish` | control | one fact per line (untargeted, routed by the project's rules, or targeting `session_id` with `delivery` `queue`, `steer`, or `cancel`); answered with the retained event's identity and cursor |
| `journal/query` | control | an event filter as one line; answered with the matching events, one per line, in cursor order |
| `journal/requeue` | control | `{"queue_item_id":ID,"force"?:BOOL}` re-enqueues a terminal failed, cancelled, or dead-lettered queue item |
| `journal/stream` | stream | every durable journal event in cursor order, one per line; the first read's offset is the cursor to start after, and reads past the end wait for new commits |
| `journal/events/{event}` | file | one event, as `journal-v0` defines it. The directory is not listable: a client asks for the id it holds |
| `journal/objects/{object}` | file | one content-addressed object. Not listable |
| `journal/queue/{queue_item}/item.json` | file | a queue item |
| `journal/queue/{queue_item}/attempts` | file | its attempts, one per line |
| `journal/attempts` | file | every attempt, one per line |
| `consumers/{consumer}/cursor` | file | durable checkpoint document `{"consumer":NAME,"cursor":N}` for a stream consumer |
| `consumers/{consumer}/ctl` | control | `{"cursor":N}` or `N` updates a stream consumer's durable checkpoint |
| `sessions/index` | file | every session, one document per line, for a picker to read at once |
| `sessions/{session}/` | directory | the session, in the shape of §4.2. A lookup takes an id, a name, or an unambiguous id prefix |
| `plugins/lease` | control | `{"session":ID,"pid":N}` leases the plugin programs for a person's shell; the reply names the lease and its secret's file |
| `plugins/release` | control | `{"lease_id":ID}` ends a lease |
| `project/record` | control | a project revision a frontend compiled, retained so turns can pin it; the reply names it |
| `project/revisions/{revision}/` | directory | a retained revision: `revision.json`, and `skills.json` for the skills its root offers. Not listable |
| `{actor}/` | directory | each session's namespace (§4), by its actor name |

## 4. A session's namespace

What a client attached by session id sees, and what the model in that
session's VM sees at `/`.

### 4.1 Top level

| Path | Kind | Meaning |
|---|---|---|
| `version` | file | §2 |
| `help` | file | what the namespace offers, in prose for the model |
| `now` | file | as at the root |
| `self` | file | this namespace's actor name, `p-` and a UUID: the name that reaches it on the private socket |
| `context/help` | file | how to inspect working context, page objects, and compact, restore, pin, or unpin components |
| `context/current.json` | file | the last model call prepared for this session: messages, tools, addressed prompt components (with `estimated_tokens`), active `compactions`, history selection, and token summary; `not_prepared` before the first |
| `context/pins.json` | file | active harness-required pins (`created_by: "harness"`) and agent-authored pins (`created_by: "agent"`), with scope, authority, and reason |
| `context/ctl` | control | one JSON command per line (at most 64 KiB): `compact`, `restore`, `pin`, or `unpin`; refused lines fail with no partial effect (§4.5) |
| `context/objects/{object}` | file | one immutable trace object belonging to this session's prompt history. The directory is not listable: a client asks for a `b3:...` id it holds |
| `context/outputs/` | directory | full `stdout`/`stderr` files spilled from oversized `bash` outputs truncated inline during this session (`{seq}-{stream}.log`) |
| `events/` | directory | triggering event, publishable schemas, and staged event/wait/cancel proposals (§4.4) |
| `skills/help` | file | index of the skills the session's agent may use |
| `skills/{name}/` | directory | read-only tree of one skill (`SKILL.md` and companion files), mounted while the session's agent may use it |
| `tools/help` | file | the tool services mounted for the session |
| `tools/{group}/{name}/` | directory | one tool service (§4.3), mounted while the session's agent may use it |
| `agents/` | directory | authored agents mounted via `mounts:` (`agents/{slug}/{AGENT.md,bin,hooks,skills,sessions}`); empty when no mounts are declared |
| `sessions/help` | file | how to work with live sessions through files |
| `sessions/new` | control | `{"objective":…}` with optional `name` and `key` admits a child; the reply is its path (`/sessions/…`) |
| `sessions/self/` | directory | this session (§4.2) |
| `sessions/{child}/` | directory | each child it admitted, by name or id, in the same shape |

### 4.2 A session directory

The shape of `sessions/self/`, each child under `sessions/`, and each
`sessions/{session}/` at the root. `events` is the source; every other file
is computed from the journal when it is opened.

| Path | Kind | Meaning |
|---|---|---|
| `status` | file | the session's one summary |
| `config.json` | file | how the session was admitted |
| `session.json` | file | the runtime's record of it |
| `events` | stream | the session's journal, one event per line with its cursor. The offset of the first read is the cursor to start after. While open, observations a running turn reports and the journal does not keep are interleaved as lines without a cursor; `{"gap":true}` means some were missed |
| `progress` | stream | those observations alone, from when the file was opened |
| `ctl` | control | one `{"op":…}` per line: `send`, `cancel`, and, from a frontend only, `name`, `fork`, `bind`, `command`. A session's first `send`, to its own `ctl`, also names `agent`, `revision_id`, and `context` |
| `sessions/` | directory | its children, with `help` and `new` as in §4.1 |
| `turns/{turn}/` | directory | one turn, numbered from 1 |
| `turns/{turn}/input` | file | the prompt |
| `turns/{turn}/status` | file | `queued`, `running`, `completed`, `cancelled`, or `failed` |
| `turns/{turn}/answer` | stream | the completed answer; a read waits until it exists |
| `turns/{turn}/progress` | stream | what the turn reports while it runs |
| `turns/{turn}/item.json` | file | the turn's queue item |
| `turns/{turn}/attempts` | file | its attempts, one per line |

### 4.3 A tool service

| Path | Kind | Meaning |
|---|---|---|
| `help` | file | what the tool does |
| `input.schema.json` | file | the JSON Schema its input satisfies |
| `call` | control | read-only, it returns help. Written with one line `{"id":KEY,"input":…}`, at most 64 KiB, it admits an invocation, and a read of the same handle returns the invocation's path. A repeated `id` names the same invocation |
| `{invocation}/input` | file | the admitted input |
| `{invocation}/status` | file | the invocation's state |
| `{invocation}/result` | stream | its result; a read waits until it exists |
| `{invocation}/ctl` | control | controls the invocation |

Closing a handle never cancels accepted work.

### 4.4 The events directory

Every session's namespace serves `events/` so the model can inspect the event
that triggered the turn and stage downstream events, waits, or cancellations
through Bash without separate model-side control tools.

| Path | Kind | Meaning |
|---|---|---|
| `help` | file | how to inspect the trigger and stage proposals |
| `trigger.json` | file | the triggering event for the active turn, or `{"status":"none"}` before a turn runs |
| `schemas/` | directory | one `{event_type}.json` file per event type the active agent may publish (its opt-in JSON Schema or `{}`) |
| `publish` | control | `{"type":EVENT,"payload":{…},"at"?:RFC3339}` stages an event publication, validated against `publishes` and any opt-in schema |
| `wait` | control | `{"type":EVENT,"fields"?:{…},"deadline"?:RFC3339}` stages a wait for a matching durable event |
| `cancel` | control | `{"handle":HANDLE,"reason"?:…}` stages cancellation of an existing wait or deferred publication |
| `pending` | file | the proposals currently staged for this turn, one document per line |

Staged proposals are NOT durable until the turn completes, at which point
Dispatch commits them atomically. On turn failure or cancellation, staged
proposals are dropped. Delegated child sessions are refused writes to
`publish` and `wait`.

### 4.5 The context directory

Every session's namespace serves `context/` strictly within that session (never
under another session's directory or the root `sessions/{session}/`) so an agent
can inspect and manage its own working memory without mutating the underlying
`journal-v0` history.

`context/ctl` accepts one JSON object per line (at most 64 KiB) with no unknown
fields and replies with one JSON document on the same open handle:

- `{"op":"compact","components":["b3:…",…],"summary":"…"}` replaces one or more
  completed, non-pinned components with a derived `compacted_context` component
  (`representation: "summary"`, `AgentCompaction:v1` derivation, summary at most
  16 KiB). Harness-pinned components, agent-pinned components, in-flight tool
  calls, and sets that split an assistant `tool_calls` message from its matching
  `tool_result` components are refused (compacting a single `tool_result` alone
  preserves `role: "tool"` and `tool_call_id`). Chained compactions over earlier
  `compacted_context` summaries are supported. Replies
  `{"ok":true,"op":"compact","object_id":"b3:…","replaced":["b3:…",…]}`.
- `{"op":"restore","object_id":"b3:…"}` uncompacts an active compaction by its
  derived `b3:…` `object_id` (chained compactions MUST be restored tip-first).
  Replies `{"ok":true,"op":"restore","object_id":"b3:…","restored":["b3:…",…]}`.
- `{"op":"pin","object_id":"b3:…","reason"?:STRING}` pins a component (optional
  reason at most 512 chars) so automatic transforms (`StructuralTrim`,
  `DropOldest`) never trim or drop it. Replies
  `{"ok":true,"op":"pin","object_id":"b3:…"}`.
- `{"op":"unpin","object_id":"b3:…"}` removes an agent-authored pin; harness
  pins (`created_by: "harness"`) are refused. Replies
  `{"ok":true,"op":"unpin","object_id":"b3:…"}`.

Accepted mutations are committed durably through the runtime actor before
replying, take effect on the next model call in the same turn, persist across
subsequent turns and restarts, and are inherited by forked sessions up to
`parent_cursor`. `context/objects/` is not listable and MUST serve only `b3:…`
object IDs belonging to that session's own trace history (including fork
ancestors up to `parent_cursor`).

## 5. Conformance

`vectors/namespace/tree.json` lists every path a fresh runtime serves at
both attach points after one turn, with its kind, generated names replaced
by the placeholders of §1. `tests/namespace.rs` starts a runtime, walks it,
and compares. Paths that are not listable, mounted skills, and tool services,
which exist only while mounted, are specified above and not in the vector.
