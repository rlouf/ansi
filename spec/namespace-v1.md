# ansi namespace, version 1 (`ansi-namespace-v1`)

Status: normative.

This specification extends [`ansi-namespace-v0`](namespace-v0.md) by projecting
both granted external tools and built-in runtime actions as direct executable
commands (`#!/run/ansi-invoke`) backed by a hidden 9P protocol tree under
`.actions/{group}/{name}`.

Standalone helper scripts (`call`, `context`) are removed; every read is a file
and every action is an executable command inside its owning namespace directory.

## 1. Version

`version` at the root and at the top of every session's namespace reads
`ansi-namespace-v1\n`.

## 2. Internal action protocol (`.actions/`)

Every executable command in the session namespace is backed by a protocol
directory under `.actions/{group}/{name}` (mounted inside `/agent/.actions/` in
the VM and not symlinked at `/`):

| Path | Kind | Meaning |
|---|---|---|
| `.actions/{group}/{name}/action.json` | file | `ActionSpec` JSON document (`id`, `description`, `input_schema`, optional `command_path`, optional `permission`) |
| `.actions/{group}/{name}/call` | control | Accepts one JSON line `{"key"?:STRING,"input":VALUE}` (also accepting legacy `"id"`) and replies with a structured JSON `ActionReply` (`mode`: `sync`, `async`, or `refused`) |
| `.actions/{group}/{name}/{invocation}/input` | file | Admitted canonical JSON input (async actions) |
| `.actions/{group}/{name}/{invocation}/status` | file | Lifecycle state (`running`, `succeeded`, `failed`, `cancelled`, `unknown`) |
| `.actions/{group}/{name}/{invocation}/result` | stream | Terminal result JSON; a read blocks until terminal state |
| `.actions/{group}/{name}/{invocation}/ctl` | control | Accepts `cancel` or `{"op":"cancel"}` |

## 3. Executable commands

All executable stubs have mode `0o555` (`#!/run/ansi-invoke`) and accept
schema-derived CLI flags plus `-h`/`--help`, `--describe`, `--input FILE|-`,
`-o`/`--output FILE`, `--force`, and (on async external tools) `--key KEY` and
`--no-wait`. If a tool's own schema defines a colliding parameter name, that
parameter keeps the bare flag and the runtime option automatically falls back to
`--ansi-<name>`.

| Path | Backing action | Purpose |
|---|---|---|
| `tools/help` | — | Shared invocation guide and summary listing of mounted external tool groups |
| `tools/{group}/help` | — | Group/plugin description, granted tool summaries, and optional `HELP.md` text beside `plugin.yaml` |
| `tools/{group}/{name}` | `.actions/{group}/{name}` | Granted external tools (`web/search`, MCP plugins; async via `ActionBroker`; `help` is reserved) |
| `context/status`, `context/pins` | — | Read-only tab-separated summaries of prepared context and active pins |
| `context/{compact,restore,pin,unpin}` | `.actions/context/{op}` | Working-memory mutations (synchronous; unmounted when `context_vm` is disabled) |
| `events/{publish,wait,cancel}` | `.actions/events/{op}` | Stage downstream events, waits, and cancellations (synchronous). `wait` takes `type`, optional `fields` (exact equality on top-level payload keys), optional `where` (a subscription payload filter: dotted paths, lists of alternatives, and the `not`, `exists`, `glob`, `prefix`, and `contains` operators), and an optional `deadline`. In place of `type` it takes `any` or `all`: a list of up to 16 arms, each with its own `type`, `where` and `fields`, or `{"child": "<name or id>"}` for a child session, or `{"children": "all"}` for every child still working. A turn stages at most one wait. `wait` also takes `mail`, see section 7 |
| `sessions/{spawn,send,cancel}` | `.actions/sessions/{op}` | Create and steer child sessions (synchronous; raw `sessions/new` and `sessions/{id}/ctl` remain for frontends). `spawn` takes `parent_context`, see section 5 |

The entire trusted root namespace remains unchanged from `ansi-namespace-v0`.

## 4. Trusted frontend admission

On a trusted attachment to a session's own `sessions/self/ctl`, the first
`send` MAY omit the revision and invocation context. The runtime resolves
the active project revision and derives a standalone invocation context
from that revision's agent and base directory. The agent slug and text are
still required on the first send. Later sends inherit the pinned revision
and context unless a trusted frontend explicitly supplies replacements.

The optional `key` identifies the logical send within this session. A
repeated key returns the retained queue item, one-based turn number and
reserved run ID rather than admitting another turn. Clients MUST NOT reuse
a key for a different logical submission.

## 5. Direct turn inputs

