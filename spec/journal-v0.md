# ansi journal, version 0 (`journal-v0`)

Status: normative.

This specification defines the logical journal shared by Python and the Rust
`ansi-journal` package (`ansi_journal` in Rust code). Its canonical JSON and
BLAKE3 addressing come from the sibling `ansi-substrate` package as defined by
`spec/substrate-v0.md`. It does not define a database schema, file layout,
payload placement policy, migration procedure, projection, or coordination
state.

The key words MUST, MUST NOT, SHOULD, SHOULD NOT, and MAY are interpreted as
described in RFC 2119.

## 1. Ownership boundary

The journal is an append-ordered sequence of immutable events. It defines the
event values, payload identity, append and query behavior, chain identity, and
verification rules that every backend implements.

Dispatch owns the storage backend, its connection or client, and transaction
boundaries. A backend MAY store canonical payload bytes inline, out of line,
compressed, or remotely. Such choices MUST NOT change the logical event,
payload address, chain bytes, or entry address.

## 2. Event model

A `DraftEvent` contains:

| field | type | meaning |
|---|---|---|
| `type` | non-empty string | event vocabulary; APIs MAY name it `event_type` |
| `source` | non-empty string | producer identity |
| `payload` | object | event-specific JSON value |
| `idempotency_key` | string or null | global retry identity |
| `caused_by` | event id or null | causal parent |
| `session_id` | string or null | session association |
| `run_id` | string or null | run association |
| `turn_id` | string or null | turn association |

A durable `Event` adds:

| field | type | meaning |
|---|---|---|
| `id` | non-empty string | opaque event identity |
| `timestamp_ms` | i64 | producer timestamp in Unix milliseconds |
| `cursor` | positive integer | backend-assigned append order |

Generated event ids conventionally use `evt_` followed by 32 lowercase UUID
hexadecimal digits. Directly appended ids remain opaque strings. An `evt_` id
is not a BLAKE3 address and is never parsed as one.

Cursors are strictly increasing across successful appends but need not be
contiguous. They order and paginate events; timestamps do not. A journal entry
pairs one Event with its exact canonical payload bytes, payload address,
previous entry address, and entry address. These identity values do not change
the caller-visible Event fields.

## 3. Payload identity

An event payload MUST be a JSON object. Its identity is:

```text
payload_bytes   = canonical_json(payload)
payload_address = content_address(payload_bytes)
```

`canonical_json` and domainless `content_address` are exactly
`spec/substrate-v0.md` §§2–3. Append MUST reject non-string object keys,
integers outside the i64/u64 union, non-finite floats, values outside finite
binary64, and non-JSON values.

The bytes are independent of physical placement. A read MUST return the same
logical payload object no matter how its backend keeps those bytes.

## 4. Chain identity

### 4.1 Canonical input

The version-0 chain value is this JSON array in this exact order:

```text
[
  0,
  id,
  type,
  source,
  payload_address,
  idempotency_key,
  caused_by,
  session_id,
  run_id,
  turn_id,
  timestamp_ms,
  previous_address
]
```

Every position is always present. Nullable fields and the genesis predecessor
are explicit JSON `null`. The canonical bytes use substrate-v0 §2. The leading
integer `0` is the chain format version.

Every semantic Event field participates. `cursor` is excluded because it is a
backend ordering token; the predecessor link already commits append order.
Payload bytes participate through `payload_address`, not by being embedded
again. A public entry mint nevertheless requires the Event's assigned positive
cursor because it produces a durable JournalEntry rather than a pre-append
chain preview.

### 4.2 Entry address and linkage

```text
entry_address = derived_address(
  "ansi 2026-09 cas chain",
  canonical_json(chain_value),
)
```

The first successful append has `previous_address = null`. Every later
successful append names the immediately preceding successful entry address.
A duplicate attempt creates no entry and leaves the head unchanged.
Mint APIs MUST reject payload or predecessor inputs that are not full-width
lowercase `b3:` addresses.

The Chain context also serves deterministic runtime chain links. The
version-framed JSON array distinguishes journal bytes from those raw inputs.

## 5. Append and idempotency

Append publishes one complete Event and chain entry into a single total order.
A conforming implementation MUST:

