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
