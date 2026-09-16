# ansi inter-process protocol, version 0 (`ipc-v0`)

Status: normative.
Audience: anyone implementing an ansi peer or runtime in any language.

The key words MUST, MUST NOT, SHOULD, SHOULD NOT, and MAY are to be
interpreted as described in RFC 2119.

Conformance vectors live in `spec/vectors/ipc/`. An implementation MUST pass
the vectors that apply to its role.

## 1. Model

The protocol is a newline-delimited JSON-RPC 2.0 profile. A **peer** and a
**runtime** can both send requests after initialization. Logical roles control
which methods each side may use:

- A `source` peer publishes ingress events.
- A `client` peer queries and controls the runtime and receives committed-event
  notifications.
- A `provider` peer serves methods that it declares during initialization.

Roles describe permissions. They do not describe which process started the
other process. A peer may request more than one role.

The protocol defines message shapes, initialization, authorization,
correlation, flow control, and connection state. Method implementations and
process supervision are outside the protocol.

## 2. Transport and framing

Messages use UTF-8 newline-delimited JSON:

- One line contains exactly one JSON object.
- Writers MUST terminate every message with one `\n` byte and flush it.
- Readers MUST also accept one complete final JSON object at end-of-stream
  without a terminating newline.
- Empty lines are invalid.
- JSON-RPC batch arrays are not supported.
- A JSON line MUST NOT exceed 8 MiB, excluding its terminating newline.
- A raw newline cannot occur inside a JSON string. Writers escape it as `\n`.

A receiver MUST bound memory while reading malformed or oversized input. It
MUST surface a bounded violation and MUST NOT crash. It MAY send a JSON-RPC
error. The process supervisor decides whether repeated violations terminate a
process. When a parsed invalid value is unambiguously a request, the receiver
retains any valid request id for that error response.

JSON serialization is not identity-bearing. Readers accept ordinary valid
JSON. Writers emit compact JSON without insignificant whitespace. Object key
order has no protocol meaning.

## 3. JSON-RPC profile

Every message carries `"jsonrpc":"2.0"`. Unknown top-level members MUST be
ignored.

### 3.1 Request identifiers

A request `id` is a JSON string or an integral JSON number in the union of
`i64` and `u64`. It MUST NOT be `null`, a Boolean, a fraction, an array, or an
object.

Each sender owns its identifier namespace. Both sides may therefore have
request id `1` open at the same time. A sender MUST NOT reuse an identifier
while its earlier request remains unanswered.

An error response may use `id: null` only when the receiver cannot recover a
valid request identifier. A success response MUST carry the identifier of its
request.

### 3.2 Request

```json
{"jsonrpc":"2.0","id":1,"method":"session.list","params":{}}
```

`method` is a non-empty string. `params`, when present, is an object. Protocol
methods with no arguments carry `params: {}`. A request contains neither
`result` nor `error`.

### 3.3 Notification

```json
{"jsonrpc":"2.0","method":"event","params":{"event":{}}}
```

A notification is a request without `id`. The receiver MUST NOT answer a
notification. A notification contains neither `result` nor `error`.

### 3.4 Success response

```json
{"jsonrpc":"2.0","id":1,"result":{}}
```

A success response carries exactly one `result` member. JSON-RPC permits any
JSON result, including `null`. Protocol methods in this specification return
objects.

### 3.5 Error response

```json
{
  "jsonrpc":"2.0",
  "id":1,
  "error":{
    "code":-32000,
    "message":"Provider request failed",
    "data":{"code":"channel_not_found","retryable":false}
  }
}
```

An error response carries exactly one `error` member. `error.code` is an
integral `i64`, `error.message` is a string, and optional `error.data` is any
JSON value. It contains no `result` member.

Application and provider failures use the server-error range from `-32000` to
`-32099`. Their `data` object carries a stable string `code`. It also carries a
Boolean `retryable` when retry behavior is meaningful.

### 3.6 Standard errors

| code | message | use |
|---:|---|---|
| `-32700` | `Parse error` | malformed JSON |
| `-32600` | `Invalid Request` | invalid JSON-RPC shape or connection state |
| `-32601` | `Method not found` | unknown or unauthorized method |
| `-32602` | `Invalid params` | invalid protocol-method parameters |
| `-32603` | `Internal error` | unexpected implementation failure |

