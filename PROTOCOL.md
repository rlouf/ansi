# ANSI filesystem protocol

Working architecture notes. The hierarchy below is agreed; detailed file and
transport semantics remain under discussion.

## Purpose

ANSI is a modular shared execution environment for agents, tools, and human
participants, backed by a content-addressed store (CAS) and an event journal.
The filesystem protocol provides a common interface to that environment:
ordinary shell and file operations discover capabilities, submit requests,
observe activity, and retrieve results.

Each layer has a distinct responsibility:

- The CAS stores immutable content: request inputs, outputs, artifacts, agent
  definitions, skills, and configuration snapshots.
- The journal records accepted requests, execution claims, committed results,
  cancellations, and their relationships. Events reference content in the CAS.
- The runtime coordinates authorization, ordering, leases, retries, and
  cancellation through durable state machines.
- The filesystem projects authorized capabilities and validated operations
  over that state. It does not introduce a separate source of truth.
- Frontends such as zsh, the REPL, and Emacs present the environment. Agents
  can use the same interfaces as other clients.

An accepted request remains identifiable after every client disconnects. Its
recorded state and any committed outcome are recoverable from journal events
and CAS references. An open file descriptor is one way to interact with that
request; its lifetime does not own the accepted work. Retaining records does
not make external effects reversible or safe to repeat after a failure.

Modularity means that independently implemented services share this request
lifecycle. A service implements its operations and contributes durable facts
through the runtime, without inventing its own persistence, recovery protocol,
or conversation UI. Conversation participation, service access, workspace
access, and command execution remain separate capabilities. Their implementations
may be placed independently, locally or remotely.

The intended benefit is a composable environment whose capabilities can be
discovered and used with ordinary shell tools, with consistent authorization
and recovery across services and frontends. The filesystem exposes those
guarantees; the CAS, journal, and runtime provide them. The following sections
describe the proposed interface, including boundaries still to be specified.

### Decoupling the implementation

The protocol is also a way to simplify ANSI's implementation. Its success is
measured by clearer dependencies and less duplicated lifecycle code, as well as
by the new filesystem interface.

Services should depend on a small, explicit runtime contract for request
acceptance, execution ownership, content storage, and outcome recording.
Service-specific behavior belongs behind that contract. Frontends and serving
transports use application operations and read models without implementing
scheduling, interpreting raw journal schemas, or managing execution leases.
The same domain operations must serve filesystem and existing clients so their
authorization, cancellation, and recovery behavior cannot drift apart.

The filesystem adapter should translate file operations into domain operations;
it should not contain the service implementations or become a second runtime.
Likewise, the CAS and journal should not know about terminal rendering or a
particular filesystem transport. Service modules can initially share one
process; independent processes are a deployment choice, not a prerequisite for
modularity.

Migration should proceed one service at a time: identify its current behavior,
extract the runtime contract it needs, move existing callers onto that boundary,
and expose it through the filesystem. Replace duplicated paths as each service
migrates. A new adapter over unchanged coupling is an experiment, not completion
of the architectural work. Tests should exercise domain behavior independently
of frontends and verify that adapters preserve the shared lifecycle.

## Namespace

```text
/
  help           # read first
  bin/           # minimal, read-only shell and file utilities
  self/          # current invocation
  agents/        # authorized, read-only definitions
  skills/        # authorized, read-only instructions and supporting files
  sessions/      # authorized conversations, containing turns
  workspace/     # this invocation’s working tree
  tools/         # authorized operations grouped by service
```

The central idea is independently mounted services sharing a request lifecycle,
backed by ANSI’s durable machinery. Human input is one such service.
Conversations add history and ordered turns.

Skills describe how to work; tools grant the ability to act. A skill may
reference a tool without granting access to it.

Human and agent conversations use the same session interface. Their executors
and completion authority differ: a terminal or Emacs supplies human responses,
while an agent executor supplies model-backed responses. Human input does not
require a separate question protocol or a special entry under tools/.

## Architectural boundaries

- Durable state: ANSI’s journal and dispatch state machines remain authoritative.
- Filesystem projection: files expose state and validated command interfaces.
  Control writes perform their defined actions; rpc writes prepare a request
  and its first read submits it.
- Serving transport: carries filesystem operations; selection remains open.
- Mounted capabilities: determine which services and operations an invocation
  may access. Visibility does not imply permission to perform every operation.
- Mounted workspace: exposes the invocation’s working tree independently of its
  service capabilities.
- Command execution location: is determined by the executor, independently of
  where the filesystem projection is served or mounted.

## OS-enforced isolation