A session `send` record MAY include an `input` JSON object, independently
of `text`, and the child `spawn` action and `sessions/new` control MAY
carry the same field. An authored agent may declare `input.schema` (Draft
2020-12). The runtime validates first direct turns (omission is validated
as an empty object) and any explicitly supplied follow-up input against
the pinned agent declaration before admitting work. Text-only follow-ups
are allowed. Event-routed invocations keep their event payload contract.

The runtime records explicitly supplied input in the immutable
`session.message.requested` event at `payload.input`. It is available
from `/events/trigger.json` while that turn runs, and to authorized
journal readers afterwards. Input is not inherited, and keyed retries
with different input are refused. The existing `turns/N/input` text file
retains its meaning. Input contracts are discoverable from the root
`status` document in `project.agents[].input`.

### What a child is told of its parent

The child `spawn` action and the `sessions/new` control MAY carry
`parent_context`, either `"brief"` or `"explicit"`. The runtime writes the
child's first message as a JSON envelope. It always holds `instruction`,
the objective, and `stdin`, an object with `provenance` and `text`.

* `"brief"` adds a `parent` object to the envelope. It names the parent
  session and carries up to three of its latest completed turns, each side
  cut at 1,000 characters, and up to ten commands a person ran in the parent
  or its descendants. It also gives the `ansi show` and `ansi history`
  commands that read the rest.
* `"explicit"` adds nothing. The child is told the objective, `stdin` and
  `input`. The runtime reads no parent turn or command for the admission.

When the field is absent, the child takes the mode of the admitting
session: `"explicit"` when that session was itself admitted with it, and
`"brief"` otherwise. A session admitted with `"explicit"` cannot admit a
child with `"brief"`. The runtime refuses that admission on both
attachments, for trusted clients and for guests. Narrowing from `"brief"`
to `"explicit"` is always allowed. An unknown value is refused before
anything is admitted.

| Entry point | Mode when nothing is said | To choose |
| --- | --- | --- |
| `ansi 'PROMPT' &` from a shell | `brief`. The job's parent is a shell bound for it, so the brief has no turns or commands | Not selectable |
| `sessions/spawn` in an agent's namespace | The session's own mode | `--parent-context explicit` |
| `sessions/new` on either attachment | The admitting session's mode | `"parent_context"` in the record |
| `Session.delegate()` in the Python SDK | `explicit` | `parent_context="brief"` |

The runtime records the mode in the child's immutable
`session.message.requested` event at `payload.context.delegation.parent_context`
and repeats it in the child's `status` and `config.json`. A brief is
recorded by leaving the field out, so requests stored by earlier runtimes
read as `"brief"`. Both modes keep the parent, root and run identifiers in
that record. Lifecycle, cancellation, tree limits and audit use them.

A keyed retry returns the admitted child only when the objective, the mode,
`input` and `stdin` all match. Any difference is refused and nothing is
queued. The runtime compares the mode the retry resolves to, so a retry that
omits the field matches only while the default still resolves to the stored
mode. The record is read from the journal, so the same rules hold after a
restart.

The mode limits what the runtime hands over and what the child's own session
files hold. It does not isolate the child. A child whose shell can run the
host's `ansi` command, or reach the root attachment, can still read any
session. Run such a child in a sandboxed shell when it must not.

## 6. Session result

Every session directory (`sessions/self/`, each child under `sessions/`, and
each `sessions/{session}/` at the root) gains `result`, a stream: the answer
the session came to rest on. A read waits while the session is running,
queued, or parked on a wait, and then yields the completed answer of its
latest turn, or nothing when that turn ended without one. `turns/{turn}/answer`
keeps its meaning and follows one turn.

A read of `result` or of `turns/{turn}/answer` by a session's own shell fails
with `EDEADLK` when the session read cannot start while the reading turn
runs: the reader is a delegated turn, the target has a turn queued, and
either no delegated slot or job-tree allowance is left for it or the reader
holds a lock it needs. Such a read would otherwise last until its command
timed out. The reader is expected to end its turn on a wait instead. A
trusted client holds nothing and always waits.

The session's `status` summary agrees with `result`. While the session is
parked on a wait its `status` field reads `waiting`, and `waiting_on` says in
a few words what the wait names: an event type, `child <id>`, `mail`, or
several of them after `any of` or `all of`.

## 7. Mailbox

Every session's namespace gains `mailbox/`, the mail its standing watches
hold. It is readable and changeable while a turn of the session runs; outside
a turn `pending` and `watches` are empty and the commands are refused.

