# Simplifying ANSI without removing capabilities

Status: all five phases implemented. The execution notes and boundary contracts
are recorded in [FRONTENDS.md](FRONTENDS.md). The phase descriptions below retain
the original acceptance criteria and rationale.

The objective is to reduce how many places must change to implement or understand
one behavior. Preserve persistent sessions, shared frontends, host staged commands,
VM execution, shell handoffs, filesystem tools, durable invocations, and `call`.
Start inside the existing modules; extract a crate only when an actual second
consumer needs a stable independent interface.

## Current seams

The design in [FRONTENDS.md](FRONTENDS.md) remains the behavioral contract.
The current implementation provides a useful starting point:

| Location | Current responsibility | Refactoring pressure |
| --- | --- | --- |
| `src/host/shell_backend/ownership.rs` | Owner, generation, lease expiry, executor admission | Handoff completion also depends on locks and guest responses elsewhere |
| `src/host/shell_backend/mod.rs` | Controller/session management, execution, terminal attachment | `attach` handles frontend frames and socket replies alongside execution policy |
| `src/host/terminal.rs` | Unix listener, framing, session lookup | String actions and optional fields allow invalid request combinations |
| `crates/shell/src/protocol.rs` | Guest request dispatch and generation checks | Must enforce host authority without becoming another ownership allocator |
| `crates/shell/src/shell.rs` | Bash process, prompt boundaries, PTY attachment | Physical shell state must remain distinct from authorization |
| `src/cli/observer.rs` | Journal reads, cursors, projection, presentation | Observation and rendering are coupled in a CLI-specific path |
| `src/host/environment/mod.rs` | Workspace/services, actor bindings, terminal server lifetime | Environment configuration and frontend listener lifetime are combined |

These are concrete extraction candidates, not a claim that every repeated check
is redundant. Host admission and guest enforcement protect different boundaries.

## Rules that must survive

- A frontend attaches to an existing session and its retained environment. It
  does not silently replace the session, shell, workspace, or model configuration.
- Observing a session does not grant shell control. Multiple frontends can submit
  queued messages; the journal retains the submitting frontend identity.
- A handoff reserves admission before waiting for the current command. Later
  executor commands cannot overtake it. The running command may finish normally.
- Ownership changes and command interruption are separate operations.
- Explicit detach returns control only after the shell acknowledges a command
  boundary. Disconnect or lease expiry leaves execution unowned.
- Stale commands and stale terminal input cannot act after control moves.
- Staged/autonomous policy is separate from shell ownership. Preserve the current
  proposal/edit/execute and `> ~result` rules, including unrelated user commands.
- Frontend loss does not cancel a turn. Shell/runtime loss does not pretend to
  preserve Bash variables or replay commands whose completion is uncertain.
- Tool receipt, tool completion, local wait, and output publication remain distinct.
  Preserve invocation paths, keys, recovery, cancellation, and exact result bytes.

## Phase 1: Make ownership transitions explicit

First trace `run`, `attach`, disconnect, and detach through the host and guest.
Record the current lock order and who advances a generation. Turn the traces into
transition tests before moving responsibilities.

Evolve `ownership.rs` into the single host authority for execution admission and
ownership changes. Keep process I/O in the shell implementation. Represent owner,
lease, and pending handoff explicitly; avoid a boolean such as `resume` whose
meaning depends on its caller. Give identifiers and generations distinct types.

The transition core accepts explicit events and a supplied monotonic time. It
returns a new state and required effects; it does not read sockets, wait on a
process, sleep, or write the journal. A coordinating layer performs effects and
feeds acknowledgements back into the state machine. Keep locks short and document
ordering wherever existing locks remain.

| Event | Required outcome |
| --- | --- |
| Terminal requests control | Reserve the handoff; stop admitting new executor commands |
| Current command finishes and terminal attachment succeeds | Activate the terminal lease and acknowledge attachment |
| Attachment fails or requester disappears during handoff | Fence the requester; leave ownership unowned rather than resume implicitly |
| Terminal requests detach while busy | Retain control and wait for a boundary; do not inject interruption |
| Guest acknowledges detach | Advance authority and admit executor commands |
| Connection disappears or lease expires | Revoke frontend admission; do not grant executor control |
| Old frontend renews, sends input, or detaches | Reject without changing the current owner's state |
| Shell exits or controller is lost | Mark the live binding unavailable; reconcile before admitting new execution |

The guest retains generation checks and physical attachment state. It must not
mint ownership. Define the acknowledgement point and fencing rules for requests
already queued across the host/guest boundary. Revoking admission does not claim
to undo a command already accepted for execution. Exercise loss of an acknowledgement
and cancellation during handoff explicitly.

Acceptance: deterministic tests cover competing claims, expiry, stale generations,
busy detach, pending-handoff disconnect, failed attachment, and shell exit. Existing
real-VM handoff tests still pass. One host component decides whether execution may
start; transport handlers contain no independent ownership policy.

## Phase 2: Make terminal transport an adapter

Extract terminal connection orchestration from `ShellBackend::attach`. Define typed
internal requests and replies for attach, input/poll, resize, detach, and interruption.
Maintain the existing external wire representation through conversion at the edge.
Do not require synchronized upgrades merely to rename an internal type.