The namespace above is the agent execution environment’s actual filesystem
root, not a directory mounted inside an otherwise accessible host filesystem.
The agent and processes it launches may access only this root and resources
explicitly made available within it. Host paths outside the exposed mounts are
inaccessible; changing directories or using absolute paths does not expand
access. Inherited handles must not provide access outside this boundary.

Isolation is enforced by the OS, not by prompts, hidden directory listings, or
path conventions. The workspace mount exposes only the assigned working tree;
service mounts expose only authorized capabilities. Host credentials, journal
storage, and private IPC endpoints remain outside the agent’s accessible root.

The isolation mechanism is undecided and separate from the transport serving
the filesystem projection. The initial execution environment provides a minimal,
read-only /bin containing a shell and file utilities. The exact utility set
remains to be chosen for the first protocol experiment. Any runtime support
files or temporary storage must be provided explicitly; their placement remains
open. Network access policy remains to be decided separately.

## Sessions: working interface

```text
sessions/
  self             # current invocation’s session ID
  new/             # allocate using the mount’s default participant
    ctl            # allocate and read identity; optionally configure
    rpc            # allocate and exchange the first request and reply
  42/
    ctl            # session control
    rpc            # private request/reply exchange per open
    events         # committed conversation events, independently observed
```

rpc is the normal submission and reply interface. events is the observation
interface. These replace the previously proposed session input and output
files. v0 does not expose a turns/ directory. Turns remain durable domain
resources for ordering, cancellation, replacement, and retained results; their
identities may appear in event records without becoming filesystem paths.

### Current session

/sessions/self is a read-only file containing the current invocation’s session
ID. It is specific to the caller’s mounted view and identifies the conversation
the caller is executing in. Allocating another conversation through
/sessions/new/ does not change it. The session reference exposed through /self/
and /sessions/self must agree.

### Allocation and default participant

Use an Acme-style /sessions/new/ directory. The initial entry points are new/rpc
and new/ctl. Each independent open of either entry allocates a session and binds
the returned handle to that session’s corresponding file. Merely listing new/
does not submit work. Other allocation entry points remain unspecified.

The host configures an authorized default participant on the caller’s session
mount. It normally selects the current agent definition for an agent invocation,
but is mount configuration rather than mandatory inheritance. A human terminal
without a current agent invocation can also have a default.

A caller can open new/rpc, buffer its first request through writes, then read
through that handle to submit it and wait for the reply. No caller-created turn
directory or separate submit command is needed. Request acceptance starts a turn. The identity and receipt
format for this shortcut remains open.

Opening new/ctl instead returns a handle to the new session’s control file.
Reading it yields the server-allocated session ID. Writing a control command
through that same handle configures the session. A caller can select a different
authorized participant before the first turn is accepted, or keep the default.

```sh
exec 3<> /sessions/new/ctl     # allocate and retain the session control handle
read -r session <&3           # read the allocated session ID
printf 'agent reviewer\n' >&3  # override the default with an authorized agent
exec 3>&-                    # close the handle; the session remains available
```

The caller then opens /sessions/ID/rpc to submit a request and read its reply.
The participant becomes fixed when the first turn is accepted.

### Independent opens and private exchanges

The new directory is not locked against other clients:

```text
Process A opens /sessions/new/ctl -> handle bound to session 42’s ctl
Process B opens /sessions/new/ctl -> handle bound to session 43’s ctl
```

Descriptor numbers such as 3 are local to each process. Keeping the same handle
open connects allocation, identity read, and configuration write. Reopening a
file through new/ allocates another session; it does not recover the last one.
Use the numbered path to address an existing conversation.

Separate opens of /sessions/42/rpc address the same conversation but establish
private request/reply exchanges. Each handle associates its request with its
reply, so callers do not receive each other’s answers. Opening rpc does not
reserve the conversation or acquire an execution claim.

The ordinary interaction uses shell file descriptors directly. The example
below illustrates buffered preparation followed by submission on first read.

```sh
exec 3<> /sessions/42/rpc
printf '%s\n' 'Review the cancellation code.' >&3  # prepare
cat <&3                                         # submit and read reply
exec 3>&-
```

Each open supports successive sequential request/reply exchanges, using the
common rpc semantics below. Follow-up turns may reuse the handle after reply
EOF; independent concurrent exchanges use separate opens. Conversation history
belongs to the session and survives across opens. Closing the handle detaches the caller
without cancelling accepted work. Recovering the exchange after reconnect
requires a stable identity whose public representation remains open.

### Shared conversation queue

Submissions from different authorized callers join the same session queue.
Durable acceptance determines order; turns execute serially in that conversation.
Each private exchange receives its own outcome. Different conversations can
execute concurrently. A new request normally joins the queue tail; replacement
of an outstanding request is the explicit exception described below.

```text
Agent A, handle A -> request A -> session 42 queue: A, B
Agent B, handle B -> request B -> same session queue
```