Malformed JSON and invalid requests use `id: null` when a valid id cannot be
recovered. A receiver does not send an error in response to an invalid
response or notification; it surfaces a local protocol violation instead.

## 4. Initialization

`initialize` is the first request from a peer to the runtime. No other request
or notification is valid before its successful response. A connection may
initialize only once.

### 4.1 Request

```json
{
  "jsonrpc":"2.0",
  "id":1,
  "method":"initialize",
  "params":{
    "protocol_versions":[0],
    "peer":{"name":"filesystem","version":"0.1.0"},
    "roles":["source","provider"],
    "event_types":[
      {"type":"file.created","schema":"file.created@1"}
    ],
    "methods":[{"name":"file.archive"}],
    "heartbeat_seconds":10,
    "max_in_flight":64
  }
}
```

The parameter members are:

| member | type | required | meaning |
|---|---|---|---|
| `protocol_versions` | non-empty array of non-negative integers | yes | versions the peer supports |
| `peer` | object | yes | non-empty string `name` and `version` |
| `roles` | non-empty array | yes | unique values from `source`, `client`, `provider` |
| `event_types` | array | for `source` | unique `{type, schema}` declarations |
| `methods` | array | for `provider` | unique `{name}` declarations |
| `heartbeat_seconds` | number | no | requested interval in `[1, 300]`; default `10` |
| `max_in_flight` | integer | no | requested request limit in `[1, 1024]`; default `64` |

Unknown initialization parameters are invalid. `peer` contains only `name` and
`version`. An event declaration contains only non-empty string `type` and
`schema` members. A method declaration contains only a non-empty string `name`.

A method declaration names the direct JSON-RPC method that the provider serves.
It MUST NOT use any of these names or namespaces:

- `initialize`, `event`, `ping`, or `shutdown`;
- a name beginning with `events.` or `session.`;
- a name beginning with the JSON-RPC-reserved `rpc.` prefix.

The runtime accepts every requested role or rejects initialization. It does
not select a subset, and role order has no meaning. An unsupported version
returns a server error with `data.code: "unsupported_version"` and
`data.retryable: false`.

### 4.2 Response

```json
{
  "jsonrpc":"2.0",
  "id":1,
  "result":{
    "protocol_version":0,
    "runtime":{"name":"ansi","version":"0.1.0"},
    "roles":["source","provider"],
    "config":{},
    "heartbeat_seconds":10,
    "max_in_flight":64
  }
}
```

The result states the selected version, runtime identity, accepted roles,
non-secret peer configuration, heartbeat interval, and per-side unanswered
request limit. `config` is always an object. Secrets reach a managed process
through its spawn-time environment and MUST NOT appear in protocol messages.

Traffic before initialization returns `-32600` with
`data.code: "not_initialized"`. A second `initialize` request returns `-32600`
with `data.code: "already_initialized"`.

## 5. Roles and methods

| method | direction | role or authority | result boundary |
|---|---|---|---|
| `initialize` | peer to runtime | uninitialized peer | establishes the connection |
| `events.publish` | peer to runtime | `source` | durable insert or duplicate resolution |
| `events.list` | peer to runtime | `client` | one cursor-ordered page |
| `event` | runtime to peer | `client`; notification | best-effort notice after commit |
| `session.start` | peer to runtime | `client` | queues a first session message |
| `session.send` | peer to runtime | `client` | queues an existing-session message |
| `session.status` | peer to runtime | `client` | one durable session projection |
| `session.list` | peer to runtime | `client` | the durable session catalog |
| `session.cancel` | peer to runtime | `client` | durable cancellation result |
| `ping` | either direction | initialized connection | proves liveness |
| `shutdown` | supervisor to managed process | process authority | acknowledges orderly stop |
| declared method | runtime to peer | `provider` | provider result or error |

An unknown method, a fixed method used without its required role, or an
undeclared provider method returns `-32601`. Process authority for `shutdown`
comes from the process relationship, not from a self-declared role.

## 6. Events

### 6.1 `events.publish`

The parameters use journal vocabulary:

