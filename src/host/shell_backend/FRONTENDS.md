# Sessions, environments, shells, and frontend connections

The session owns the conversation, queued turns, activity, and journal. Its
environment determines the workspace, mounted services, and execution backend.
A shell owns process state: variables, functions, options, and working directory.
A frontend owns only presentation, input, and its observation cursor.

`ansi repl --session ID` connects to the runtime already serving that session.
It loads the retained project, agent, and invocation context. It neither creates
a replacement session nor chooses a new execution environment. A frontend UUID
is retained in each submitted message's context. Other frontends replay journal
events through the same renderer and can queue messages while a turn runs.
Observation failure disconnects the frontend; cancellation is a separate request.
Persistent REPL launches use the existing detached runtime service. Explicit local
and ephemeral launches retain their prior lifetime.

`ansi shell --session ID` is a terminal connection to the session's existing VM
Bash. It requests a shell lease before waiting for the current executor command,
so later commands cannot overtake the handoff. An executor command checks its
generation after acquiring the shell's execution lock. The guest checks the
same generation again when dequeuing, and forbids executor commands while the
terminal controls Bash. A frontend that only observes has no execution lease.

An explicit detach waits for Bash's next prompt boundary. Ctrl-C remains a
separate operation. Returning control increments the generation and wakes the
executor. A disconnect revokes the lease to an unowned state; expiry does the
same. Neither event returns control to the executor. Reattaching preserves Bash,
and explicit detach can then return control. Lease state is scoped to the live
runtime and shell process; these are not claims of process-state survival across
a runtime restart.

The first milestone covers shared conversation clients and VM shell handoffs.
Host shell integration keeps its existing proposal/edit/execute protocol.
Attaching a terminal does not select staged mode. A later VM staged-mode increment
must use the same durable proposal and `> ~result` semantics, with proposals owned
by the session and execution checked against the shell lease. No proposal may
execute merely because its controlling frontend disconnected.

Validation includes two simultaneous REPLs, preserved unexported shell state,
waiting at foreground-command boundaries, lease revocation, stale generations,
explicit recovery, and conversation continuation after all original frontends
have disconnected.

See [the refactoring plan](REFACTORING.md) for consolidating ownership, transport,
recovery, and observation while preserving these behaviors.

## Ownership transition core

The host represents a terminal lease as attaching, attached, or detaching.
Claiming a lease enters attaching immediately and fences later executor work.
Only the guest's attachment response activates the lease. A detach request enters
detaching; a busy response leaves it there. Only a successful guest detach response
returns executor authority. Connection loss or a failed attachment/detachment
effect revokes the lease to unowned. Expiry cannot be reversed by a late response.

`ownership::State` contains these decisions and accepts monotonic time supplied
by its caller. It performs no I/O or waiting. `Ownership` supplies synchronization
and the clock; `ShellBackend::attach` performs process and socket effects and feeds
acknowledgements back to the state machine. Lease tokens bind frontend identity to
a typed generation. Wire generations remain unchanged.

The relevant lock and acknowledgement order is:

1. Resolve the controller and session under the VM registry lock, then release it.
2. Claim ownership under its short-lived lock, then release it before waiting for
   the session execution lock. No ownership transition waits for a session lock.
3. Hold the session lock across the current command or terminal attachment. While
   holding it, short ownership checks and transitions are allowed. An executor
   obtains a generation before taking this lock and revalidates it afterward.
4. Send the guest request and wait without holding the ownership lock. Apply its
   acknowledgement before replying to the frontend. Failed frontend delivery after
   acknowledged explicit detach does not undo the deliberate return of control.

The host controls admission; the guest still rejects stale generations at dequeue
and tracks whether Bash is physically attached. Revocation does not undo a command
already admitted. Terminal process errors use the same conservative revocation
path as connection failure. Existing Bash exit/reset reporting remains in the
execution layer; consolidating live binding recovery belongs to Phase 3.

Terminal coordination now accepts typed `Input`, `Request`, and `Reply` values
through a `Connection` interface. The Unix adapter validates frames and owns
framing, connection checks, and reply encoding. The shell backend no longer
accepts sockets. Tests exercise both the socket adapter and an in-process client
against the same VM shell operations. The runtime owns listener lifetime;
Environment provides binding resolution without owning the frontend server.

## Retained state and live process recovery

A live `Binding` now contains both its ownership state and its process mutex.
There is no separate ownership registry that can outlive or disagree with the
controller's session registry. The environment's actor identity continues to
address the workspace and services; each Bash process has a separate, unique
controller session identity. Confirmed close or abort retires that identity.
Even a delayed request with a newer generation cannot address the replacement
through the retired process identity.

`Session::reconcile` is the single executor path for opening Bash in `/workspace`.
`Session::lost` clears physical attachment and open state, retires the process
identity, and records that the next result must report state loss. Frontend
reconnection does not take this path when Bash is still alive. Neither path
replays an uncertain command. A failed controller remains unavailable until the
runtime is restarted; it is not silently replaced during a request.

Conversation and tool invocation records remain journal-backed. Process identities,
leases, PTYs, and open flags are live resources and are never reconstructed from
journal history. Workspace and service identities remain stable across Bash
replacement, so existing invocation paths and recovery keys retain their meaning.

## Observation and delivery

`host::observation` reads bounded batches of up to 256 retained events after an
explicit cursor. Remote foreground turn-following uses this reader too. Background
subscriptions project those events into structured message/output items; they do
not render terminal text. Existing local live observations still use the runtime's
broadcast channel, since uncommitted model deltas are not retained journal events.
Both paths reuse the existing output projection rather than changing event meaning.

The CLI renders a pending batch and retains it until the external printer accepts
it. A full queue neither advances the subscription cursor nor changes the prompt
number. Rendering failure leaves the journal cursor unchanged. Switching sessions
discards only an unaccepted batch, so returning to that session replays it. Accepted
cursors and prompt numbers are tracked independently per session. A newly attached
frontend replays retained history; a consumer retaining a cursor can reopen the
shared reader from that cursor. This promises queue acceptance, not durable proof
that a human saw the output before a terminal crash.

Turn numbering uses the existing turn projection, which can be ahead of an event
batch while more journal entries are being replayed. No new cross-query snapshot
or journal retention guarantee is introduced by this refactor.

Runtime shutdown closes active terminal sockets as well as the listening socket.
Each connection retains the environment during its operation, so the filesystem
server cannot disappear before that operation releases its shell reference.
Shutdown wakes blocked socket readers; their normal failure path revokes ownership.
Shell synchronization errors are handled within the shell module, with no dependency
on filesystem tool services.