The socket server owns framing, limits, timeouts, and connection cleanup. It resolves
the target and invokes shell operations. The shell controller owns admission and
handoff coordination; the guest owns process effects and command boundaries.
`ShellBackend` should not accept a `BufReader<UnixStream>` or construct frontend JSON.

Move terminal listener lifetime into runtime composition if that removes the
Environment-to-frontend dependency. Keep one shared VM and independent shell
bindings; do not introduce a VM per frontend or session.

Acceptance: exercise the same operations through an in-process fake and the socket
adapter. Malformed requests cannot mutate ownership. Socket loss produces the same
transition as the state-machine tests. Existing terminal CLI commands still work.

## Phase 3: Separate retained state from live bindings

Document the restart contract before changing recovery code:

| Retained facts | Live resources |
| --- | --- |
| Conversation, turn queue, execution context, tool admissions/results | Bash process, PTY, sockets, controller, leases and pending I/O |

Introduce one explicit reconciliation path for resolving a session to a live
execution environment and shell. Reuse the existing session and actor identifiers;
avoid creating another registry with a competing account of the same bindings.
Ensure ownership tokens cannot become valid accidentally against a replacement
process. Define whether the existing transport lifecycle provides that separation
or whether a shell incarnation identifier is required.

Persist outcomes only where the journal's existing recovery contract needs them;
do not persist PTY bytes, heartbeats, or every poll. Never reconstruct a live lease
from a historical event. Preserve existing tool invocation recovery independently
of shell recovery. Report uncertain shell command completion without rerunning it.

Acceptance: restarting a frontend preserves live shell state; restarting or losing
the actual shell reports state loss. Old connections cannot control a replacement.
Existing tool invocations remain recoverable under their current guarantees.

## Phase 4: Share observation without sharing presentation

Extract the journal reading, cursor handling, and event projection in
`src/cli/observer.rs` behind a session observation interface. Compare it with the
current foreground turn-following path and consolidate their overlapping logic.
The interface returns structured events and an explicit cursor, not rendered lines.

Define snapshot/replay ordering, session switching, duplicate suppression, and
bounded delivery. Advance the consumer cursor only after a batch is accepted;
reconnect from the last accepted cursor. Preserve existing journal ordering and
retention semantics rather than promising new delivery guarantees.

The REPL retains its renderer, spacing, colors, prompt numbering, and external
printer integration. Shell integration retains its own presentation. Observation
errors affect the subscription, not session execution.

Acceptance: two REPLs show each submitted turn once; reconnect, a full output queue,
and session switching neither lose nor duplicate accepted activity. Intermediate
messages remain separated and prompt numbers advance correctly. Keep the existing
PTY interaction tests as the presentation check.

## Phase 5: Remove superseded paths and assess the result

Delete old helpers, duplicate state, and adapters made unnecessary by the preceding
phases. Keep `call` as a filesystem client and keep tool execution out of shell
ownership code. Reuse the resulting boundaries when implementing VM staged mode;
that feature remains a separate change, not a prerequisite for this refactor.

Compare the first trace with the resulting implementation:

- How many modules make an ownership decision?
- Can a new frontend use session and shell operations without copying lifecycle code?
- Can handoff and recovery policy be tested without starting a VM?
- Did extracting a component remove logic from its callers, or merely move it?

Finish when each decision has one owner and obsolete code is removed. File count
and line count are supporting evidence, not the objective.

## Validation and delivery

Use deterministic transition tests for policy and fake controllers for effect
failure. Keep real process tests for PTY boundaries and guest generation enforcement.
Retain a small real-VM suite for shared shell state, simultaneous frontends,
disconnect/reconnect, interrupt/queue/multi-turn behavior, and filesystem `call`.

Run focused tests for each phase, then the existing host and VM interaction tests
at affected boundaries. Do not replace real interaction coverage with mocks.

The implementation was delivered incrementally, preserving the CLI, filesystem
paths, journal compatibility, and one-VM architecture. VM staged mode remains a
separate feature as specified above; it is not outstanding refactoring work.

## Outcome

| Phase | Result |
| --- | --- |
| Ownership | One transition core authorizes attaching, attached, detaching, expiry, and revocation; deterministic tests supply time |
| Transport | Typed terminal connection interface supports Unix and in-process clients; runtime owns listener and connection shutdown |
| Recovery | One live binding contains process and ownership state; replacement retires the process address while preserving service identity |
| Observation | Shared bounded journal reader; structured background projection; explicit acknowledgement after frontend queue acceptance |
| Cleanup | Removed socket coupling, the extra ownership map, duplicated journal reads, and the shell's dependency on tool-service error helpers |

The remaining state in the guest is deliberate enforcement and physical process
state, not another owner allocator. Local live model deltas deliberately retain
their broadcast transport because they are not yet journal events. A disconnected
controller remains unavailable until runtime restart, preserving the existing
contract instead of silently replaying uncertain work.

Validation covers deterministic ownership and replay tests, a full display queue,
malformed terminal frames, socket shutdown, real VM and in-process shell clients,
retired-process rejection, filesystem tool recovery, two simultaneous REPLs, and
multi-turn interruption/reconnection. These are tests of the resulting boundaries,
not a claim of crash-proof terminal presentation or durable Bash process state.