```json
{
  "type":"file.created",
  "payload":{"path":"/p/inbox/todo.txt"},
  "idempotency_key":null,
  "caused_by":null,
  "session_id":null,
  "run_id":null,
  "turn_id":null
}
```

`type` and `payload` are required. `type` must be one of the source's declared
event types. `payload` is an object whose compact UTF-8 JSON is at most 64 KiB.
The other members are optional non-empty strings or `null`. Unknown members are
invalid.

The runtime derives the durable source from the initialized peer. A peer cannot
claim another source name. A source may provide an idempotency key. Runtime
configuration may instead derive the final key. Without either, a redelivery
creates a new durable event.

The result is:

```json
{"inserted":true,"event":{"id":"evt_...","type":"file.created"}}
```

The complete `event` value has the durable event shape in §6.3. The runtime
sends this success response only after it has inserted the event durably or
resolved it as a duplicate. A source advances an upstream cursor only after
receiving the response.

### 6.2 `events.list`

The parameter object accepts these optional filter members:

- `event_type`, `event_type_prefix`, `session_id`, `run_id`, `turn_id`, and
  `caused_by`: non-empty string or `null`;
- `after_cursor`: non-negative integer;
- `limit`: non-negative integer;
- `newest_first`: Boolean.

Unknown members are invalid. The result is
`{"events":[...],"next_cursor":<integer-or-null>}`. Results are ordered by
cursor according to the filter. A page may contain fewer events than requested
so its encoded response stays within the frame limit.

### 6.3 Durable event and `event` notification

A durable event has this external shape:

```json
{
  "id":"evt_...",
  "type":"file.created",
  "source":"filesystem",
  "payload":{},
  "idempotency_key":"...",
  "caused_by":null,
  "session_id":null,
  "run_id":null,
  "turn_id":null,
  "timestamp_ms":1786400000000,
  "cursor":42
}
```

`id`, `type`, and `source` are non-empty strings. `payload` is an object.
`timestamp_ms` is a non-negative integer containing Unix epoch time in
milliseconds. `cursor` is a non-negative integer. Identity and scope
members are non-empty strings or `null`. Readers ignore unknown durable-event
members.

The runtime sends committed events to every client as this notification:

```json
{"jsonrpc":"2.0","method":"event","params":{"event":{...}}}
```

The notification is best effort and has no acknowledgment. A client uses the
cursor to ignore duplicates, detect gaps, and recover through `events.list`.
Version 0 has no subscription method.

## 7. Sessions

The client methods have these strict parameter objects:

- `session.start`: required non-empty `message`; optional `idempotency_key`,
  which is a non-empty string or `null`.
- `session.send`: required non-empty `session_id` and `message`; optional
  `idempotency_key`, which is a non-empty string or `null`.
- `session.status`: required non-empty `session_id`.
- `session.list`: empty object.
- `session.cancel`: required non-empty `run_id`; optional `session_id` and
  `reason`, each a non-empty string or `null`.

Unknown members are invalid.

`session.start` and `session.send` return `event_id`, `queue_item_id`,
`agent_id`, `session_id`, `run_id`, and `status`. Idempotency keys stay stable
across reconnect and request replay.

`session.status` returns one durable session projection. `session.list` returns
`{"sessions":[...]}` using the same projection shape. `session.cancel` returns
the durable cancellation fields `cancelled`, `changed`, `run_id`,
`queue_item_id`, `session_id`, `status`, and `terminal_status`.

## 8. Direct provider methods

The runtime invokes a provider's declared method name directly:

```json
{
  "jsonrpc":"2.0",
  "id":"runtime-7",
    "method":"slack.message.post",
    "params":{
      "input":{"channel":"general","text":"Hello"},
      "base_dir":null,
      "effect_key":"effect-123"
  }
}
```

`input` is an object. `base_dir` and `effect_key` are optional non-empty
strings; explicit `null` is equivalent to omission. A supplied effect key
remains stable across retries and process restarts. The success result is an
object. A provider failure is an error response whose `data` object contains a
stable `code` and Boolean `retryable`.

## 9. Correlation and flow control

Both sides may send requests after initialization. Responses may arrive out of
order. Each side maintains separate incoming and outgoing request tables.

Each side may have at most the negotiated `max_in_flight` unanswered outgoing
requests. A success or error response frees one slot. A duplicate outstanding
request id is an invalid request. A response for an unknown id is a local
protocol violation.

