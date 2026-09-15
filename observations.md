# Observations on ANSI's shared filesystem

Working design notes, updated 2026-09-13. The next experiment uses **9P**, served by the
host and mounted inside a Linux execution environment. Each participant's shell
gets a separate authenticated 9P attachment in a private mount namespace;
several participants can share one Linux VM. This document translates the
semantic discussion into that filesystem and concrete interactions. The paths,
schemas, and examples specify proposed behavior, not an implemented API or a
frozen protocol. They are not commands to run against the current ANSI checkout.

These notes develop the earlier [protocol exploration](PROTOCOL.md). In
particular, they reconsider making execute-on-read RPC the default for every
interaction. The exec service slice is described in [FILESYSTEM.md](FILESYSTEM.md).
This design commits to 9P for the agent interface.
ANSI now has a 9P server (`crates/ninep`) that serves `/help`, `/self`,
`/skills`, and `/tools` into the Linux VM started by `ansi --vm`; see
`src/host/shell_backend/README.md`. Participant-specific attachments are part
of the first experiment below.

The environment must connect to existing tool and agent ecosystems. MCP servers
appear under `/tools/<server>/<tool>`; remote A2A agents appear as addressable
participants. ANSI serves those views through 9P while adapters speak each
upstream protocol. Existing servers need no 9P implementation. Mounting an
existing MCP server is a requirement of the first interoperability experiment,
followed by the same delegation and question exchange with an A2A participant.

