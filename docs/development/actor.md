# The actor loop

The actor is the only runtime writer. It waits for the earliest scheduler
tick, lease heartbeat, durable deadline or immediate maintenance need.
After an error the retry deadline takes precedence. It still answers
commands while waiting for the backoff to expire.

[The loop](../../crates/host/src/runtime/actor.rs) drains at most 64 commands
per batch. It renews leases before handling them and persists pending
outcomes before each successive command and after the last one. This order
lets a publication use the revision active when its worker finished, even
if the next command reloads the project. A timeout can start an empty batch.
The deadline is checked again after draining so traffic cannot starve a timer.

## What a command promises

A successful write requests one refresh and one coalesced wake per batch.
A refresh can also wake readers when it changes state or fails. The wake
precedes deferred replies. An immediate reply observes the mailbox at that
point. See [commands](../../crates/host/src/runtime/actor/commands.rs).

| Command | Requests refresh | Requests wake | Reply and maintenance failure |
| --- | --- | --- | --- |
| Query, Status, DeadEnd | No | No | Immediate |
| SessionControl list or show | No | No | Deferred, original result |
| SessionControl write, Ingest | On success | On success | Deferred, original result |
| ServeProject, Reload, TickSchedules | On success | On success | Deferred, reports refresh error on success |
| Mutate | Yes | Yes | Closure replies immediately |
| RecordAgentDraft | No | On success | Immediate |
| RecordAgentTrace, PushSteer, DrainSteer | No | No | Immediate |
| AgentProgress | No | No | Forward to progress sink |
| AgentFinished | After persistence | On durable change | No direct reply, health reports failed saves |
| Shutdown | No | No | Last worker exits, unpersisted outcomes are reported |
| Step in tests | Yes | No | Deferred, reports refresh failure |

[Refresh](../../crates/host/src/runtime/actor/refresh.rs) recovers abandoned
attempts, records child results and delivers mail. Shutdown routes outstanding
publications and stops there. Otherwise it reconciles expired claims,
advances due work, routes events, checks mail again when that changed the
journal, and fills the interactive, delegated and background lanes.

[Workers](../../crates/host/src/runtime/actor/workers.rs) owns claim tokens,
steering and lane counts. [Completion](../../crates/host/src/runtime/actor/completion.rs)
retains failed saves in memory and releases the worker after persistence.
A process exit loses unsaved proposals. Reopening uses durable facts and
the recorded retry policy. Check [the lifecycle table](session-lifecycle.md)
for cancellation cutoffs.

## Session history at claim time

The actor keeps up to 16 [session histories](../../crates/host/src/journal/timeline/active.rs)
per runtime, with a combined estimated heap budget of 32 MiB. The journal
remains authoritative. The projection has its own cursor because the child
index can already be ahead of a queued turn.

A claim at cursor `T` sees committed events strictly before `T`. If the last
snapshot ended just before `B`, the next read covers `[B, T)` for that
session. This includes the previous input exactly once. The entire batch
must decode successfully before the actor applies it. An empty batch still
advances the cutoff. The [fold](../../crates/host/src/journal/timeline.rs)
keeps pending child joins at the end until the next direct user message.

* Equal cutoffs share an immutable snapshot. Older, unbounded and overlapping
  reads replay independently. Only the actor advances an idle snapshot.
* A miss, restart or newly encountered fork uses the recursive journal walk
  with the parent's recorded cutoff. An unrestricted `Mutate` invalidates
  the projections because it can replace the store.
* Eviction favors idle, least recently used sessions. Borrowed snapshots
  remain charged. Oversized histories and claims that cannot fit still run
  from replay. The estimate charges nested JSON allocations and context
  edits, even edits later undone. It does not bound SQLite, live model
  requests, inspection documents or process RSS.

The native worker copies the selected window, counting an external trigger
as its last event. It also collects each event's id and type once per run
for absolute selection indices and excluded events in `/context/current.json`.
This inspection pass still scales with history. Open files keep their own
snapshot. The session's trace allowlist continues to govern object access.

Between model calls the runner can move the unchanged historical components
from the previous prompt into the next. Compacted or automatically transformed
output cannot seed that reuse. Each step reads live context, projects current
events, rebuilds the request and persists the trace delta. No worker sends
speculative history back to the actor.

For a replay comparison, use a fresh runtime on the same journal. The first
claim reconstructs the prefix. Reverting the optimization requires restarting
with the preceding binary. There is no checkpoint to migrate or delete.
Run `cargo test --locked -p ansi-host --lib journal::timeline` for the
cutoff, pressure and fault-injection tests.