Every received request receives exactly one success or error response unless
the connection closes first. Notifications create no pending state.

## 10. Liveness and shutdown

After an idle `heartbeat_seconds` interval, a supervisor sends `ping {}` as a
request. The peer answers with `{}`. Any valid incoming message proves
liveness. Three unanswered heartbeat intervals permit the supervisor to
declare a managed process dead.

`shutdown {"reason":<string-or-null>}` is a request. The managed process stops
accepting new work, responds with `{}`, and exits. Only the process supervisor
may send it. Process respawn, backoff, and signal escalation are outside the
protocol.

## 11. Launched peers

A frontend gives the runtime an explicit launch spec for each managed peer.
The spec contains a non-empty peer id and a non-empty argument vector. How a
frontend obtains that launch spec is outside this protocol.

The runtime first invokes the argument vector with `--describe`. The peer
prints one JSON manifest to stdout and exits successfully without credentials,
network access, or project-state changes. Its manifest id must match the launch
spec id. The manifest declares event schemas, filters, provider operations,
delivery semantics, option schemas, and setting names.

For a live connection, the runtime invokes the argument vector with no added
arguments. The peer initializes with `source`, `provider`, or both roles and
uses this protocol on stdin and stdout. It writes diagnostics only to stderr.
Any non-protocol stdout data is a framing violation. The runtime owns process
supervision, restart policy, and the IPC connection.

## 12. Versioning

Version 0 has these extension rules:

- Readers ignore unknown JSON-RPC message members.
- Fixed protocol-method parameter objects are strict.
- Durable-event readers ignore unknown members.
- Unknown methods return `-32601`.
- Initialization chooses the highest version supported by both sides.
- A connection uses the selected version until it closes.

## Appendix A — source/provider session

Direction markers are informative and are not transmitted:

```text
peer -> runtime: initialize request
runtime -> peer: initialize result
peer -> runtime: events.publish request id 1
runtime -> peer: declared provider request id 1
peer -> runtime: events.publish request id 2
peer -> runtime: provider result id 1
runtime -> peer: durable success result id 2
runtime -> peer: durable success result id 1
runtime -> peer: ping request
peer -> runtime: ping result
runtime -> peer: shutdown request
peer -> runtime: shutdown result
```

The executable transcript is `spec/vectors/ipc/sessions/source-provider.jsonl`.

## Appendix: ansi extensions

This appendix is owned by ansi; §§1–12 are frozen. Beyond §6.3's `event`, the
runtime may push notifications whose method starts with `ansi.` to client
peers; their parameters are defined here, not by the frozen sections, and a
client ignores methods it does not know. `session.start` accepts two
optional members beyond §7, each a non-empty string or `null`:

- `agent`: the slug of the agent the new session runs as. Absent, the runtime
  runs its built-in `interactive` agent.
- `session_id`: the identifier the client chose for the new session, so a
  client that names sessions the same way whether or not it is attached to a
  server can keep one naming scheme. Absent, the runtime mints one.

The runtime may advertise application methods in its initialization config's
`client_methods` array. Only a peer with the client role may call those exact
names. Unadvertised methods remain unavailable, and this list cannot override
reserved protocol names, request directions, or shutdown authority. The
application validates extension parameters; the transport contains no job policy.

The runtime also accepts `ansi.*` events through `events.publish`. They are
facts, never queueable ingress (see the journal-v0 appendix).

`session.start` and `session.send` accept an optional `revision_id`, a non-empty
string or `null`. It selects an immutable revision already retained in the
shared revision archive, independently of the server's active project. Unknown
revisions or revisions without the session's agent are rejected before queueing.
Omitting it uses the server's active revision.

`ansi.runtime.serve` takes no parameters. It reloads the host's project and
activates scheduled-agent capacity in a host that was started automatically
for explicit sessions. It does not restart the host or replace revisions
pinned by existing turns.

`session.start` and `session.send` additionally accept an optional `context`
object. Dispatch persists it unchanged on the requested-message event in the
same transaction as the queue binding; retries with the same idempotency key
must retain the same context. IPC validates the object shape, while the host
validates its contents before queueing.