1. Require non-empty `id`, `type`, and `source` strings.
2. Look up the candidate `id`.
3. If no id matches and `idempotency_key` is non-null, look it up globally.
4. On an id match, canonicalize the candidate payload and require its payload
   address to equal the retained entry's; a divergent candidate MUST fail with
   stable reason `duplicate_id_payload_mismatch` because an id names one
   immutable event. On a matching id or on a key match, return the existing
   event with `inserted = false`. An id match takes precedence when the
   candidate id and key name different events. A key-matched candidate's
   payload and remaining metadata are not compared, so the key can absorb
   retries whose payloads legitimately differ. Step 1 still applies to every
   attempt before duplicate resolution.
5. For a new event, validate and canonicalize the payload, read the current
   head, assign a cursor greater than every prior cursor, and compute §3–4.
6. Publish the Event, identity values, and new head atomically, then return the
   new Event with `inserted = true`.

A failure publishes neither an event nor a new head. Concurrent successful
appends MUST form one total order. Concurrent candidates sharing an id or
non-null idempotency key insert at most one event. The storage transaction that
provides these guarantees belongs to Dispatch and is outside this specification.

## 6. Queries

`list_events` combines every supplied filter with logical AND:

- exact `type`;
- case-sensitive, literal `type_prefix`;
- exact `session_id`, `run_id`, `turn_id`, or `caused_by`;
- `cursor > after_cursor`.

Results are cursor-ascending by default and cursor-descending when
`newest_first` is true. A non-negative `limit` is applied after ordering;
zero returns no events. A negative limit MUST be rejected.

`get(id)` returns the exact event or none. `children(id)` is the
`caused_by = id` filter in cursor order. Turn and run conveniences are ordinary
filters.

`causal_chain(id)` follows `caused_by` and stops at null, a missing parent, or
a repeated id. It returns the oldest event reached through the requested event.
Missing parents and causal cycles are valid application metadata, not journal
chain corruption.

Journal-v0 defines no delete or clear operation. Retention is a storage policy
that must preserve whatever verification guarantee its owner claims; no
in-database seal can recreate deleted history.

## 7. Verification

Full verification walks entries in cursor order and MUST:

1. require strictly increasing cursors;
2. reject duplicate event ids and duplicate non-null idempotency keys;
3. canonicalize each logical payload and compare the exact bytes and
   `payload_address`;
4. require a null predecessor for genesis and the prior computed entry address
   thereafter;
5. reconstruct the complete §4.1 value and compare `entry_address`.

Verification is read-only and reports the first divergence with its stable
reason, event id when available, cursor when available, and number of entries
already checked. Stable reasons in v0 are `cursor_order`, `duplicate_id`,
`duplicate_idempotency_key`, `payload_encoding`, `payload_address`,
`previous_address`, `entry_address`, and `expected_head`.

Successful verification returns the number of checked entries and the current
head, which is null for an empty journal. Unanchored verification proves only
internal consistency of the retained sequence. A caller MAY supply an
externally trusted expected head; an explicitly supplied null value anchors an
empty journal, while omitting the argument requests unanchored verification.
Matching the anchor also detects deletion of the final suffix.
“Tamper-evident” applies only relative to such an external anchor.

## 8. Storage exclusions

Journal-v0 defines no database engine, schema, indexes, connection lifecycle,
transaction API, file layout, payload-size threshold, blob store, compression,
garbage collection, migration, backfill, compatibility epoch, seal, or repair
operation. An implementation's storage adapter is conforming when it presents
the exact logical behavior and identities above.

The committed pre-Phase-2 SQLite fixture is a regression oracle for the Python
runtime, not a journal-v0 storage artifact and not a format to migrate.

## 9. Conformance vectors

The normative vectors are:

- `spec/vectors/journal/chain.json` for complete events, exact canonical
  payload and chain bytes, payload addresses, predecessors, and entry
  addresses;
- `spec/vectors/journal/operations.json` for inserts, id-first duplicate
  resolution, idempotency, cursor/query ordering, literal prefixes, and causal
  traversal.

Python generated both files from the pre-change journal behavior plus the
already-frozen substrate primitives. Python and Rust MUST consume the same
files directly and reproduce every byte, address, append result, query result,
causal result, and final head.

## Appendix: ansi event vocabulary

This appendix is owned by ansi and describes the event types the merged
runtime appends on top of the journal-v0 contract above. Everything in §§1–9
is frozen; this appendix may grow. Every event below is an ordinary journal-v0
event: an object payload, a producer `source`, and optional `session_id`,
`run_id`, `turn_id`, and `caused_by` links. Types are listed by the component
that appends them.

### Ingress