| Path | Action | Purpose |
| --- | --- | --- |
| `mailbox/help` | — | How watches, mail and waiting on mail fit together |
| `mailbox/pending` | — | Unconsumed mail, oldest first, one message a line: id, type, source, age. At most 50 messages, then a line that says there are more; acknowledging what is shown brings the rest into view. Reading consumes nothing |
| `mailbox/{event id}` | — | One pending message as a JSON document: `id`, `type`, `source`, `payload`, `caused_by`, `timestamp_ms`, and the `watches` that caught it. Listed for ids that can name a file |
| `mailbox/watches` | — | The session's standing watches, one a line: handle, type, `fields` and `where` when set, and `(staged)` for one this turn added |
| `mailbox/watch` | `.actions/mailbox/watch` | Stage a standing watch: `type`, optional `fields` and `where` as for `events/wait`. Refused for runtime events, for a watch the session already holds, and past 16 watches |
| `mailbox/unwatch` | `.actions/mailbox/unwatch` | Stage the removal of the watch named by `id` |
| `mailbox/ack` | `.actions/mailbox/ack` | Stage the consumption of the pending message named by `id`, or of the one named by `through` and every earlier one |

The three commands are synchronous and staged like `events/{publish,wait,cancel}`:
they take effect when the turn commits. The running turn reads the mailbox as
its staged changes will leave it, so a watch it staged already lists what
arrived since the turn took its input, and a message it acknowledged is gone
from `pending`.

`events/wait` takes `mail` (a boolean) in place of `type`, and `{"mail": true}`
as an arm of `any` or `all`: the wait is satisfied when the session has mail.
It is refused when the session holds no watch. The messages a resumed wait
hands to the next turn leave the mailbox.

The usage meter line appended to a tool result ends with `| mail N` when the
running turn has `N` pending messages, and with `| mail 50+` when it has more
than `pending` lists. A mailbox is never read further than that.

### Observing another frontend

At the trusted root, the optional `journal/observation` control accepts one
JSON line `{"session":ID,"frontend":ID,"after":CURSOR,"through":CURSOR}`.
For a page from `journal/query` it returns one JSON record with `numbers`
(input event ID to one-based queue position), `own_runs` (the requesting
frontend's run IDs on this page, including retries), and `next_turn` (one
plus the entire session's queue length). The page excludes `after` and
includes `through`. Reading the control leaves the client's cursor unchanged.
Clients may use the individual queue and attempt files on older servers.

## 8. Conformance

`vectors/namespace/tree.json` lists every path a fresh runtime serves at both
attach points under `ansi-namespace-v1`, verified against a live runtime by
`tests/namespace.rs`.

## Checking session operations

[Session examples](vectors/namespace/sessions.json) pair a Rust session
request with the path on each attachment. The trusted control file takes
one line with `op` in place of `action`. Its path supplies the target ID.
Show reads the status document directly. Send and cancel return session
summaries immediately after processing the command. Send also returns a
queued receipt with turn number, event, queue item and run IDs. Missing
text, an invalid field type or reuse of a key with changed input fails.
The admission reply does not wait for a model answer. The `explicit_admit`
example is an admission that selects its input and omits the parent brief.

Run `scripts/dev protocol` twice to validate the examples against the Rust
types, the live tree and the SDK. Review path changes against the version
policy above. Keep optional additions readable by earlier clients. The
examples cover representative records. This specification defines the
contract, including blocking and error behavior.

### Session paths and records

In this table `S` means `sessions/{session}` at the root or `sessions/self`
on the session attachment. `T` means `S/turns/{turn}` with a one-based number.
The request names match [SessionRequest](../crates/session/src/session_request.rs).
The v1 tree classifies both snapshots and streams as files.

| Path | Operation or read | Response |
| --- | --- | --- |
| `sessions/index` at root | list | One session index entry per line |
| `S/status` | show | Session summary, including waiting status when parked |
| `S/ctl` | send, cancel | Summary, plus a queued receipt for send |
| `S/ctl` | name, fork, bind, command | Session and name, new session ID, session and workspace, or event ID and insertion flag |
| `S/sessions/new` or `sessions/new` on a session attachment | admit | Child path as a line of text. The parent comes from the attachment or directory. `parent_context` selects what the child is told of it, see section 5 |
| `S/config.json`, `S/session.json` | read | Configuration and activity records |
| `S/events`, `S/progress`, `T/progress` | stream | Event or progress records. Durable events carry a cursor |
| `S/result`, `T/answer` | blocking stream | Session or turn answer under section 6 |
| `T/input`, `T/status` | read | Original text or queue status label |
| `T/item.json`, `T/attempts` | read | Queue item or one attempt per line |

The [version policy](README.md#changing-a-contract) applies to stable paths and behavior.
The Python SDK uses the same examples in its test peer and a live TCP check.
It reads no fixture at runtime. Raw namespace calls remain available for
operations without a dedicated method. Plugin-defined records, action
discovery and unrelated namespaces are outside these session examples.