The ansi host accepts `{"mode":"shell","cwd":"/absolute/path"}` or
`{"mode":"standalone","cwd":"/absolute/path"}`. Shell context also accepts
`strict_filter`, a boolean defaulting to false. Mode and cwd are required;
unknown fields, unknown modes, relative paths, and `null` are rejected. Mode
selects response presentation and runtime-control policy independently of cwd; the
action tool is Bash in every mode. When
context is absent, the host uses ordinary agent behavior and the queued
revision's agent directory. It never inherits mode from earlier turns.

### `ansi.journal.read`, `ansi.project.revision`, and `ansi.project.record`

An attached frontend never opens the shared store, the revision archive, or
the workspace. It reads through these client-role methods, so a socket
forwarded from another machine is a complete connection.

`ansi.journal.read` takes `read`, one of `list_events`, `get_event`,
`list_queue_items`, `queue_item`, `list_attempts`, `list_sessions`,
`session_status`, or `trace_object`, and `params`, an object holding that
read's arguments: `filter` (an event filter object), `event_id`, `id`,
`session_id`, or `identifier`. It returns `{"result": ...}` carrying the same
JSON the runtime's own projections use. An unknown read or a malformed
parameter is an application error, never a transport violation.

`ansi.project.revision` takes `revision_id` and an optional boolean `skills`,
defaulting to true, and returns `revision`, the retained project revision,
with `skills` and `diagnostics` discovered at that revision's project root on
the host, or empty lists when `skills` is false. The active revision and every archived
revision are available; an unknown id is rejected.

`ansi.project.record` takes `revision`, a complete project revision, retains
it in the host's archive, and returns its `revision_id`, so a frontend that
compiled a revision elsewhere can pin turns to it.

### `ansi.progress` notification

While a run is active the host pushes each transient observation the runner
reports as `{"jsonrpc":"2.0","method":"ansi.progress","params":{"progress":{...}}}`.
`progress` carries `queue_item_id`, `agent_slug`, `session_id`, `run_id`, and
`observation`, the runner's tagged observation value: streamed text and
reasoning, tool call boundaries, and status lines. It reaches only
connections subscribed to the run's session, and it travels on the same
ordered stream as that session's `event` notifications: a client keeps one
buffer for both, an observation never arrives before the event that started
its run, and one `ansi.events.gap` covers both kinds. Observations lost in a
gap are gone, which is what transient means; the events are recovered from
the journal as described below.

### `ansi.events.subscribe` and `ansi.events.gap`

An ansi runtime delivers §6.3's `event` and `ansi.progress` per session
rather than to every client. A connection receives neither until it calls
`ansi.events.subscribe` with `{"session_id":"..."}`; the response repeats the
session id. From then on the connection receives the events and observations
whose `session_id` matches, and nothing from other sessions. Subscribing
again replaces the followed session.

Delivery stays best effort. When the runtime's outbound buffer overtakes a
connection, or the client's own buffer is full, the pushes that did not fit,
events and observations alike, are dropped and the client is told so
instead of left to infer it: the
runtime pushes `{"jsonrpc":"2.0","method":"ansi.events.gap","params":{"after_cursor":42,"dropped":3}}`,
where `after_cursor` is the cursor of the last event delivered in order on
that connection, or `null` when none was, and `dropped` counts the pushes
lost. A client recovers by reading the journal after the last cursor it
processed, through `events.list` or `ansi.journal.read`, and resumes with
the pushes that follow, ignoring any whose cursor it already read. The same
procedure gives a fresh subscription a consistent start: subscribe first,
then read the journal after the last known cursor, then merge by cursor.

### `ansi.jobs`

The host advertises this client-role method. `action` selects the operation;
there is no job policy in the generic IPC transport. The host rejects internal
actions beginning with `_` on this endpoint. Worker calls reach the actor
directly, rather than gaining those actions through a client-role connection.