| type | source | payload | appended by |
|---|---|---|---|
| `session.message.requested` | `user` | `message`, `agent_id`, `session_id`, `run_id`, optional `context`, `input`, `lock_keys` | dispatch, for a direct turn; binds one queue item, invocation context, and selected authored locks in the same transaction |
| `agent.<slug>.scheduled` | `scheduler` | `date` (calendar date), `timestamp` (RFC 3339 occurrence) | the host's scheduler, as ordinary application ingress; idempotency key `schedule:<slug>:<cron>:<timestamp>` |
| any declared application type | connector or caller identity | the declared schema | `ingest_event`; routed by the manifest's `subscribes` declarations |

External ingress MUST NOT use the `runtime.*` namespace. Events under
`runtime.*` and `ansi.*` are facts, never queueable ingress: dispatch
indexes them but creates no work item for them.

### Session facts, owned by ansi

A frontend states each of these through the session's `ctl` and the runtime
judges and appends it; no client appends a session fact itself.

| type | source | payload | meaning |
|---|---|---|---|
| `ansi.session.forked` | `user` | `parent_session`, `parent_cursor`, `turn` | the first event of a forked session; `caused_by` names the parent turn's event, and the fork's timeline is the parent's timeline up to `parent_cursor` followed by its own events |
| `ansi.session.named` | `user` | `name` (string, or null to clear) | names a session for people; the latest fact on the session wins, names resolve after exact ids and before id prefixes, and naming is not activity for recency |
| `ansi.shell.bound` | `shell` | `workspace` | binds a person's shell to a session in a workspace, so the session is resumable before its first turn; idempotency key `shell-bind:<session>` |

### Job facts, owned by ansi

The host appends `ansi.job.*` facts with source `ansi:jobs`. They are facts,
not queueable ingress and not model instructions. Job parentage is held in the
first requested turn's `context.job`; it never uses `ansi.session.forked`.
That context retains the parent/root/job/run identities, completed-parent
cursor, admission key, objective, revision, agent, limits, worktree snapshot,
invocation cwd, and filter policy. Explicit stdin and the bounded brief remain
in the requested message; full history is referenced rather than copied.

| type suffix | retained meaning |
|---|---|
| `interrupted` | unknown effects after runtime loss |
| `cancelled`, `run_cancelled` | explicit subtree or run cancellation intent, expanded during recovery |
| `limits` | pinned root delegation depth and concurrency limits |
| `result` | terminal child turn's queue/run, status, bounded summary, workspace, and trace reference |
| `joined` | one compact result on the parent, keyed by child queue identity; source-labelled evidence at a coherent prompt boundary |

A child is joined when its session comes to rest: its latest turn is terminal
and the session has no active wait. A child that ends a turn on a wait is
parked, and that turn is not joined; the turn that later resumes the wait is,
once the session rests. A turn that a later turn follows is never joined.
Cancelling a subtree cancels the active wait of every session in it. After
runtime loss, a parked child whose parent was interrupted has its wait
cancelled and is recorded as `interrupted`.

Result and join identities are `job-result:<queue ID>` and `job-join:<queue ID>`.
If result persistence precedes a crash, recovery reuses it to finish the join;
repeated waits or attachments cannot create another join. Joins do not begin
a model turn and are never synthetic tool results. A parent that ended its
turn on a wait for the child is resumed by that wait: an arm on
`ansi.job.joined` with the child's `session_id`, whose resolution carries the
join as a message. Synchronous child stdout
remains in the parent's actual Bash result. Descendant executed commands keep
their own session/actor/execution IDs when projected into root shell history.

`ansi.shell.command` events reference immutable command and captured-output
objects; human commands remain observations, not model tool calls. Started
commands with unknown outcomes are distinguishable from completed executions.
Waiting-worker slots and temporary lock suspension are live coordination state;
recovery fences abandoned ownership instead of treating those locks as durable.

### Plugin facts, owned by ansi

A plugin call is a command the shell ran through a plugin's shim. The
source is the agent whose shell ran it (`agent:<slug>`) or `user` for a
command the person ran with `!` or `!!`. `caused_by` names the
`ansi.tool_call.started` event of the shell for an agent's call and is
absent for a person's. The started event's id is
`ansi.plugin.call.started:<call_id>`, and the terminal fact is caused by it.
Credentials never appear in any payload; rendered output stays in the
shell's captured result, not here.