Start with the [first agent interface](#first-agent-management-interface).
It supersedes the agent creation, submission, and turn-layout proposals in the
broader sketches below. Those sketches remain exploration of richer
collaboration and interoperability, not requirements for the first interface.

Further reading: [inspirations](#inspirations-and-why-they-fit),
[MCP and A2A](#mcp-and-a2a-in-the-shared-environment),
[semantic observations](#semantic-observations),
[filesystem](#a-candidate-filesystem), then the
[reviewer example](#example-create-a-reviewer-and-give-it-work) and the
interaction examples that follow it.

## First agent-management interface

The first version has one agent factory. Its creator chooses a name and master
prompt; there are no separate agent types or profile factories. Each agent has
one shared conversation, accessible to authorized participants.

```text
/agents/
  help
  new                  # create a named agent
  reviewer/
    config.json        # master prompt, model, environment
    status             # idle, running, waiting, etc.
    ctl                # send, interrupt, withdraw, fork
    messages           # committed conversation history
    pending            # read-only JSONL of queued messages
```

### Create an agent

Opening `new` alone allocates nothing. A complete creation record is accepted
through a private read/write handle; the reply gives the created path. The
name belongs to the creator, subject to namespace authorization and uniqueness.
A name collision fails rather than attaching to an unrelated agent.

```bash
exec 3<> /agents/new
printf '%s\n' \
  '{"name":"reviewer","instructions":"Review code for correctness."}' >&3
IFS= read -r agent <&3
exec 3>&-
# /agents/reviewer
```

Creation records specify configuration; omitted settings use documented
defaults. The exact configuration schema and recovery of a lost creation reply
still need specification. Creation leaves the agent idle, without a first
assignment. Like the tool `call` interface, this factory acts on a complete request,
not on opening the file.

### Send and inspect messages

Use `ctl` for submission as well as control; there is no separate `submit` file.

```bash
printf '%s\n' \
  '{"op":"send","id":"m-19","text":"Check cancellation handling."}' \
  > /agents/reviewer/ctl
```

A complete record's successful write acknowledges durable acceptance. The
caller supplies and retains its message ID before submission. Repeating the
same ID and payload under the same caller and target does not enqueue twice;
reusing that ID with conflicting content fails. The authenticated attachment
determines the author. A write returns acceptance, not the agent's answer.

When idle, acceptance schedules execution. When busy, the message queues for
the next turn without interrupting the current one. Turn assignment belongs
to the harness: several queued messages may contribute to one turn. We expose
no numbered turn directories initially and do not equate a message with a turn.

`messages` contains committed conversation history, including requests,
responses, questions, and model progress messages. `pending` is a finite,
read-only JSONL snapshot, one accepted but undelivered message per line:

```jsonl
{"id":"m-19","from":"parent","text":"Check cancellation handling."}
{"id":"m-20","from":"parent","text":"Include timeout handling."}
```

Newlines inside message text are JSON-escaped. Delivered or withdrawn messages
leave `pending`; their accepted content remains in conversation history and
their disposition is retained in the journal. Clients use `ctl` to withdraw
messages by ID, never rewrite the queue file. `status` reports current activity.
Execution events and turn IDs remain in the journal; no separate `events` file
is required for this first interface. Exact response correlation and waiting
behavior remain to be specified rather than inferred from turn numbering.

### Interrupt and withdraw

`ctl` also controls interruption of active execution and withdrawal of queued
messages. Queuing, interrupting execution, and withdrawing pending input are
distinct operations. The exact command records and interruption boundary still
need to follow the harness's behavior, particularly whether a running tool is
allowed to finish or is interrupted. Completed tool results must be retained;
interruption never pretends to undo completed effects. We do not introduce a
separate steering mechanism before those observable semantics are settled.

### Fork an idle conversation

Fork is a control operation on an existing agent. Initially the source must be
idle at a complete conversation checkpoint, with no unresolved tool calls.
The server checks this condition and captures the checkpoint atomically with
fork acceptance. Historical checkpoint selection is deferred.

```bash
printf '%s\n' \
  '{"op":"fork","id":"f-1","name":"reviewer-alt"}' \
  > /agents/reviewer/ctl
```

On acceptance, `/agents/reviewer-alt/` exists with the source's pinned
configuration and committed history through that checkpoint. It starts idle,
with an empty pending queue and no running execution. New messages and
execution then evolve independently. The operation ID makes retries recover
the same fork; an unrelated destination-name collision fails. Because the
caller chooses the name, this operation does not require a reply handle.

History and retained artifact references can share immutable journal/CAS data.
Forking a conversation does not copy or snapshot workspace files. This first
version borrows Acme's addressable interaction spaces without copying its
numeric window identities, editing interfaces, or event-handler ownership.

## Inspirations and why they fit

The references contribute particular mechanisms. They do not prescribe ANSI's
object model. In particular, a participant is not a window, a delegated review
is not an authentication exchange, and a durable journal is not a live event
queue. The application-specific conclusions below are our design reasoning.

| Inspiration | Mechanism worth borrowing | Why it fits ANSI | Deliberate adaptation |
| --- | --- | --- | --- |
| [Acme's window interface](https://9fans.github.io/plan9port/man/man4/acme.html) | Named objects with content, control, and interaction files | A human UI and an agent can operate on the same work | Participants, conversations, and requests have their own identities; they are not window analogues |
| [Plan 9's network `clone`](https://9p.io/magic/man2html/3/ip) | Open an allocation entry for read/write, obtain a control handle, read the allocated number | Concurrent creators get distinct identities before configuring or starting anything | Read-only inspection returns help; drafts remain addressable after close, until admission or advertised expiry |
| [Factotum](https://9fans.github.io/plan9port/man/man4/factotum.html) | Private state per open and explicitly ordered exchanges | Independent callers can assemble requests without mixing bytes or replies | Accepted work survives the exchange; not every service must expose RPC |
| [Acme's log](https://github.com/9fans/plan9port/blob/b6564bd96ca189c69e28797738dad56f91eb5967/src/cmd/acme/logf.c) | Independent observer positions and blocking reads | Parent, child, human, and REPL can follow the same work | Retain history and replay cursors; return finite long-poll batches with explicit gap handling |
| [Plan 9 namespaces](https://9p.io/magic/man2html/1/intro) | Compose service trees into a process's view | Give each participant the resources relevant to its work, including remote services | Bind identity to an authenticated attachment and isolate each participant's mounts inside a shared Linux environment |
| [Plan 9 `cpu`](https://9p.io/magic/man2html/1/cpu) | Execute elsewhere with an analogous namespace | Compute location can change while workspace and service interfaces remain familiar | Distinguish remote shell execution from independent remote jobs |
| [Venti](https://9fans.github.io/plan9port/man/man8/venti.html) | Address retained content by its hash | Handoffs and retries can refer to the same immutable evidence | CAS is a storage principle here; it does not supply ANSI's work scheduler or event semantics |

Acme explains why this can be useful beyond tool transport: its visible text
and program interface operate on the same underlying objects. That suggests
making a REPL a view of conversations and work that shell clients can also
inspect. Opening Acme's window `event` file also hands some interaction handling
to its reader. ANSI borrows the possibility of participation, while keeping
observation passive and requiring explicit authority to answer or control work.
[Acme's interface](https://9fans.github.io/plan9port/man/man4/acme.html)

Factotum contributes a narrower lesson: a file can have a small, documented
interaction protocol and private open state. It does not make arbitrary writes
into complete application messages. Its implementation bounds messages and
orders the exchange explicitly. That is why this proposal defines framing and
uses named objects for work whose lifetime exceeds an exchange.
[Factotum's RPC implementation](https://github.com/9fans/plan9port/blob/b6564bd96ca189c69e28797738dad56f91eb5967/src/cmd/auth/factotum/rpc.c)

InferNode is a useful contemporary experiment, especially its separation of a
tool's documentation and execution implementation. Its tool server also shows
why semantics matter: its shared last-result slot explicitly permits concurrent
calls to overwrite one another's result. ANSI should retain the discoverability
and modularity while giving each invocation its own identity and outcome.
[InferNode's tool implementation](https://github.com/pdfinn/infernode/blob/61520c98af7e7b4c78d71c7e26b851d55c771dd4/appl/veltro/tools9p.b#L636)

The durable journal and model scheduling are continuations of ANSI's own
architecture. They are not features supplied automatically by these Plan 9
interfaces. The useful combination is a small filesystem surface over durable
application operations, not a requirement to reproduce a historical OS.

## MCP and A2A in the shared environment

The filesystem gives existing services a common place in the agent's working
environment. Its usefulness depends on bringing existing integrations with it.
An MCP tool author should be able to keep their server; a remote agent should
be able to keep its runtime. ANSI supplies the mounted view, local work records,
and observation through the same files used for its native services.

| Interface | Role in this design | Filesystem view |
| --- | --- | --- |
| 9P | Transport between a filesystem client and ANSI's mounted service view | The participant's authorized namespace |
| MCP | Connect existing tool servers and their advertised operations | `/tools/<server>/<tool>/`, with each invocation retained under its tool directory |
| A2A | Connect independently operated agents and their task conversations | `/participants/<id>/`, with related conversations, work, and artifacts |

MCP and A2A supply complementary integration surfaces. This table proposes how
ANSI composes them; it does not claim that the filesystem replaces either
protocol. An A2A participant may itself use MCP tools without exposing its
internal tools or orchestration to ANSI. [A2A and MCP](https://a2a-protocol.org/latest/topics/a2a-and-mcp/)

Adapters are services beneath the common filesystem interface. They map upstream
discovery, calls, messages, and outcomes into runtime operations. They retain
upstream identities and capability limits rather than presenting every remote
system as if it had ANSI's full lifecycle guarantees. The examples below show
an [MCP tool mount](#example-mount-an-existing-mcp-server) and an
[A2A participant mount](#example-mount-an-a2a-agent).

## Semantic observations

### Participants, conversations, work, and artifacts

The environment has four useful concepts. They need not become four elaborate
subsystems, but their identities and lifetimes should remain distinct.

| Concept | Meaning | Lifetime |
| --- | --- | --- |
| Participant | An agent instance or a human who can be addressed | Across conversations and requests |
| Conversation | Messages exchanged among participants | Across connections and executions |
| Request | Specific work someone is being asked to do | Until resolved, with its history retained |
| Artifact | Content participants can inspect and share | According to retention policy |

A parent asks a reviewer to investigate a bug. The reviewer asks a human about
expected behavior. Another agent contributes a reproduction. These are related
interactions with identifiable authors and subjects.

"Subagent" describes how a participant was created and why it is helping.
Other participants may subsequently contact it. Cancelling the original review
must not terminate the reviewer's unrelated conversations. Being able to
contact someone must not expose all their other conversations or workspace.

An agent definition is a reusable profile. An agent instance is a participant.
Its executor process is replaceable. A request is work assigned to a participant
or service. None of those identities should be the process ID or an open fid.

### Creation prepares; starting accepts work

Opening an agent constructor for writing allocates a draft participant.
Configuration establishes its instructions and available resources. Starting a
request explicitly admits work. Listing or inspecting a namespace, including
read-only opens of constructors, does not allocate participants.

A read/write creation handle returns one stable identity, including across
partial reads. Closing it leaves the allocated object accessible through its
named path. Request drafts and agent participants with no accepted work have
an advertised idle expiry; accepted work survives creator disconnection.

Starting freezes the request's input and configuration references. Editing a
file afterward must not rewrite what the agent was originally asked to do.
Follow-ups are recorded contributions with their own identities.

Sharing a live workspace and forking a workspace snapshot are different choices.
Children receive a defined view of resources, rather than an accidental copy
of every resource or conversation visible to their creator.

### Messages communicate; interruption is explicit

A message records its author, conversation, content, recipients, and any
request or message it answers. The server establishes the author from the
caller's connection identity. A supplied `author` field cannot impersonate
another participant.

Acknowledgment means the message is recorded. It does not mean that its
recipient has seen it, agreed to help, or finished responding. Humans can be
offline for hours without making the conversation invalid.

For model-backed participants, new messages become available at safe points
between model steps. A message received during a tool call does not replace
that call's result. Explicit interruption targets identified work. Incoming
activity does not silently acquire control over another participant.

The scheduler should wake on addressed inputs and explicit subscriptions.
Merely appearing in a log, observing an event, or acknowledging delivery should
not generate another model turn. Multiple pending events may be presented
together. Unrelated conversations must not automatically merge into one context.

### Tool calls and delegated work share a lifecycle

We cannot reliably divide operations into "quick" and "long-running" before
executing them. A significant tool invocation receives a stable request identity
on admission. Its caller can wait or continue and revisit it later. Waiting is
an observation choice, not a different execution API.

Ordinary reads of existing content need not allocate request objects. Services
should expose useful domain objects: documents, searches, mail drafts, jobs.
They share admission, outcomes, recovery, and cancellation where they perform
work; they do not all have to look like `exec(arguments)`.

Factotum's private per-open conversation is useful for an exchange that benefits
from private state. Accepted ANSI work remains identifiable independently of
that handle. A private reply channel is not private ownership of the only copy
of the result, and does not imply that execution is absent from the journal.

### Files have explicit roles

| File kind | Contract |
| --- | --- |
| Content | Bytes with ordinary offsets; published artifacts are immutable |
| Current state | A consistent snapshot for an open reader |
| Command interface | Framed commands whose acknowledgment means acceptance |
| History | Retained records that can be read repeatedly |
| Long-poll | Wait for eligible activity, return a fixed finite reply, then EOF |
| Private exchange | Conversation state associated with one open handle |

Control records must survive splitting across protocol writes. Large bodies
belong in content files or a defined envelope. Closing an incomplete command
discards it; closing after acceptance leaves work running. Close should not be
the point that launches consequential work.

Normal inspection is passive. A documented factotum-style exchange may execute
on read, but reading status, messages, or an artifact must not start work.

### Detach, interrupt, cancel, and stop are different

- Closing a connection detaches the client.
- Interrupting a long-poll stops that observation.
- Cancelling a request asks its executor to stop that identified work.
- Pausing or stopping a participant controls its ability to execute work.
- Removing retained history is a separate operation.

Cancellation has an acknowledgment and an eventual outcome. Completion may
win the race. Cancellation does not undo external effects already performed.
Propagation to delegated work follows an explicitly recorded scope; it does
not terminate every participant the caller has contacted.

### Waiting releases attention

A parent waiting for a child may receive a question from that child. Waiting
must not reserve the parent until the child finishes and thereby deadlock both.
The runtime retains the dependency while allowing relevant inputs to wake the
parent. Initially it can serialize model steps for each participant, while
suspending and resuming logical work around external dependencies.

Agents should not spend model calls polling status. Reading a child's `wait`
blocks until the child settles or asks the caller a question, then returns a
finite record and EOF. The question returns control to the parent so it can
answer and wait again. This works through the same file for humans, scripts,
and model-driven shells.

The runtime retains agent dependencies using its existing wait events and
wakes the appropriate context at a safe model-loop boundary. Files expose
those dependencies for inspection; the agent need not create or arm a separate
wait object. A shell long-poll occupies that command slot until it returns,
while the scheduler remains responsible for releasing model execution slots.

### Observation is independent and recoverable

Two agents and a REPL can observe the same work. Reading an event does not
consume it for other clients. Events have stable positions; reconnecting
readers continue from a cursor without a gap between snapshot and subscription.

Intermediate output is provisional. A model message, a saved finding, and a
successful terminal outcome are separate facts. A UI can render them together
without conflating them in storage.

### Durability belongs underneath the interfaces

Before acknowledging admission, the runtime records a request and retains its
submitted content. Retrying the same admitted request identity finds the same
work. A new attempt, when permitted, belongs to that request and is visible.

CAS stores immutable content. The journal records accepted inputs, execution,
results, cancellation, and causal relationships. Files expose views of that
state. Shell, REPL, and direct service clients use the same domain operations.

This is recoverability, not a promise of exactly-once external effects. After
a crash during mail delivery, the service may need to determine whether the
mail was sent before retrying. An uncertain outcome is not safe to treat as a
definite failure and repeat automatically.

Retained conversations do not preserve arbitrary processes. If Bash dies, its
variables may be lost even while the agent's requests, messages, and artifacts
survive. A live workspace is also not automatically a CAS snapshot of every
file at the time a request started.

## A candidate filesystem

The following uses `participants` for addressable humans and agent instances,
with requests retained beneath their recipient or tool service.
`work` remains a lifecycle concept, not a root directory.

```text
/
├── help
├── self/
│   ├── participant                  # caller identity for this mounted view
│   └── created                      # caller's creation history, finite JSONL
├── profiles/                       # available agent definitions and help
├── participants/
│   ├── clone                     # writable open: allocate; read-only: help
│   └── p-42/
│       ├── info.json               # identity, kind, description
│       ├── config.json             # agent configuration, versioned
│       ├── status.json             # draft, idle, active, waiting, paused, offline
│       ├── ctl                     # pause / resume for an agent
│       ├── inbox/                  # readable index of addressed messages
│       ├── conversations/          # index of accessible conversations
│       └── requests/
│           ├── clone             # writable open: draft request; read-only: help
│           └── r-73/               # this participant’s request
├── conversations/
│   └── c-19/
│       ├── info.json               # membership and conversation identity
│       ├── transcript.md           # readable committed history
│       ├── messages/               # immutable message records
│       ├── post                    # submit framed message records
│       ├── receipts/               # this caller's submission receipts
│       ├── events                  # finite snapshot of committed events
│       └── follow/<cursor>         # long-poll: finite event batch, then EOF
├── tools/                          # native services and mounted MCP tools
│   └── docs/search/
│       ├── help
│       ├── call                    # submit request; read invocation path
│       └── r-81/                   # this tool’s invocation
├── artifacts/                      # authorized immutable content
├── workspace/                      # this execution environment's project
└── tmp/                            # scratch space with an explicit lifetime
```

Each service supplies nearby `help` files; they are omitted from most tree
entries for readability. IDs are stable and never reused. The short IDs in
examples are illustrative; production IDs need to work across hosts.

Each invocation has one canonical location beneath its service:
`/tools/docs/search/R` or `/participants/P/requests/R`. There is no global
work directory. The following is the participant-work layout; simple tools use a blocking
`result` file and `artifacts/` instead of `result/`, as specified below:

```text
<SERVICE>/<ID>/
  request.json       # identity, requester, recipient, cause
  input              # writable while draft
  attachments/       # additional draft input files
  refs.json          # artifact references
  scope.json         # delegation/cancellation scope
  conversation       # associated conversation ID
  ctl                # start / cancel
  status.json        # state and projection cursor
  progress.md        # provisional findings
  result/            # final result files
  outcome.json       # settled outcome
  wait               # terminal outcome or caller's question, then EOF
  children/          # references to related requests
  waits/             # runtime dependency projections
  events             # finite event snapshot
  follow/<cursor>    # finite long-poll batch
```

Paths are addresses within a mounted view; durable references identify objects
by service and object identity even if a service is mounted elsewhere later.
Cross-service receipts and question records include the authorized local path;
a bare request ID alone is not enough to locate another service's invocation.
Indexes such as inboxes and creation history contain references, not state copies.

The server binds each authenticated 9P attachment to its participant and
authorized view. A human shell and an agent shell may see the same conversation
while their writes have different authors. Knowledge of an ID alone does not
grant access. A participant name supplied in a path, mount option, or message
is not authentication; the trusted runtime establishes the binding.
[9P attachment and authentication](https://9p.io/magic/man2html/5/attach)

Each participant's shell receives its own attachment in a private Linux mount
namespace. The runtime keeps other participants' mounts and attachment
credentials out of that namespace. Binding the same mounted attachment into
two namespaces would still share its authority. A shared Linux UID alone is
also insufficient to distinguish application identities. Several participants
can share one VM; a separate guest per participant is not required. A human
frontend using a direct 9P client has its own authenticated attachment without
needing a shell or kernel mount.

This settles the mount-identity choice for this experiment. Namespace setup and
credential binding belong to the execution runtime; the filesystem service
checks operations against the resulting authority. The existing shared `/help`
mount in the remote prototype does not yet establish this participant boundary.

### Common shell conventions

All examples below are **proposed Bash interactions**, not implemented commands.
The direct filesystem examples use existing shell commands; `jq` constructs
message records safely. The proposed clients below shorten ordinary use.

In the earlier draft-allocation sketches below, creation occurs on a
successful `O_RDWR` or `O_WRONLY` open of the explicit
`clone` entry. `O_RDONLY` returns finite help text and allocates nothing.
`stat`, walk, and directory listing are passive too. A read/write creation
handle returns exactly one newline-terminated ID followed by EOF; partial reads
retain the remaining ID bytes, and reads after EOF stay at EOF. A write-only
open also allocates but cannot read the ID from that handle.

Use a read/write descriptor to allocate and obtain the identity:

```bash
exec 3<> /participants/clone
IFS= read -r agent <&3
exec 3>&-
```

### Submit tools through call

A tool exposes `call` as a private request/reply interface. Opening it alone
allocates nothing. Writing a complete newline-terminated JSON request allocates
and durably admits an invocation. Reading the same handle returns its full
service-local path immediately after acceptance, without waiting for execution.
A read-only open returns help without side effects.

```bash
exec 3<> /tools/docs/search/call
printf '%s\n' \
  '{"id":"search-1","input":{"query":"cancellation"}}' >&3
IFS= read -r invocation <&3
exec 3>&-
# /tools/docs/search/42

cat "$invocation/result"
```

The envelope's `id` is a caller-supplied idempotency key; `input` is the tool's
argument object. The caller durably retains the key, service path, and payload
before writing. The illustrative literal keys in these examples stand for
unique keys per logical invocation, reused on retries. Reopening `call` and
resubmitting the same key and payload under the same authenticated caller and
service returns the original invocation path; conflicting payloads fail.
A fresh key means new work. This permits recovery even when the original write
acknowledgment or path reply was lost. The invocation's server-assigned ID and
the caller's key need not match.

Each handle accepts one submission. Fragmented writes are buffered until the
terminating newline; malformed, oversized, or incomplete records admit nothing.
The reply is a fixed newline-terminated path, supports partial reads and
repeated offsets, then EOF. Submission errors are write errors, not fake paths.
Before submission a read/write handle has no receipt: reading it fails with an
explicit no-request error. Reading never starts work. A second submission on
the same handle is rejected; a retry uses a new handle with the retained key.

Closing the handle does not cancel accepted execution. Named invocation files
retain status, input, result, and cancellation control. No separate `start`
write is required for `call`, and accepted input is immutable. Domain-specific
objects such as editable mail drafts may retain their own prepare-and-send
interface; those are not the generic tool invocation contract.

### Blocking tool results and question-aware work waits

Simple tool invocations expose `result` as a read-only file. Its first read
blocks until successful completion, then fixes the retained output bytes for
that open, supports partial and repeated-offset reads, and ends at EOF. Reading
a draft fails explicitly rather than starting it or waiting indefinitely.
Failure or cancellation returns a read error; `status.json` and `outcome.json`
retain diagnostics. No provisional output is returned as a successful result.
Reopening a completed result reads the same bytes. Interrupting a reader leaves
the invocation running. Pipelines should enable `set -o pipefail` when the
caller's success depends on the result read succeeding.

Tool outputs with multiple artifacts use a primary `result` file plus an
`artifacts/` directory. For MCP the primary file retains the typed response;
for search it can be the JSON index. Service help specifies the format.

Participant work keeps the `wait` file and `result/` directory described below.
`wait` returns either a terminal outcome or an addressed question so a waiting
parent can answer its child. Tools that support interactive input (including
negotiated MCP input requests) also expose this question-aware `wait`; a blocked
`result` read returns an explicit needs-input error when a question for its
caller arrives, directing it to `wait`. It must not silently deadlock. Neither
an input question nor uncertain execution is reported as successful output.

Reopening `clone` for writing deliberately creates another object. Recovery
uses the returned named path or the caller's creation history. A failed read
may leave an allocated draft, but cannot have started model work. Read-only
tools such as `cat`, `grep -r`, `cp -r`, and `tar` allocate nothing when they
inspect a constructor; reading one only explains how to use it.

This combines Acme's factory entry with the more precise open-and-read-identity
pattern of `/net/tcp/clone`. The latter returns a handle to an allocated
connection's control file before `connect` establishes the connection. The
analogy makes sense because ANSI also needs an identity before admission.
The stable draft is ANSI's addition: closing the allocation handle is safe
because a named request, rather than the handle, retains the prepared work.
[Plan 9 network conversations](https://9p.io/magic/man2html/3/ip)

Acme's actual source allocates when walking through `new`. We deliberately
allocate only on a writable open of the documented constructor. An agent's
directory traversal or a Linux client's metadata lookup should be harmless;
the new-object behavior must not depend on whether a pathname was cached.
This is an adaptation to validate, not a claim that Linux gives us Acme's
allocation semantics automatically.
[Acme's allocation implementation](https://github.com/9fans/plan9port/blob/b6564bd96ca189c69e28797738dad56f91eb5967/src/cmd/acme/fsys.c#L468)

Control files accept complete, bounded UTF-8 lines. A command can span multiple
9P writes. The write that completes a record acknowledges only after the
runtime records its acceptance. Multiple records are separate operations, not
an atomic batch. An incomplete record is abandoned on close.

`post` accepts one JSON object per line. Newlines inside message text are JSON
escapes, so multiline messages still have unambiguous framing. Buffers are
private to each open; bytes from independent writers cannot interleave into
one record. Opening a command interface with shell `>` prepares a new command
buffer; it does not truncate service history.

Content files such as a draft's `input` and `attachments/` behave like ordinary
writable files. Attachments initially support regular files and directories.
Successful writes retain draft bytes. `start` rejects a draft with active
content writers, then atomically freezes its complete input and configuration
references. It does not wait for a future close to decide to execute. Other
participants can inspect drafts only if authorized; draft editing belongs to
the creator until explicit sharing is defined.

## Shell vocabulary: spawn, ask, call

The filesystem defines the objects and their semantics. Three small Bash
scripts in the Linux environment can make ordinary model interactions concise:

- `spawn` creates a participant from a profile and prints its participant path.
- `ask` submits work to a participant, whether an agent or a human. It infers
  the participant's `requests/` directory.
- `call` submits work to a tool service.

```bash
reviewer=$(spawn /profiles/reviewer)

call /tools/docs/search '{"query":"cancellation"}'

ask "$reviewer" 'Review cancellation handling' \
  --attach /workspace/src/pool.rs

ask "$reviewer" 'Now check the timeout path'

ask /participants/remi 'Should cancellation include timeouts?'
```

The shell `call` client writes a keyed request to the tool’s `call` file, reads
the admitted invocation path, and reads its blocking `result` by default.
The participant workflow below is an earlier sketch superseded by the first
agent interface above: in that sketch, `ask` reads the participant
request’s question-aware `wait`, then its result files on success. Interactive
tools use that same question handling. By default the clients return the result
or an addressed question together with the invocation identity. A question is explicitly non-terminal. `--no-wait`
returns the work path after admission so the caller can continue other work.
Output framing and exit codes remain to be specified; callers must be able to
distinguish success, failure, and a question without interpreting prose.

Creation and an initial assignment can also be expressed together:

```bash
reviewer=$(spawn /profiles/reviewer \
  'Review cancellation handling' \
  --attach /workspace/src/pool.rs)
```

This form returns the participant path after the initial request is admitted,
without waiting for completion. It must retain the exact initial work identity
for recovery; selecting the newest request is unsafe under concurrency. The
participant remains addressable for follow-ups and other authorized callers.
Creating it does not give the parent ownership of all its future work.

These scripts use the caller's mounted files and authority. They introduce no
separate RPC route, scheduler, or history store. Bash handles descriptors and
`jq` handles structured records; the service owns admission, execution,
durability, and question delivery. Direct file access remains available for
inspection and more involved interactions, as illustrated below.

The clients must preserve allocated identities and any message idempotency
keys before submission. Interrupting a wait leaves admitted work running;
recovery observes that work rather than allocating another request. A fresh
invocation with identical text is not automatically a retry. Stable invocation
identity is still required to deduplicate across separately issued commands.

Include these clients in the first experiment: a parent spawns a reviewer,
continues its own work, receives and answers the reviewer's question, and
collects its result. This tests the object model without requiring the model
to repeat descriptor and JSON framing steps for every interaction.

## Example: create a reviewer and give it work

The parent already has its own request, `r-parent`. It creates an agent with
a read-only view of the project and independent scratch space:

```bash
exec 3<> /participants/clone
IFS= read -r reviewer <&3
exec 3>&-

cat > /participants/$reviewer/config.json <<'JSON'
{
  "profile": "reviewer",
  "workspace": {"source": "/workspace", "view": "live", "access": "read"},
  "services": []
}
JSON

exec 3<> /participants/$reviewer/requests/clone
IFS= read -r review <&3
exec 3>&-

cat > /participants/$reviewer/requests/$review/input <<'TEXT'
Investigate the failing database tests. Do not edit project files.
Publish concrete findings with reproduction steps and file references.
TEXT

cat > /participants/$reviewer/requests/$review/scope.json <<'JSON'
{"parent":"r-parent","lifetime":"scoped"}
JSON

printf 'start\n' > /participants/$reviewer/requests/$review/ctl
cat /participants/$reviewer/requests/$review/status.json
```

Illustrative status:

```json
{"request":"r-73","state":"queued","cursor":104}
```

The recipient is fixed by allocating through its `requests/clone`. Starting
the request is the first operation that can cause model execution. It returns
after admission, not after the review finishes. The agent can already be
running other work; admission then queues this request.

The workspace source resolves in the creator's authorized view at acceptance.
The child gets a read-only projection of that live directory. A writable fork
would be a different explicit configuration; `live` does not promise a frozen
input snapshot. Service grants cannot exceed the creator's authority.

In the proposed initial policy, configuring an agent is allowed while it has
no accepted requests. Later reconfiguration requires a separately versioned
operation; rewriting `config.json` cannot change admitted work retroactively.
Profile defaults cover the model and basic runtime. Essential participant,
work, and conversation interfaces are supplied by the environment; `services`
lists additional tool grants. Agent-visible help describes these defaults.

Participant request creation also creates a conversation for that request, initially
containing its requester and recipient. This removes a separate conversation
allocation step for the common delegation case. Its identity remains separate
and the conversation can outlive the work. This association does not require
all conversations to originate in tasks. A tool request can
instead carry a reference to its originating conversation; a search need not
create another conversational thread.

```bash
thread=$(cat /participants/$reviewer/requests/$review/conversation)
cat /conversations/$thread/transcript.md
```

The accepted request input appears once as the initiating message. Merely
editing the draft beforehand did not send messages.

The content/control split takes its shape from Acme's `body` and `ctl`: text
can be inspected separately from actions on the object. For ANSI this means a
human can review or adjust a brief before admission, while `start` remains a
short, explicit operation. We do not copy Acme's append-to-body rule here;
draft `input` is ordinary replaceable content until acceptance.
[Acme content and control files](https://9fans.github.io/plan9port/man/man4/acme.html)

## Example: observe without occupying the parent

The parent can inspect published findings and continue its own work:

```bash
cat /participants/$reviewer/requests/$review/status.json
cat /participants/$reviewer/requests/$review/progress.md
ls /participants/$reviewer/requests/$review/result
```

`progress.md` is a snapshot of deliberately published findings. It is not a
dump of the model's private scratch context. Before final publication,
`result/` is empty. A successful outcome makes its declared result files
available; the service documents their names in `help`.

When the caller deliberately wants to wait:

```bash
cat /participants/$reviewer/requests/$review/wait > /tmp/review-wait.json
jq . /tmp/review-wait.json
```

Illustrative terminal reply:

```json
{
  "reason": "terminal",
  "terminal": true,
  "request": "r-73",
  "state": "succeeded",
  "result": {"summary": "/participants/p-42/requests/r-73/result/summary.md"},
  "cursor": 167
}
```

`wait` is a long-poll. Its first read atomically checks for a settled outcome or
an unresolved question from this work addressed to the caller. If neither
exists, it registers a wait for those conditions. Once eligible state exists,
it fixes one JSON reply for that open, serves it through ordinary partial
reads, then returns EOF. Later state changes cannot alter the remaining bytes.
Reading it never starts the target work.

A settled outcome takes precedence and returns `reason: "terminal"` with
`terminal: true` and the outcome fields. Reopening returns that outcome
immediately. Otherwise a question returns `reason: "question"`,
`terminal: false`, and its request ID and `question_path`. Only questions linked to the awaited
work and addressed to this authenticated caller qualify; another observer does
not acquire access to them. The [parent/child example](#example-a-waiting-parent-can-answer-its-child)
shows how to answer through the same request and conversation files.

Reading a question does not acknowledge or consume it. Reopening returns the
same unresolved question until it is answered or withdrawn. With several
pending questions, the earliest eligible one in journal order is returned.
An already-terminal target returns its outcome; any remaining incoming requests
stay visible through the caller's inbox. Ordinary progress does not wake `wait`;
use `follow/N` when observing progress is the purpose.

An operation failure is data in `outcome.json`, not a generic filesystem read
failure. Scripts must check the state when they care about success:

```bash
if jq -e '.terminal and .state == "succeeded"' /tmp/review-wait.json >/dev/null; then
  cat /participants/$reviewer/requests/$review/result/summary.md
elif jq -e '.reason == "question"' /tmp/review-wait.json >/dev/null; then
  question=$(jq -r '.question' /tmp/review-wait.json)
  question_path=$(jq -r '.question_path' /tmp/review-wait.json)
  cat $question_path/input
else
  jq '.state, .error' /tmp/review-wait.json
fi
```

An unreadable path or unavailable service is an I/O failure. A successfully
read terminal record saying `failed` is a completed observation of failed work.
`outcome.json` remains the canonical settled outcome; a non-terminal wait reply
does not create an outcome file or imply that final result files exist.

## Example: send a follow-up while a tool is running

Assume the reviewer is running tests. The parent adds information without
interrupting that command:

```bash
note_key="$review-parent-note-1"

jq -cn \
  --arg key "$note_key" \
  --arg to "$reviewer" \
  --arg work "$review" \
  --arg text 'The failure also happens on main. Focus on connection cleanup.' \
  '{key:$key,to:[$to],work:$work,text:$text}' \
  > /conversations/$thread/post

cat /conversations/$thread/receipts/$note_key
```

Illustrative receipt:

```json
{"message":"m-88","state":"recorded","cursor":128}
```

The note is delivered to that work context at a safe point. The actual test
result still answers the original tool call. The note neither alters those
arguments nor pretends to be tool output.

The `key` is chosen once and reused if delivery is uncertain. Receipts are
scoped to the authenticated caller and conversation. Reposting the same key
and payload returns the same acceptance. The same key with different content
is rejected. Starting a new message uses a new key. Before submission, the
client durably records the key, target, and payload or immutable payload
reference. Transport or executor retries reuse that record and key. A stable
logical invocation identity can supply the key when one already exists.
Generating a new key on every retry defeats deduplication, and shell variables
alone do not retain a key across executor loss. Identical message text is not
evidence of a retry: a separate intentional submission gets a separate key.

`post` requires explicit recipients. Other conversation members can observe
the message without being asked to respond. Posting to a terminal request
retains a late note but does not restart that request. Explicit new work can
refer to the completed request and continue from it.

### Publishing progress and the final answer

In the reviewer's own authenticated shell, the following publishes progress
about its assigned review. The example uses the known request and thread IDs:

```bash
reviewer=p-42
review=r-73
thread=$(cat /participants/$reviewer/requests/$review/conversation)
parent=$(jq -r '.requester' /participants/$reviewer/requests/$review/request.json)

jq -cn \
  --arg key "$review-progress-1" \
  --arg to "$parent" \
  --arg work "$review" \
  --arg text 'Reproduced the failure. Checking cancellation against pool reuse.' \
  '{key:$key,to:[$to],work:$work,kind:"progress",text:$text}' \
  > /conversations/$thread/post
```

The proposed `kind` defaults to `note`. `progress` is an observational message:
it updates the conversation and `progress.md` but does not itself request a
model response. A caller can explicitly subscribe to progress when needed.
Only an authorized contributor can publish progress for the named request.
Ordinary addressed notes remain eligible to wake the recipient at a safe point.

The trusted reviewer runner can finish through the same completion operation
used to publish its final model response. This shell example illustrates that
runner's interface; it is not an additional tool call the model must execute
inside its own still-running Bash command:

```bash
jq -cn \
  --arg key "$review-final-1" \
  --arg to "$parent" \
  --arg work "$review" \
  --arg text 'The pool reuses connections before cancellation is acknowledged. Add a state transition that waits for acknowledgment before release.' \
  '{key:$key,to:[$to],work:$work,text:$text,resolve:"succeeded"}' \
  > /conversations/$thread/post
```

For agent requests, the final answer becomes `result/summary.md`. The runtime
records the final message, immutable result reference, and outcome in one
domain transition. The normal model emits its final answer and its runner
performs this transition once the step is ready to finish. A stale
executor attempt cannot complete a request after losing its execution claim.
Work requiring other result formats declares them in its service help.

Completion through an agent runner requires the active request's execution
claim, bound by the trusted runtime. Participant identity alone is insufficient
to impersonate a current attempt. Answering an input request uses narrowly
scoped answer authority: a human can answer their assigned question, and a
model's active context can answer a question surfaced by its child `wait`.
The runtime binds that authority to the addressed question and current context;
it does not grant permission to complete arbitrary work assigned to the same
participant. Reading the wait as an observer grants no answer authority. This
lets the same domain operation support different frontends without allowing
observers to declare success.

This uses Acme's idea that a program can participate in interaction through
files. The important adaptation is separating an observer from an authorized
contributor. Opening `follow` does not seize control or assume responsibility
for responding, whereas Acme's window `event` interface intentionally changes
how user actions are handled. The recipient and completion rules here belong
to ANSI's conversation model, not to the transport.

## Example: contact an existing agent

The caller does not need to create or own the participant. Suppose an available
database specialist is registered as `p-database`:

```bash
cat /participants/p-database/info.json
exec 3<> /participants/p-database/requests/clone
IFS= read -r advice <&3
exec 3>&-

printf '%s\n' 'Explain which connection cleanup invariants this test relies on.' \
  > /participants/p-database/requests/$advice/input

printf 'start\n' > /participants/p-database/requests/$advice/ctl
```

This creates a new request and its conversation. It does not replace the
specialist's existing work or reveal unrelated conversations. The default
delegation lifetime is `independent` unless the caller explicitly chooses a
scope before admission.

## Example: mount an A2A agent

A configured A2A agent can appear as `p-remote-reviewer`. It keeps its own
runtime and execution environment. ANSI's adapter speaks A2A to that endpoint
and serves a participant view through 9P:

```text
/participants/p-remote-reviewer/
  help
  info.json                  # local identity, upstream binding and capabilities
  card.json                  # authorized Agent Card metadata
  conversations/
  requests/
    clone                  # writable open: local draft; read-only: help
    r-remote/                # local request for this remote participant
```

Registration associates the remote endpoint, its Agent Card, supported protocol
version, and authorized credentials with this participant. Discovery is not
permission to use an agent. Mounting it grants the caller access to the declared
interaction surface; it does not grant control over the remote runtime or
access to its private workspace. Incoming authors are established from the
configured peer binding, not participant names claimed in a remote payload.

The caller delegates using the existing request files. This example shares the
local reproduction file used earlier:

```bash
cat /participants/p-remote-reviewer/help
exec 3<> /participants/p-remote-reviewer/requests/clone
IFS= read -r remote_review <&3
exec 3>&-

printf '%s\n' 'Review the attached reproduction and explain the cancellation race.' \
  > /participants/p-remote-reviewer/requests/$remote_review/input
cp /tmp/reproduction.txt /participants/p-remote-reviewer/requests/$remote_review/attachments/reproduction.txt
printf 'start\n' > /participants/p-remote-reviewer/requests/$remote_review/ctl
cat /participants/p-remote-reviewer/requests/$remote_review/wait > /tmp/remote-review-wait.json
jq . /tmp/remote-review-wait.json
```

The adapter sends the brief and selected attachment bytes through A2A's message
parts, or uses an explicitly authorized resource URI when supported. A guest
pathname alone does not transfer content. The remote agent needs no knowledge
of the caller's `/workspace` or the 9P protocol.

The proposed mapping preserves the upstream identities:

| A2A object or observation | ANSI projection |
| --- | --- |
| Agent Card and endpoint | Registered participant and its advertised capabilities |
| `contextId` | Recorded association with an authorized conversation; several tasks may share it |
| Task ID | Upstream identity attached to a local `/participants/P/requests/R` record |
| Task progress and messages | Retained conversation content and local journal events |
| Input required | Waiting work plus an addressed input request; the caller's `wait` returns a question |
| Authentication required | Waiting work with a request for the authorized frontend's authentication flow |
| Completed, canceled, failed, or rejected task | `succeeded`, `cancelled`, or `failed`; rejection maps to `failed` with an explicit rejection reason and original upstream state |
| Artifact and its parts | Retained result metadata and authorized CAS content, with provenance |

These are ANSI adapter choices over A2A's existing task and message model.
Upstream IDs remain scoped to the remote service and authenticated account;
coincidentally equal IDs from two services must not merge work or conversations.
[A2A data model](https://a2a-protocol.org/latest/specification/#4-protocol-data-model)

For example, the remote reviewer may need to know the expected cancellation
behavior. Its input-required state becomes one local question linked to
`r-remote`, and the parent's shell read returns `reason: "question"`. Repeated
upstream observations reuse that pending question. The parent answers through
the question's conversation files, as in the local reviewer example. The adapter
delivers that answer using the retained upstream task and context IDs. The same
remote task continues; a follow-up must not accidentally initiate another task.
Authentication requests go through the authorized frontend without putting
credentials in the agent's conversation or filesystem view.

A2A also permits immediate messages without task creation. Retain those messages
without inventing a remote task ID. A terminal local exchange or a request for
clarification must follow the declared peer contract; an arbitrary message is
not proof that delegated work completed. Further work after a terminal task
gets a new request and task, retaining any relevant conversation association.
[A2A task lifecycle](https://a2a-protocol.org/latest/topics/life-of-a-task/)

ANSI journals updates it actually receives and serves them through its finite
`follow/N` batches. Remote polling or streaming remains inside the adapter.
After an upstream disconnection, recover current task state and record any
unrecoverable observation gap. A2A does not guarantee replay of every transient
message, so the local journal cannot promise remote history it never observed.
[A2A messages and artifacts](https://a2a-protocol.org/latest/specification/#37-messages-and-artifacts)

Retain outbound message IDs across retries, but rely on deduplication only when
the peer provides it: A2A permits message deduplication without requiring it.
An uncertain submission may therefore require reconciliation. Cancellation
addresses the recorded remote task and observes its reported outcome. It does
not shut down the remote participant or claim to undo completed effects.
[A2A operation semantics](https://a2a-protocol.org/latest/specification/#33-operation-semantics)

## Example: ask a human

A human participant has the same request and conversation interfaces. Creating
an agent does not manufacture human identities; a frontend or administrator
registers the human participant and connects their UI.

```bash
exec 3<> /participants/p-remi/requests/clone
IFS= read -r question <&3
question_path=/participants/p-remi/requests/$question
exec 3>&-

cat > $question_path/input <<'TEXT'
Should a cancelled query return its connection to the pool immediately,
or only after the database confirms cancellation?
TEXT

printf 'start\n' > $question_path/ctl
question_thread=$(cat $question_path/conversation)
cat $question_path/status.json
```

The request is queued or waiting for the human. Admission is not consent to
perform it, and absence does not become failure unless an explicit deadline
policy applies. The requester can do other work meanwhile.

The human's REPL or shell reads the same conversation. In a separate shell
authenticated as `p-remi`, with the discovered question and thread IDs:

```bash
question=r-question
question_thread=c-question
requester=$(jq -r '.requester' $question_path/request.json)

cat /conversations/$question_thread/transcript.md

jq -cn \
  --arg key "$question-answer-1" \
  --arg to "$requester" \
  --arg work "$question" \
  --arg text 'Only after cancellation is confirmed. Please cover the race in a test.' \
  '{key:$key,to:[$to],work:$work,text:$text,resolve:"succeeded"}' \
  > /conversations/$question_thread/post
```

The proposed `resolve` field distinguishes an answer that settles the question
from an ordinary comment. Only a participant with completion authority for the
request can resolve it. The backend atomically records the final message and
the request outcome; other writers cannot complete work on the human's behalf.
Model executors use the same domain transition when publishing a final answer.

This field is a candidate vocabulary, not a requirement to use JSON forever.
The semantic requirement is that posting a comment and declaring completion
are distinguishable, and a terminal outcome cannot refer to an unpublished
answer. Human comments can omit `resolve` and leave the question open.

## Example: share work with another participant

A request can carry references to previously published artifacts:

```bash
exec 3<> /participants/p-implementer/requests/clone
IFS= read -r implementation <&3
exec 3>&-

printf '%s\n' 'Implement the fix described in the review, then run focused tests.' \
  > /participants/p-implementer/requests/$implementation/input

jq -n --arg path "/participants/$reviewer/requests/$review/result/summary.md" \
  '[{name:"review",path:$path}]' \
  > /participants/p-implementer/requests/$implementation/refs.json

printf 'start\n' > /participants/p-implementer/requests/$implementation/ctl
```

At admission, references resolve to immutable authorized content. The receiver
gets that content reference, not automatically the source participant's entire
workspace or history. Published result paths are stable aliases to CAS objects.
Authorization must permit granting the recipient access to the referenced
content; an arbitrary guessed hash is not a capability.

For an input file that exists only inside the guest, transfer its bytes into
the new request before starting it. For example, this is an alternative
request using a local reproduction file:

```bash
exec 3<> /participants/p-implementer/requests/clone
IFS= read -r with_repro <&3
exec 3>&-
printf '%s\n' 'Investigate the attached reproduction.' > /participants/p-implementer/requests/$with_repro/input
cp /tmp/reproduction.txt /participants/p-implementer/requests/$with_repro/attachments/reproduction.txt
printf 'start\n' > /participants/p-implementer/requests/$with_repro/ctl
```

Admission freezes the attachment alongside the main input. The recipient can
read `/participants/p-implementer/requests/ID/attachments/reproduction.txt` without seeing the sender's
private `/tmp`. Supplying the string `/tmp/reproduction.txt` as a reference
would not transfer the file or make it exist on the host or a remote executor.

The CAS rationale resembles Venti's content-addressed archival storage: an
immutable identity can denote the same bytes independently of a mutable name.
For ANSI, the practical benefit is that a handoff refers to the exact review
or reproduction the sender used. We are borrowing that storage property, not
choosing Venti's implementation or hash algorithm. A journal separately records
who submitted or published that content and for which work.
[Venti's storage model](https://9fans.github.io/plan9port/man/man8/venti.html)

Adding a third participant to a conversation is an explicit membership change.
The proposed initial version can grant the whole conversation or deny the
operation; it should not silently claim selective-history sharing. A separate
conversation with selected artifact references is often clearer. Membership
editing syntax is deliberately left open here.

## Example: a web search is work with inspectable results

A service supplies a factory that selects a documented operation:

```bash
cat /tools/web/search/help
exec 3<> /tools/web/search/call
jq -cn --arg query 'database cancellation connection pool race' \
  '{id:"web-search-1",input:{query:$query,limit:5}}' >&3
IFS= read -r search <&3
exec 3>&-

set -o pipefail
cat "$search/result" | jq '.items[] | {title,url}'
ls $search/artifacts/documents
```

A complete request written to `call` admits an invocation of `web.search`.
The selected service fixes that operation; input cannot redirect it elsewhere.
The invocation shares admission, outcome, and recovery semantics with
delegation. Its blocking `result` returns the search index; it does not require
a separate wait for this non-interactive operation.

The index is a search result; it does not claim that all linked pages were
fetched. `artifacts/documents/` contains only content actually retrieved by this
operation, with provenance recorded by the service. Fetching another URL is
another documented operation, rather than a surprising effect of reading a
saved result file.

The request and its result collection remain inspectable after the invoking
shell disconnects. The filesystem exposes the service's operation, accepted
input, and retained evidence directly.

Some services may expose a private exchange instead. Such an exchange needs
documented request boundaries, reply framing, limits, and a recoverable receipt
for accepted work. This draft does not pretend that arbitrary `echo`/`cat`
commands are a complete implementation of factotum's protocol.

## Example: mount an existing MCP server

Suppose a configured MCP server named `docs` advertises a `search` tool that
accepts a `query` argument. The adapter discovers its tools with `tools/list`
and invokes the selected tool with `tools/call`. Descriptions and JSON Schemas
come from the server. These are existing MCP operations; the directory layout
and local work lifecycle below are ANSI's proposed projection.
[MCP tools](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)

```text
/tools/docs/
  help
  info.json                  # server alias, adapter, protocol and capabilities
  search/
    help                     # tool description and file interaction contract
    definition.json          # original tool name, schemas and annotations
    input.schema.json
    output.schema.json       # present when declared by the tool
    call                   # complete request: admit; read: invocation path
```

The server alias distinguishes tools with identical names on different servers.
Names use a stable, collision-free path encoding, including escaping reserved
directory names. `definition.json` retains the original upstream name. The
adapter follows discovery pagination and refreshes changed catalogues. Admission
records the chosen server, original tool name, schema revision, and protocol
version; a later catalogue change cannot silently retarget accepted work.

```bash
cat /tools/docs/search/help
cat /tools/docs/search/input.schema.json
exec 3<> /tools/docs/search/call
printf '%s\n' '{"id":"docs-search-1","input":{"query":"connection cancellation semantics"}}' >&3
IFS= read -r lookup <&3
exec 3>&-

set -o pipefail
cat "$lookup/result" | jq .
```

The complete JSON submission durably admits a local request before the adapter
dispatches the MCP call. The endpoint fixes the chosen tool; the envelope’s
`input` contains its arguments, not a second tool name or arbitrary server
address. The adapter retains those arguments in the invocation’s `input` file. The caller's
grant permits specific operations on that configured server. Credentials stay
with the host adapter, scoped to the caller's authorized connection. A server's
read-only annotation is descriptive metadata, not an authorization grant.

The adapter retains typed content, `structuredContent`, and `isError`, with
binary content also available as immutable files and MIME metadata. It preserves
tool-error replies as diagnostics when the local work fails. Resource links
remain links until explicitly fetched; a returned URI is not evidence that its
bytes are present in the CAS. Frontend-only metadata and credentials must not
be exposed through the agent's result view.

MCP resources are a distinct read surface: authorized `resources/list` and
`resources/read` access can appear as content under a server's resource view.
Their URIs and MIME types remain recorded. Resource templates require parameter
binding, so listing a template must not fetch every possible instance. This
extends the mount without representing every resource read as a tool call.
[MCP resources](https://modelcontextprotocol.io/specification/2025-06-18/server/resources)

The adapter contract covers host-managed stdio servers and Streamable HTTP.
ANSI already has an [MCP client](src/host/mcp.rs) using `rmcp` over Streamable
HTTP, currently initiating protocol version `2025-06-18`. Reuse its connection
and authentication machinery and add the stdio transport beneath the same
service interface. Its current catalogue and result conversion discard some
upstream metadata and content; the mounted adapter must retain the required
fields before exposing them. This is an extension of existing integration work,
not an implemented filesystem mount today.

### Preserve the upstream contract

The first MCP slice covers tool discovery, schema validation, ordinary calls,
typed results, and tool errors. Advertise only protocol revisions and optional
features the adapter implements. MCP prompts, sampling, elicitation, and task
extensions need their own declared mappings; a tool mount alone does not imply
support for all of MCP.

MCP's Tasks extension provides remote handles, status retrieval, and requests
for further input. When supported on both sides, retain that task handle and
translate its input requests into addressed questions that can wake the
caller's `wait`. Use the lifecycle of the negotiated revision; the current
Tasks extension and earlier task specifications must not be mixed. Unsupported
features are reported explicitly instead of leaving a caller waiting forever.
[MCP Tasks](https://modelcontextprotocol.io/extensions/tasks/overview)

For an ordinary MCP call, ANSI's journal preserves local admission and any
received result. It cannot make the upstream operation recoverable or
idempotent. Repeating `start` recovers the local request; a connection failure
after dispatch may leave remote execution uncertain. Without a documented
upstream recovery or deduplication mechanism, retain that uncertainty as
`needs-reconciliation` rather than sending the call again automatically.

Similarly, sending an upstream cancellation request does not prove that an
external effect stopped or was undone. Retain cancellation intent and the
available remote evidence; settle the local outcome only according to the
supported upstream contract. Closing the filesystem reader only detaches that
observer. [MCP cancellation](https://modelcontextprotocol.io/specification/2025-06-18/basic/utilities/cancellation)

## Example: a mail service exposes drafts and delivery

Mail has a useful domain object before any side effect: a draft. It can expose
ordinary content files and a narrow control operation:

```text
/tools/mail/outbox/
  clone               # writable open: draft; read-only: help
  d-12/
    to
    subject
    body
    ctl                 # send
    delivery            # admitted delivery path, once one exists
```

Illustrative usage only; no mail is sent by this document:

```bash
exec 3<> /tools/mail/outbox/clone
IFS= read -r draft <&3
exec 3>&-

printf '%s\n' 'alice@example.test' > /tools/mail/outbox/$draft/to
printf '%s\n' 'Review findings' > /tools/mail/outbox/$draft/subject
cat /participants/$reviewer/requests/$review/result/summary.md > /tools/mail/outbox/$draft/body

cat /tools/mail/outbox/$draft/body
printf 'send\n' > /tools/mail/outbox/$draft/ctl

delivery=$(cat /tools/mail/outbox/$draft/delivery)
cat $delivery/wait
```

`send` freezes the draft and atomically admits one delivery request beneath
`/tools/mail/deliveries/ID`. The draft’s `delivery` file returns that path. Retrying
`send` for that frozen draft addresses the same delivery. Editing a sent draft
or sending it again as new work requires an explicit new draft or revision.

The delivery outcome distinguishes success, failure, cancellation, and a state
requiring reconciliation. An uncertain provider response is not evidence that
delivery did not happen. A client reconnects to the same delivery request.

Sending requires the service's send capability. A read-only mail capability
can still need writable query interfaces for searches; filesystem write access
to a query does not mean permission to modify the mailbox.

## Example: two concurrent requests use the same service

Two accepted submissions with distinct keys create distinct invocations,
whether they come from one caller or separate callers. Opening alone does nothing. Inputs and results are never kept in a service-wide
"last result" slot:

```bash
exec 3<> /tools/web/search/call
printf '%s\n' '{"id":"search-left-1","input":{"query":"query cancellation","limit":3}}' >&3
IFS= read -r left <&3
exec 3>&-
exec 3<> /tools/web/search/call
printf '%s\n' '{"id":"search-right-1","input":{"query":"connection pool ownership","limit":3}}' >&3
IFS= read -r right <&3
exec 3>&-

cat $left/result > /tmp/left-result.json & left_reader=$!
cat $right/result > /tmp/right-result.json & right_reader=$!
wait "$left_reader"; left_status=$?
wait "$right_reader"; right_status=$?

if [ "$left_status" -eq 0 ] && [ "$right_status" -eq 0 ]; then
  jq . /tmp/left-result.json /tmp/right-result.json
else
  cat $left/status.json $right/status.json
fi
```

The finite background readers write to separate files and are reaped. Shell
`wait` here joins those readers; each successful read means that its tool
completed successfully. Keep their exit statuses and outputs separate so a
failure cannot be hidden by the other invocation succeeding. For participant
work or interactive tools, use question-aware `wait` records instead.

Completion order does not affect attribution. Requests to one model participant
can initially execute serially; service requests or separate participants may
execute concurrently. That is executor policy, not shared result ownership.

## Example: follow activity and reconnect without gaps

`events` is a finite snapshot. `follow/N` is a long-poll for events after cursor
N. Its first read returns available events immediately, or blocks until at
least one exists. At that point it fixes a finite batch and its end cursor,
serves the complete batch through ordinary partial reads, then returns EOF.
Events committed while the batch is being read belong to a subsequent open.
An active producer cannot keep extending this reply indefinitely.

A batch contains the available events up to the service's advertised record
and byte limits. An oversized backlog is returned in consecutive batches;
clients reopen from the last processed event's cursor. Cursor values are
positions in that service's journal, not offsets into text. Record limits must
allow at least one complete event, with large content represented by references.

```bash
cat /participants/$reviewer/requests/$review/status.json > /tmp/review-state.json
cursor=$(jq -r '.cursor' /tmp/review-state.json)
cat /participants/$reviewer/requests/$review/follow/$cursor > /tmp/review-events.jsonl
jq . /tmp/review-events.jsonl
```

The status projection and cursor describe the same committed point. Events
committed between the snapshot read and opening `follow` are replayed, so there
is no subscription gap. Starting from `0` requests the first retained batch
from the beginning; it reports a gap if earlier history has expired:

```bash
cat /conversations/$thread/follow/0
```

To keep observing, reopen after processing each batch:

```bash
cursor=$(jq -r '.cursor' /tmp/review-state.json)
while :; do
  cat /participants/$reviewer/requests/$review/follow/$cursor > /tmp/review-events.jsonl || break
  [ -s /tmp/review-events.jsonl ] || break

  # Displaying the batch is the processing step for this observer.
  jq . /tmp/review-events.jsonl || break
  cursor=$(jq -sr 'last.seq' /tmp/review-events.jsonl) || break
done
```

Each open has an independent fixed reply and retains unread bytes when a
record is split over multiple reads. A read count of one byte must not discard
the rest of an event. Re-reading an offset in the same reply returns the same
bytes; reads at its end return EOF. Following does not remove records from
history or anyone's inbox. Interrupting this loop stops observation.

The inspiration here is specifically Acme's global log, whose implementation
tracks a position for each open reader. It makes sense because a parent and a
human observer should both see the child's completion. ANSI keeps independent
observation and adds retained replay positions, while each long-poll has a
finite reply. Acme's in-memory queue alone does not provide replay after a
long disconnection.
[Acme's log implementation](https://github.com/9fans/plan9port/blob/b6564bd96ca189c69e28797738dad56f91eb5967/src/cmd/acme/logf.c)

A work event log closes after its terminal event. A conversation's log closes
when the conversation is explicitly closed. Following from before that point
still returns retained events in finite batches. Once the caller's cursor has
reached the end of a closed log, a new long-poll returns empty EOF immediately.
Empty EOF is reserved for that closed-and-caught-up condition; an open log with
no new events keeps the read pending. A disconnected or failed service returns
an I/O error rather than pretending the log closed. Late messages after work
settles belong to its still-open conversation. Reconciliation-required work is
not terminal.

Clients durably retain the last fully processed event cursor. The shell loop's
variable illustrates advancing after processing; production observers retain
that checkpoint across process loss. Reconnecting from that cursor can safely
repeat delivery if the client crashed before checkpointing; event IDs permit
deduplication. Observation is not a promise of exactly-once
consumer processing. An expired cursor returns an explicit gap error and a
recovery position rather than silently skipping retained history.

The exact wire record can be simple JSONL, for example:

```jsonl
{"seq":129,"type":"message.recorded","subject":"r-73","message":"m-88"}
{"seq":142,"type":"work.waiting","subject":"r-73","dependency":"r-question"}
{"seq":167,"type":"work.succeeded","subject":"r-73","outcome":"/participants/p-42/requests/r-73/outcome.json"}
```

These are representative records, not the full schema. No total order is
promised across independent remote journals. Cross-service relationships carry
stable references and causal links. Each journal cursor identifies its origin.

Finite replies let ordinary `cat` finish even when a kernel client tries to
fill its read buffer: the fixed batch ends with EOF. The Linux 9P client
documents that buffer-filling behavior for blocking reads. Active files use
uncached mounts, and the first experiment must test the actual kernel client.
[Linux 9P read behavior](https://docs.kernel.org/filesystems/9p.html)

The contracts for finite batches, replay, and independent observers are
transport-independent. This does not promise identical behavior on every
client: an adapter would still need stable batch identity and correct handling
of cached or retried reads without per-open protocol state. The first
experiment validates 9P. It needs no indefinite event-stream file.

## Example: a waiting parent can answer its child

The parent is executing `r-parent` and has started review `r-73`. In its shell:

```bash
reviewer=p-42
review=r-73
cat /participants/$reviewer/requests/$review/wait > /tmp/review-wait.json
```

While that read is pending, the reviewer needs a decision. A question is itself
a request for input addressed to the parent. In the reviewer's shell, whose
active work is `r-73`:

```bash
parent=$(jq -r '.requester' /participants/p-42/requests/r-73/request.json)
exec 3<> /participants/$parent/requests/clone
IFS= read -r question <&3
question_path=/participants/$parent/requests/$question
exec 3>&-

printf '%s\n' 'Should cancellation wait for database acknowledgment?' \
  > $question_path/input
printf '%s\n' '{"parent":"r-73","lifetime":"scoped"}' \
  > $question_path/scope.json
printf 'start\n' > $question_path/ctl
cat $question_path/wait
```

Admission records the review as the cause using the reviewer's active execution
context. The immutable requester, recipient, and causal links identify this as
an input request from the awaited work to its waiting caller. The explicit
scope also lets cancellation of the review withdraw this dependent question.
The same rule can cover a question from a declared descendant of the awaited
work, when the caller is authorized to see that relationship.

The runtime surfaces that input to the waiting parent context. It must not
queue it behind the review whose completion depends on the answer. The parent's
read returns this fixed record and then EOF, so its Bash command can finish:

```json
{
  "reason": "question",
  "terminal": false,
  "request": "r-73",
  "state": "waiting",
  "question": "r-question",
  "question_path": "/participants/p-main/requests/r-question",
  "cursor": 142
}
```

The parent inspects and answers that request through its conversation:

```bash
question=$(jq -r '.question' /tmp/review-wait.json)
question_path=$(jq -r '.question_path' /tmp/review-wait.json)
cat $question_path/input
question_thread=$(cat $question_path/conversation)
requester=$(jq -r '.requester' $question_path/request.json)

jq -cn \
  --arg key "$question-answer-1" \
  --arg to "$requester" \
  --arg work "$question" \
  --arg text 'Yes. Wait for acknowledgment before reusing the connection.' \
  '{key:$key,to:[$to],work:$work,text:$text,resolve:"succeeded"}' \
  > /conversations/$question_thread/post

cat /participants/$reviewer/requests/$review/wait > /tmp/review-wait.json
jq . /tmp/review-wait.json
```

Answering atomically settles the question and makes its answer available to
the reviewer. The parent's original review dependency remains unresolved;
answering did not complete or cancel the review. Reopening `wait` blocks for
the next eligible question or the review's terminal outcome. The same handling
repeats if more questions arrive. Reading a question does not remove it from
another authorized observer's view. If another authorized answer wins a race,
the parent observes the settled question instead of overwriting that answer.

The runtime already journals durable wait creation, matching, cancellation,
and timeout events through its [wait admission](crates/dispatch/src/sqlite/attempts.rs)
and [event projections](crates/dispatch/src/sqlite/resources.rs). Reuse that
machinery for agent dependencies and expose read-only projections when useful:

```text
/participants/p-main/requests/r-parent/waits/
  w-5/
    spec.json           # target work and eligible addressed inputs
    status.json         # runtime-owned dependency state
```

There is no public allocation or `arm` step for the ordinary shell wait. A
human observer needs no model-scheduling dependency. For an agent, the runtime
registers the dependency in its current execution context and releases model
capacity at a valid agent-loop boundary. Returning the finite question record
completes the actual shell read; it does not replace a still-running tool call
with an unrelated message. Any broader wait predicates remain future work.

Checking pending state and installing the wait must be atomic. Questions that
arrive before the read, between check and registration, or while blocked must
all wake the parent. Interrupting an observer cancels its pending read and
releases its registration; it neither answers the question nor cancels the
child. A reconnect checks current state again, so it cannot lose an unresolved
question merely because a previous reader received it.

## Example: cancellation targets work, not participants

In a human shell following progress, Ctrl-C stops the reader. It sends no
domain cancellation command. The agent can keep running.

To cancel this review explicitly:

```bash
printf 'cancel\n' > /participants/$reviewer/requests/$review/ctl
cat /participants/$reviewer/requests/$review/status.json
cat /participants/$reviewer/requests/$review/wait
```

The first acknowledgment means cancellation is recorded. `wait` keeps its
usual contract while cancellation is pending: it can return a question before
the outcome settles, and only `terminal: true` establishes completion. Scoped
input requests are withdrawn as cancellation propagates. If success already
won the race, the existing success remains the outcome. Cancelling settled
work is an idempotent observation of that state, not cancellation of the
recipient's next request.

The proposed request state machine is:

```text
draft -> queued -> running <-> waiting -> succeeded | failed | cancelled
                     |
                     +-> needs-reconciliation -> running or a settled outcome
```

`cancel_requested` is recorded independently of execution state. Work does not
become `cancelled` until the executor has established that outcome. A queued
request can settle cancellation without starting an executor. A draft can be
abandoned without execution. Completed outcomes are immutable.

The diagram sketches execution, not a requirement to invent a model step for
every answer. An authorized human response can directly settle a queued or
waiting question. No fictitious tool execution is recorded for that transition.

In this draft, a child request's `scope.json` explicitly chooses `scoped` or
`independent`. `scoped` means a cancellation request on the recorded parent
propagates to this work, recursively through declared scopes. `independent`
retains the causal link but receives no such propagation. Scope adoption must
be authorized and atomically checked when the child is admitted; a child cannot
join an already cancelling scope and escape cancellation through a race.

Neither mode gives the parent ownership of the receiving participant. Ordinary
end-of-turn, parent disconnection, and closing a creation handle are not
cancellation. Normal completion alone does not cancel unfinished child work;
the scope described here governs explicit cancellation, not automatic teardown.

Pausing an agent is a separate administrative action:

```bash
printf 'pause\n' > /participants/$reviewer/ctl
cat /participants/$reviewer/status.json
printf 'resume\n' > /participants/$reviewer/ctl
```

Pause prevents new model steps at a safe boundary. It does not claim to kill
already running tools or cancel queued requests. Humans have delivery/presence
state; pausing a model executor is not an operation on a human. Destructive
deletion and archival are intentionally not given shell commands in this draft.

## Example: recover after a lost reply or a restart

Suppose the write of `start` loses its acknowledgment after admission. The
caller recorded the request ID from draft creation before submitting `start`:

```bash
cat /participants/$reviewer/requests/$review/status.json
printf 'start\n' > /participants/$reviewer/requests/$review/ctl
cat /participants/$reviewer/requests/$review/wait
```

Repeating `start` on the same request is idempotent. The admitted input is
frozen, and the operation cannot start a second review. If the original draft
was never admitted, this starts it once. A changed investigation needs a new
request with a relationship to the old one, not an overwrite of old input.
The request ID is the admission idempotency identity. Message submissions use
their separately retained keys. In both cases, a retry recovers the same
logical operation; allocating another request or minting another message key
creates another operation. Matching text alone cannot distinguish an intended
repeat from recovery after an uncertain reply.

After losing all local shell variables, the caller can discover its records:

```bash
me=$(cat /self/participant)
ls /participants/$me/conversations
jq -c 'select(.kind == "request") | {id,path,recipient,created_at}' /self/created

# After identifying the intended review in that history:
reviewer=p-42
review=r-73
cat /participants/$reviewer/requests/$review/request.json
cat /participants/$reviewer/requests/$review/status.json
```

Actual recovery must use recorded IDs, not assume "the newest item" is the
right request when several clients are active. `/self/created` is a snapshot
of that caller's creation history, including draft objects whose allocation
replies were lost. It records kind, ID, path, recipient when applicable, and
creation time. It does not reconstruct input bytes the caller never submitted
or identify which of several unknown allocations a lost reply belonged to.
If a draft cannot be identified unambiguously, leave it to expire; submitting
work first requires retaining its ID.

Request drafts, service drafts, and locally allocated agent participants with
no accepted work have an advertised idle expiry. Their metadata and creation history expose
`expires_at`. Accepted draft edits renew the idle deadline; reads do not.
This includes configured participants that were never given work, so an
abandoned constructor cannot leave an idle participant forever. Human
registrations, configured remote-agent bindings, and participants with accepted
work are outside this draft rule.

Expiry and admission are serialized. Either admission preserves the participant
and accepted request, or expiry wins and a later `start` fails explicitly.
Expiry records a tombstone in creation history, never reuses an ID, and never
silently removes accepted work or its outcomes. General retention and archival
of established participants remain separate policy.

Resuming a model uses a retained checkpoint plus new messages, request outcomes,
and artifact references. It does not replay side-effecting commands from an
old transcript. If the executor's Bash session was lost, the resumed context
is told that directory and environment state must be re-established.

## Example: remote resources and compute

A remote service can expose the same objects under a different mount prefix:

```text
/compute/gpu/
  help
  jobs/clone
  jobs/j-8/
    input
    refs.json
    ctl
    status.json
    wait
    result/
```

The remote executor accepts a specific command and authorized input snapshot;
its job retains status and output across client disconnection. Mounting its
files alone does not make the current shell execute remotely. A future
`cpu`-style executor attachment would move shell execution while attaching the
session's resources there. That is independent of exposing a remote job API.

This follows Plan 9's `cpu`: its remote shell receives an analogous namespace,
with adjustments such as architecture-specific binaries. For ANSI, it separates
"where do processes run?" from "which resources can this work use?" A remote
job stays useful for independent batch work; a remote shell attachment is the
more direct model for moving an agent's whole command execution environment.
[Plan 9 cpu](https://9p.io/magic/man2html/1/cpu)

For either approach, local paths must resolve through the mounted namespace or
be explicitly transferred. A CAS hash identifies content; it does not imply
that the remote machine possesses it or may retrieve it. Remote admission and
recovery use the remote request identity, even if a local view indexes it.

## Example: the REPL and a shell see the same conversation

A REPL and a human shell can hold separate authenticated attachments for the
same human participant. The shell's private namespace exposes that participant's
authorized view. It can inspect the same conversation displayed in the REPL:

```bash
cat /conversations/c-19/transcript.md
cat /conversations/c-19/follow/0
```

The REPL renders messages, outcomes, and event batches and submits actions to
the same objects. It can use a userspace 9P client on macOS without a host
filesystem mount. The shell uses the Linux mount. Both act as the human's
identity; attaching to a session does not impersonate its model participant.

This is the Acme-inspired interaction worth testing: a program and a person
can work through the same underlying objects using different presentations.
It does not require reproducing Acme's editor layout or mouse vocabulary.
Interactive shell attachment, terminal handling, and frontend authentication
still require implementation; the prototype's JSONL command executor alone
does not already provide an interactive terminal frontend.

## What belongs in the implementation

The common runtime owns request admission, stable identities, input snapshots,
execution ownership, outcomes, scoped cancellation, waits, and journal events.
Domain services validate their inputs and define useful content and operations.
The 9P adapter implements navigation, per-open state, framing, finite replies,
and views. The execution runtime establishes authenticated attachments and
private mount namespaces, including the active work context used for authority.
Frontends render or manipulate the same domain objects.

MCP and A2A adapters own upstream discovery, connection management, protocol
versions, and the mapping of remote IDs and capabilities. They invoke the
common runtime's admission, observation, answer, and cancellation operations.
The 9P adapter does not depend on MCP or A2A wire types, and upstream SDKs stay
behind their service boundaries. Retaining an upstream reply or artifact uses
the existing journal and CAS rather than an adapter-specific history store.

There should be no second scheduler inside the 9P adapter and no separate REPL
definition of what "cancel" means. A mail service should implement mail
behavior, without implementing another durability system. Conversely, serving
a read-only document collection should not require implementing the full
request lifecycle when it does not execute work.

Linux service mounts should disable data caching/writeback for active files.
Immutable CAS content can be served through a separately appropriate caching
policy. Arbitrary file operations are not automatically meaningful: unsupported
rename, truncate, seek, mmap, or remove operations must have defined failures.
In particular, redirection to a command file must not erase shared state, and
copying or scanning a tree must not allocate through incidental read-only opens.
The adapter must retain incomplete command bytes and unread reply bytes per
open. Cancelling a pending protocol read releases that observer; it does not
perform domain cancellation of accepted work.

## First experiment and unresolved choices

Bring the prototype's host 9P transport into ANSI and mount the service view
inside the Linux environment. Establish a separate authenticated attachment
and private namespace for each executing participant before testing writes.

Implement a small vertical slice: create an agent through a writable
constructor, admit a request, post a follow-up, publish a result, and observe it
from another client through finite event batches. Include a human question and
a parent whose shell wait returns on the child's question, then accepts an
answer and waits again. Admission, answer handling, and waits reuse the current
runtime journal and scheduling operations.

The interoperability slice must mount an existing MCP server unchanged and
exercise discovery and a tool invocation through `/tools/<server>/<tool>`.
Cover both host-managed stdio and Streamable HTTP with protocol fixtures,
reusing the existing HTTP client. Then run the delegation, input request, and
answer exchange against an independently implemented A2A agent mounted as a
participant. An ANSI-only service demonstration does not establish ecosystem
compatibility.

Exercise these contracts through the actual Linux 9P mount as well as the
service layer. Tests 7–9 describe transport-independent reply and event
properties; the mounted tests validate that the chosen client preserves them.

1. Two writable creation opens produce different IDs. Partial reads of one
   read/write open retain the same ID and reach EOF; write-only opens also
   allocate, while read-only opens return help.
2. Listing, `stat`, pathname lookup, and read-only inspection of constructors
   allocate nothing, including inspection by recursive copy or search tools.
3. Input and command records split across writes retain their intended meaning.
   Tool `call` opens alone allocate nothing; complete keyed submissions admit
   once and return a fixed path reply. Reopening and retrying the same key
   recovers the same invocation; conflicting retries fail. Incomplete JSON
   lines admit nothing. Distinct keys keep concurrent results separate.
4. Two callers never overwrite each other's inputs or results.
5. An incomplete control/message record executes nothing on close.
6. Retrying after a lost admission reply uses the retained request ID and does
   not duplicate accepted work. Retrying a message reuses its durable key and
   payload; conflicting payloads fail, while distinct keys permit intentional
   repeated text. Losing an allocation reply alone starts no work.
7. Blocking tool results release only on success, fail on terminal failure,
   and release with needs-input errors for eligible questions. Closing their
   readers never cancels admitted invocations. Tiny reads preserve all result,
   wait-record, and event-batch bytes in order,
   including while underlying state changes. Each fixed reply reaches EOF even
   if new events keep arriving; reopening from its last cursor returns them.
8. Two observers receive the same authorized events independently, across
   different batch limits, read sizes, and reconnect points. Neither drains
   another's history. A closed, caught-up log returns empty EOF; an open idle
   log stays pending. Expired cursors report a gap.
9. Snapshot-to-follow and check-to-wait races lose no events. Test completion
   and questions arriving before registration, during registration, and while
   a read is pending. An already-settled outcome returns immediately.
10. Interrupting an observer leaves work running; cancelling targets the exact ID.
11. A parent's ordinary shell wait returns a non-terminal question record, so
    it can answer and wait again until the child settles. Reopening before an
    answer returns the pending question again. An unrelated observer receives
    no private question or answer authority. Reading never consumes input.
12. Reconnection recovers work and reports lost Bash state honestly.
13. Separate participant attachments preserve author identity and access
    grants even when their shells share a Linux UID and VM. Neither namespace
    exposes the other's mount or attachment credentials.
14. Abandoned request drafts and never-started agent participants expire with
    a visible tombstone. Admission racing expiry either succeeds durably or
    fails explicitly; accepted work and established participants are retained.
15. An unchanged MCP server's paginated tool catalogue produces discoverable
    operation directories. Schemas, original names, and server identities
    survive projection; reserved names and collisions cannot redirect calls.
16. MCP structured results, text, binary content, resource references, and tool
    errors retain their meaning. Unsupported capabilities fail explicitly.
    Per-participant grants and credentials do not leak through a shared server
    connection or through result metadata.
17. Losing an MCP reply after dispatch does not trigger an unproven retry.
    Repeating local admission finds the same work. Remote task recovery and
    cancellation claims match the capabilities actually supported by that peer.
18. A mounted A2A agent receives a request and selected attachments, asks for
    input, accepts the answer on the same remote task, and publishes artifacts.
    Repeated observations do not create duplicate local questions. Equal task
    or context IDs on different remote services never merge unrelated work.
19. A2A reconnects retain known task and message identities. Missing remote
    events are recorded as observation gaps; a cancellation acknowledgment or
    intermediate message cannot be mistaken for successful task completion.

The largest design costs to evaluate are request-creation ceremony, JSONL
message verbosity, live workspace versus snapshot defaults, conversation
membership, batch limits, and retention periods. The transport, writable-open
allocation rule, participant attachment boundary, and question-aware shell
wait are choices for this experiment. MCP and A2A interoperability are part of
the integration plan, with explicit supported subsets and upstream limits.
The remaining paths and schemas stay reviewable; analogy with Acme or factotum
does not settle them.

## References

- [MCP tools](https://modelcontextprotocol.io/specification/2025-06-18/server/tools):
  discovery, schemas, typed results, and errors for the current client baseline.
- [MCP resources](https://modelcontextprotocol.io/specification/2025-06-18/server/resources):
  URI-addressed content, templates, and optional change notifications.
- [MCP Tasks](https://modelcontextprotocol.io/extensions/tasks/overview):
  optional remote work handles and input requests, negotiated separately.
- [MCP cancellation](https://modelcontextprotocol.io/specification/2025-06-18/basic/utilities/cancellation):
  cancellation of in-progress protocol requests and its limits.
- [A2A and MCP](https://a2a-protocol.org/latest/topics/a2a-and-mcp/):
  complementary agent and tool integration surfaces.
- [A2A specification](https://a2a-protocol.org/latest/specification/):
  agent discovery, messages, tasks, artifacts, and operation guarantees.
- [A2A task lifecycle](https://a2a-protocol.org/latest/topics/life-of-a-task/):
  context and task identity, input requests, and continuation semantics.
- [Factotum interface](https://9fans.github.io/plan9port/man/man4/factotum.html):
  private conversations per open and ordered request/reply exchanges.
- [Factotum implementation](https://github.com/9fans/plan9port/blob/b6564bd96ca189c69e28797738dad56f91eb5967/src/cmd/auth/factotum/rpc.c):
  bounded RPC messages; writes stage an operation and reads drive it.
- [Acme interface](https://9fans.github.io/plan9port/man/man4/acme.html):
  addressable windows with content, control, and event files.
- [Acme log implementation](https://github.com/9fans/plan9port/blob/b6564bd96ca189c69e28797738dad56f91eb5967/src/cmd/acme/logf.c):
  independent observer cursors; the original log is not a durable journal.
- [Plan 9 network protocol directories](https://9p.io/magic/man2html/3/ip):
  `clone` allocates a connection and returns its control handle and identity.
- [Plan 9 namespaces](https://9p.io/magic/man2html/1/intro):
  service trees are composed into a process group's filesystem view.
- [Plan 9 cpu](https://9p.io/magic/man2html/1/cpu):
  a remote shell receives an analogous namespace with appropriate adjustments.
- [Venti](https://9fans.github.io/plan9port/man/man8/venti.html):
  content-addressed archival storage, independent of ANSI's scheduling design.
- [9P open and I/O limits](https://9p.io/magic/man2html/5/open): an I/O transfer
  may be split into protocol messages according to its I/O unit.
- [9P attachment and authentication](https://9p.io/magic/man2html/5/attach):
  an attachment identifies a user and selected tree; authentication has an
  explicit protocol exchange.
- [Linux 9P client documentation](https://docs.kernel.org/filesystems/9p.html):
  caching controls, transports, and read behavior relevant to a real mount.
- [9P flush](https://9p.io/magic/man2html/5/flush): cancelling a pending protocol
  response is distinct from defining domain-level cancellation of durable work.