| Action | Required parameters | Result |
|---|---|---|
| `admit` | `key`, `objective`, `cwd`; human calls also provide registered `parent`, retained `revision_id`, and `agent` | one durable job status |
| `list` | none | `jobs` and incomplete `setups` arrays |
| `show` | `id` | job status, or retained incomplete setup |
| `send` | `id`, `text`; optional retry `key` | queues a follow-up in the same job/worktree |
| `cancel` | `id` | records cancellation of the subtree |
| `ask` | active executor `lease`, `text` | one durable question |
| `questions` | `id` | retained questions and their answers/owners |
| `question_show` | `question_id`, plus executor `lease` or session `id` | question, answer, and execution readiness |
| `claim_input` | `id`, `question_id`, `pid`, `owner` | exclusive input ownership |
| `answer` | `id`, `text`; optional `question_id`, `owner` | the durable answer |
| `wait_on`, `wait_off` | active executor `lease`, child `id` | waiting state and resumption readiness |
| `history_notice` | registered human shell `id`, absolute `path` | registers its completion notice |

Admission may include explicit `stdin`, `history_notice`, and `strict_filter`.
A model call includes its executor `lease`; the host derives parent, agent,
revision, and tree policy from that lease, and rejects inactive/cancelled leases.
Its cwd defaults to the executor's cwd. The `(parent, key)` admission identity
is retry-stable; a different objective under that identity is rejected. A
partially prepared worktree is inspectable and cannot be silently retried with
the same key. Queue insertion atomically retains job lineage, the immutable
input snapshot, invocation context, selected agent locks, and pinned limits.
Direct `session.start/send` cannot submit job context or bypass this admission.

A job ID is its durable session ID, distinct from turn/run IDs, client PIDs,
and native shell job numbers. Its status is `queued`, `running`, `waiting`,
`completed`, `failed`, `cancelled`, `blocked`, or `interrupted`; incomplete setup
is `setup_failed`. Status includes lineage, workspace, questions, budget charge,
latest turn identity, answer when available, result, and a full trace reference.
`attach` and `wait` are CLI followers of durable session events, not separate
protocol actions. A new attachment replays by cursor; bounded notifications are
hints and cannot block execution behind a stopped client.

Input ownership includes a process start stamp to distinguish PID reuse. A live
owner keeps the question even while stopped; a dead owner can be replaced.
Answer retries with the same question, text, and actor retain one answer.
Model supervisors may answer direct children explicitly. A strict filter's
question blocks the turn with no successful artifact. Waiting workers yield
slots and authored locks, and must reacquire them before resuming.

SIGINT/SIGTERM or `cancel` requests cancellation; EOF, terminal loss, stopped
clients, and SIGKILL detach. Daemon recovery finishes recorded cancellation and
interrupts abandoned started work without replaying unknown effects. Exactly
one compact result joins each terminal child turn to its parent by queue ID;
inspection, waits, and attachment do not create additional joins.

### `ansi.plugin.invoke`

A plugin shim, the `ansi` binary run under a plugin's name inside a shell
the plugin service equipped, sends one request over the Unix socket named by
`ANSI_PLUGIN_SOCKET` and reads one reply. The framing is this
specification's; the session rules of §§4–10 do not apply, since one
connection carries exactly one exchange.

Request params: `token` (the lease from `ANSI_PLUGIN_TOKEN`), `plugin` (the
program name), `argv` (the arguments after it), `cwd` (where a file result
is written). Result: `exit_code`, `stdout`, `stderr`, and optionally `file`
(`path`, `bytes_base64`). A protocol-level failure is a JSON-RPC error.

Enabled built-in web access uses this same exchange: `web search 'query'`
sends `plugin: "web"` and `argv: ["search", "query"]`. The broker validates
the lease before parsing arguments or contacting the provider. Help is written
to stdout; argument errors go to stderr with a nonzero exit code.

### `ansi.plugin.lease` and `ansi.plugin.release`

The host advertises both client-role methods. A person's shell, another
process, asks for a lease over its session's plugins; the reply names the
lease and the file holding its secret, since §4.2 keeps secrets out of
messages.

`ansi.plugin.lease` params: `session` (non-empty string), `pid` (the owning
shell's process id, positive integer). Result: `lease_id` and `path`, or
both `null` when no plugin is installed. The file at `path` is readable by
its user only and holds `socket`, `token`, and `path`, the shim directory
to put on PATH. The lease grants every installed plugin for reading and
writing as `Source::Human`; its facts are journaled under `user` in the
named session. It ends on `ansi.plugin.release` with `lease_id`, or when
the owning process is no longer running.