| type | source | payload | meaning |
|---|---|---|---|
| `ansi.plugin.call.started` | agent or `user` | `call_id`, `plugin`, `version`, `manifest` (content address), `account`, `command`, `permission`, and `tool` + `input` or `method` + `url` | a plugin command passed argument validation and policy and is being performed |
| `ansi.plugin.call.completed` | agent or `user` | the started payload plus `duration_ms`, `result` (`stdout_chars`, and `file_bytes` + `file_path` for a file result) | the command produced a result |
| `ansi.plugin.call.failed` | agent or `user` | the started payload plus `duration_ms`, `error` (`code`, `message`) | the backend or the renderer failed; `code` is one of the plugin error codes |

### Turn and run lifecycle, owned by dispatch

Dispatch appends `runtime.queue_item.{available,claimed,completed,cancelled,
cancel_requested,dead_lettered}`, `runtime.attempt.{started,completed,failed,
cancelled}`, `runtime.wait.{created,matched,timed_out,cancelled}`,
`runtime.watch.{added,removed}`, `runtime.mailbox.consumed`, and
`runtime.deferred_publication.{created,published,cancelled}` through the
trusted adapter. Their payloads and transitions are the Dispatch vectors'
concern. A *turn* in ansi's transcript is one queue item on a session, numbered
in queue order; an *attempt* is one execution of that item.

Dispatch also appends `runtime.release.started` when a release starts to serve
a store that last recorded a different release, or none. Its payload carries
`ansi_version`, `base_epoch`, `projection_epoch` and `journal_level`. A second
start of the same release appends nothing, so the journal holds one entry for
each change of release. The entry feeds no projection, and a release that
predates it skips it like any other `runtime.` type it does not index.

`journal_level` is the newest journal vocabulary the release reads and writes.
The level of a store is the highest level in its release entries. A store
without a release entry is at level 1, and so is an entry without the field.
A release refuses to open or to import a journal above its own level, and the
refusal changes nothing. Raise the level only when an older release would read
a new entry incorrectly: a new `runtime.` type that must feed a projection, or
a changed meaning of a field that a projection reads. A new type that an older
release can skip keeps the level.

Two examples show the rule. A release adds `runtime.review.requested`, and only
a projection that the same release adds reads it. An older release skips the
type and computes the same queue, sessions and waits as before. The level
stays. Another release adds a field to `runtime.wait.created` that decides
which events satisfy the wait. An older release ignores the field and would
wake a session on an event that the wait does not hear. The level goes up.

A release that raises the level of a store saves the journal first, as the
verified export of `ansi runtime journal export`, and does not serve the store
when it cannot. A
release at the lower level then refuses the store, and the saved journal is the
only way back: an entry is never written again in an older form. A change of
projection layout is not a change of level. Projections hold nothing that the
journal does not, so a release rebuilds them from the journal when their epoch
differs from its own, whether the epoch is older or newer.

`runtime.wait.created` carries `from_cursor`, the cursor of the input of the
turn that created the wait. An event satisfies the wait only when the wait
hears it, as defined under "Own events" below. A wait recorded without
`from_cursor` listens from its own creation. `runtime.wait.matched` names the first event that
satisfied the wait in `matched_event_id`, `event_type` and `payload`; when
more than one had arrived it also lists every one, oldest first, under
`messages` (`event_id`, `event_type`, `payload`), and counts those beyond the
bound of 32 in `messages_omitted`.

An ingress event is delivered to waits only once it has been routed, so
routing decides first how a session receives it. Routing leaves out a session
whose active wait the event satisfies: that session receives the event once,
as the match of its wait, and not as a routed turn as well. A session holds
one wait: a `runtime.wait.created` for a session that already holds an active
one replaces it, and the older wait ends as cancelled with that creation as
its terminal fact. The input of a turn queued for a session that holds
watches is consumed from its mail.

A wait may listen on up to 16 arms. `runtime.wait.created` then lists them
under `arms`, each with `event_type`, `fields` and an optional `where`, and
names its `mode`: `any` when one arm with an event is enough, `all` when every
arm needs one. The first arm is also the one at the top of the payload, so a
wait on one event type has no `arms` and reads as mode `any`. A session still
holds one active wait. For such a set `runtime.wait.matched` always carries
`messages`, and each message lists the positions of the arms it satisfied
under `arms`. When the deadline of a set passes, `runtime.wait.timed_out`
carries the `messages` that had arrived and, under `unsatisfied`, each arm
that had none, with its position as `arm`.

An arm may carry its own `from_cursor` and then listens from there instead of
from the wait's position; it must not lie beyond the wait's creation. The
host uses it for an arm on a child whose every turn was joined before the
waiting turn began, so that the arm is satisfied by that last join.