### Observation and recovery

events reports committed conversation facts: accepted turns, execution starts,
answers, failures, and cancellations. Each open reader has an independent cursor
and blocks for further events after catching up. Reading does not consume events
for other clients. Terminal and Emacs render this stream into a conversation.
It contains journal-backed events, not transient model text deltas. Closing or
interrupting an event reader detaches it without cancelling work.

rpc replies and events project the same durable state. Individual inputs and
results remain retained internally, but v0 provides no per-turn result files.
A durable request identifier must allow a reconnecting caller to find its
outcome or resume its exchange after losing an rpc handle. The recovery
operation and identifier representation remain open; recovery does not require
a directory per turn. A public turns/ projection can be added later if a
concrete inspection workflow needs it.

## Participants and command execution

A session is backed by a human participant through a terminal or Emacs, or by
an agent runner. Callers use rpc to converse with that participant and events
to observe committed activity. v0 exposes no separate worker file. Participant
attachment, delivery of turns, and submission of responses remain internal
mechanisms to be resolved; permission to submit or observe does not grant
permission to answer on behalf of the participant.

The participant’s terminal or runner may be local or remote. Its location is
independent of the ANSI host, the transport serving the filesystem projection,
and command execution location. A remote model runner may use a separate
command sandbox; a local terminal may collect human responses without one.
Remote placement does not broaden permissions.

Conversation participation, workspace access, and command execution are separate
capabilities. A command executor runs processes and returns their output and
status; exec remains the name reserved for that execution-service interface.
Access to a conversation does not grant access to its participant’s workspace.

A participant may remain attached across turns. Attachment is distinct from an
exclusive, expiring execution claim. ANSI owns the durable conversation and
accepted outcomes independently of the participant’s connection lifetime.

## Interrupting and replacing an outstanding turn

A caller may explicitly replace its outstanding request through the rpc handle
associated with that request. Replacement atomically records cancellation of
the original turn and admission of a replacement at the original queue position.
It does not append the replacement behind already queued turns.

```text
Before: A running, B queued, C queued
Replace A with A2
After:  A cancelling, A2 retains A’s position ahead of B and C
```

Later queued turns retain their relative order. The original input and history
remain immutable, and the journal records the replacement relationship.
Cancellation cascades to unfinished work owned by the original turn; effects
already performed cannot be undone by replacement. Replacement does not permit
two valid execution owners in the conversation at once. The handoff from the
cancelled execution to its replacement must preserve session serialization.

The operation targets the caller’s outstanding request, not whichever turn
happens to be running when the command arrives. Authorization remains required.
If the target has already completed, replacement fails rather than silently
becoming a new request. Acceptance must resolve this race against completion.

Illustrative exchange, with wire syntax deliberately unspecified:

```text
write to rpc: buffer "Review the whole repository"
start read from rpc: submit original request and wait
while read is pending: explicitly replace with "Only review cancellation"
pending read returns: replacement result
```

A replacement may need to arrive while a result read is pending. This extends
the basic single-exchange pattern; support for that interaction and
its acknowledgments remains to be specified. Likewise, execution retirement,
lease fencing, and the durable representation of the retained queue position
need an explicit domain operation. They are not consequences of filesystem
naming or transport behavior.

## Common rpc file semantics

Session and ordinary tool rpc files support successive sequential exchanges on
the same open handle, with at most one outstanding ordinary request per handle.
Writes accumulate request bytes in a private buffer associated with that open
handle. They do not start execution. The first read freezes the buffered request,
validates and submits it, then waits for its committed outcome. Later reads
continue the same reply; they do not resubmit the request.

The first read defines the request boundary, so input may span multiple writes
and contain newlines without a framing envelope. Closing before that read
abandons the buffered request without submitting it. This does not decide the
cleanup of a session already allocated through new/. Closing after acceptance
detaches without cancelling the accepted work.

On success, reads return the operation’s reply bytes, potentially across multiple
reads, followed by EOF for that exchange. Multiline replies need no client-side
line parser: cat prints the bytes and exits. An empty successful reply reaches
EOF without being treated as a failure.

An operation failure is reported as a filesystem read error rather than a
successful reply containing an error envelope. Complete-request validation
occurs at submission; access or buffer-limit errors may occur earlier. Error
mapping through the chosen transport remains to be specified. Successful reply
encoding belongs to the operation; there is no mandatory shared JSON result
envelope.

No service-specific shim or generic rpc helper is required for the intended
shell interaction. The server defines the behavior of the synthetic file,
including request/reply offset handling: writing a request must not skip the
beginning of the reply subsequently read through the same descriptor. EOF ends
the exchange, not the handle or the durable conversation. After the caller has
read the reply through EOF, the next write starts a fresh request: it resets the
request buffer and reply position, then accumulates the new input. Further reads
without a new write continue to return EOF; they do not resubmit the old input.
The first read after preparing the new request submits that request.

```text
write(s) -> prepare -> first read submits -> reply reads -> EOF
   ^                                                       |
   +---------------- next write starts fresh --------------+
```

A new open is useful for an independent concurrent exchange, but is not required
for a follow-up. A handle opened through new/rpc remains bound to its allocated
session; reusing that handle starts another turn in the same conversation.

```sh
exec 3<> /sessions/42/rpc
cat /workspace/instructions.txt >&3  # prepare input across as many writes as needed
cat <&3                             # submit, wait, print reply through EOF

printf '%s\n' 'Explain the second finding.' >&3  # fresh request on same handle
cat <&3                                         # submit and read its reply
exec 3>&-
```

Request size limits, partial-write failures, writes after submission, and
concurrent access through duplicated handles still need precise rules and
transport validation. Reuse after a failed exchange and writes before the caller
has consumed a reply through EOF remain to be specified. Ordinary writes after submission must not silently modify
the accepted input; explicit replacement is a separate operation. Interrupted
submission reads and reconnect recovery also remain to be specified.

This borrows Factotum’s prepare-on-write, execute-on-read boundary. Buffering
multiple writes and returning reply bytes through EOF are ANSI adaptations;
Factotum itself uses bounded request messages and protocol replies.

Session replacement remains an explicit control of the outstanding exchange,
not permission to enqueue unrelated requests through the same handle. Its
encoding and behavior while a read is pending remain open. Replacement keeps
the original queue position as described above.

## Tools: operation-level interface

Tools are addressed by operation, grouped under the service that provides them.
The path selects the operation; the request contains its arguments. Arguments
remain together in one request rather than being prepared in separate files.

```text
tools/
  help
  mail/
    help
    search/
      help
      rpc
    get/
      help
      rpc
```

/tools/help explains discovery and the common exchange pattern. Service help
summarizes the operations available to this caller. Each operation’s help
explains its inputs, results, errors, and examples. Help and directory listings
reflect the authorized mounted view.

Each operation’s rpc uses the common reusable-handle exchange semantics. A
candidate mail search interaction is:

```sh
exec 3<> /tools/mail/search/rpc
printf '%s\n' '{"query":"from:alice","limit":10}' >&3
cat <&3
exec 3>&-
```

The JSON arguments illustrate this operation’s input, not a universal argument
encoding. Writes prepare those arguments; the first read submits them. The reply
is read directly to EOF; no receive_one helper or shared result envelope is
required.

### Operation-level grants

The caller sees only authorized operations. For example, an agent with read-only
access to a mail integration may see search/ and get/ but no send/ or delete/.
The same rule applies to MCP integrations: expose only operations permitted by
the caller’s grants. Provider protocols and credentials remain behind the
service boundary. Read-only access here means permission to invoke read-only
operations; those invocations still write requests to rpc files.

Namespace exposure and server-side validation enforce the grant together.
Guessing an absent operation’s path must not grant access. Submission arguments
must not redirect an authorized operation to an unauthorized one. Classification
and authorization belong to the service; an operation’s name alone is not proof
that it is read-only.

One service implementation can supply several operation subtrees. Independent
service modules therefore coexist with operation-level public permissions; a
single service-wide rpc endpoint is not required. The service owns its requests,
while originating session and invocation context can be retained internally.

No public per-call directory is required for ordinary tool exchanges in v0.
Tool observation, concurrency rules, and files for long-lived process execution
remain to be determined from concrete examples.

## Remaining session interface questions

- Durability and cleanup of allocations that never receive a first message.
- Recovery after a lost allocation response, and turn/tool-request identity.
- Request size limits, partial-write failures, and concurrent handle access.
- Handle reuse after errors or before a reply has been consumed through EOF.
- Interrupted submission reads, error mapping, and reconnect correlation.
- Replacement acknowledgments and interaction with an already pending read.
- Event framing, initial cursor, and reconnect cursor representation.
- Human participant selection syntax; humans use the same conversation model.

References:

- [Acme control files, new directory](https://9fans.github.io/plan9port/man/man4/acme.html).
- [Factotum, private rpc channels and ordered exchanges](https://9fans.github.io/plan9port/man/man4/factotum.html).
- [Factotum implementation: writes prepare, reads execute](https://raw.githubusercontent.com/9fans/plan9port/master/src/cmd/auth/factotum/rpc.c).

These remain working protocol notes. The initial exec service is described in
[FILESYSTEM.md](FILESYSTEM.md); service submission, sessions, and the complete
namespace are not implemented there. The ANSI journal and dispatch remain
authoritative for service execution and committed results.