**Own events.** One rule says whether a listener, an arm of a wait or a
standing watch, hears an event. The event must lie after the position the
listener listens from. An event written by the turn that created the listener
is heard only when it also lies after the listener's creation: what a turn
publishes before it starts listening is not its own answer, and what it
schedules for later is. That turn is told by its run, which the event and the
listener's creation both carry; a listener recorded without a run is told by
its session. An event that carries no run or another one, such as a child's
join or what a later turn of the session publishes, is heard from the
position the listener listens from.

A *standing watch* is what a session keeps listening for whether or not it
waits. `runtime.watch.added` carries its `handle`, the `session_id`, an
`event_type`, `fields`, an optional `where`, and `from_cursor`, the cursor of
the input of the turn that added it; `runtime.watch.removed` names the
`handle`. A session holds at most 16 watches. The runtime removes the watches
of every session in a subtree that is cancelled, and of a child that recovery
interrupts; such a removal carries a `reason`.

The session's *mail* is not journaled. It is every event that a watch hears
and that satisfies it, less what the session consumed. `runtime.mailbox.consumed` records what a turn
acknowledged: each event under `event_ids`, and, when it names `through`,
that event and every earlier one, which moves the session's watches up to it.
The events a `runtime.wait.matched` or `runtime.wait.timed_out` hands to a
session that holds watches are consumed as well.

A watch's position moves forward, so that reading mail costs what is pending
and not what the journal has gathered. When a session consumes mail, and when
one of its turns ends, each of its watches moves past every earlier event
that is not its mail any more: events it does not catch, and events the
session consumed. It stops just before the oldest message it still holds.
Only the journal before the event that triggers the move is looked at, so a
replay moves the watch to the same place.

An arm whose `event_type` is `ansi.mailbox` stands for the mailbox: it has an
event when the session has mail, from wherever each watch listens, not from
the wait's position. As for any arm, what the waiting turn wrote before the
wait existed does not satisfy it. No event has that type.

### Model and tool calls, owned by the agent runner

The runner appends these while a turn runs, before the next step begins, so a
crash leaves an accepted call with no result and nothing else. `session_id`,
`run_id`, and `turn_id` come from the invocation; `source` is
`agent:<slug>`.

| type | payload | caused_by | idempotency key |
|---|---|---|---|
| `ansi.model_call.completed` | `content`, `reasoning`, `tool_calls` (provider objects), `prompt_object_id` (address of the prompt object, see below), `_timeline_type: "model"` | the previous timeline event | `ansi.model_call.completed:<event id>` |
| `ansi.tool_call.started` | `tool_call_id`, `name`, `input` (parsed arguments), `arguments` (raw string), `status: "pending"`, `capability_id` when the call validated, `_timeline_type: "tool_call"` | the model call that requested it | `ansi.tool_call.started:<call id>` |
| `ansi.tool_call.completed` / `ansi.tool_call.failed` | `tool_call_id`, `name`, `status`, `result` (the tool's result object), `capability_id`, `model_telemetry`, `_timeline_type: "tool_result"` | the same model call | `<type>:<event id>` |
| `ansi.turn.failed` | `reason`, `content`, `_timeline_type: "turn_aborted"` | the last timeline event | `ansi.turn.failed:<event id>` |
| `runtime.effect.{planned,started,completed,failed,ambiguous}` | `effect_key`, `operation`, `semantics`, `scope`, `queue_item_id`, `params`, `status`, `result` | the tool call | `<type>:<effect key>` |

Effect facts are appended only for tools whose capability declares delivery
semantics. In ansi that is `bash` in background runs, where dispatch's retry
policy would otherwise re-run a command whose outcome is unknown; interactive
sessions carry no retry policy and rely on the tool-call events alone.

### Addressed objects

The runner also persists substrate objects and derivations through
`persist_trace`: the exact prompt sent for each model call (kind `prompt`,
linking its component objects) and the derivation from prompt to output. A
`ansi.model_call.completed` event references its prompt by `prompt_object_id`.
Objects are stored once by content address; an event never repeats a stored
object's content. The trace batch produced today also stores assistant
messages, tool calls, and tool results as objects, which duplicates the
events above; that duplication is scheduled to go when the transcript
projection is built on these events.

### Transcript projection

ansi's transcript for a session is a pure function of the events above: turns
from queue items in cursor order, each turn's steps from the `ansi.*` events
carrying its `run_id`, and the request shown by `/request` from the prompt
object the model-call event names. The same projection serves interactive
and background sessions.
