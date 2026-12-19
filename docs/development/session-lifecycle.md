# Session lifecycle

A turn can finish while its session is waiting. The next matching event can
start another turn in that session. A child counts toward the tree's limits
while parked. A parent may join a child once its latest turn is terminal and
it has no active wait.

## Cancellation decisions

The CLI sends a session identifier and optional cascade flag. A frontend
stopping its own turn supplies the run ID. The session filesystem takes the
target from the addressed directory and the caller from the connection.
The actor resolves the selector before checking guest authority. A guest may
cancel itself or a direct child. A denied command changes no durable state.

| Request | Target | Waits and watches | Evidence and visible outcome |
| --- | --- | --- | --- |
| Named run, with either cascade value | The selected turn and descendants admitted by that run | Clean up the descendant trees only | Dispatch records the cancellation request. The host records `ansi.job.run_cancelled` for the run. Other turns survive. |
| Plain cancel | Active turns of that session | Retain both | `ansi.job.cancelled` with `tree=false`. A waiting session can still resume. |
| Cascade | Root and all descendants | Remove both, including the root's | `ansi.job.cancelled` with `tree=true`. No removed listener can resume the tree. |
| Unknown or already terminal run in an existing session | None | Unchanged | Return current status. No additional run cancellation. |
| Parent lost during restart | Outstanding orphaned child work and its tree | Remove orphaned waits and watches | Record interruption for parked children and close abandoned work. Do not execute it again. |

A cascade includes its own root even in a workspace without any children.
This corrects a prior dependency on the presence of unrelated delegations.
Old records retain their original scope. A plain cancel still keeps the
session's wait and watches.

## Durability and retry

The host writes the root cancellation fact before cleaning up its tree.
Replay folds overlapping facts into separate journal boundaries for turns
and listeners. A later plain cancellation extends only the turn boundary.
A watch's creation cursor stays fixed when its delivery cursor advances.

Dispatch records intent and closes queued work in one transaction. Claimed
work remains cancelling until the worker or recovery finalizes it. The host
signals matching live workers after persisting cancellation. A second request
may append a session fact again but cannot replace the original queue reason.
Redelivering a named run cancellation reuses its retained intent cursor.
It can finish cleanup, but leaves later child turns and listeners alone.
A cancelled session accepts a later explicit follow-up. During recovery a
cancellation only applies through its recorded journal cursor. Historical
records without a tree field default to a subtree.

## Reproduce

Run `cargo test --locked -p ansi-host --lib runtime::tests`. Start in
[parking.rs](../../crates/host/src/runtime/tests/parking.rs) for childless
scope, projection rebuild, multi-session waits and parent loss. See
[cancellation.rs](../../crates/host/src/runtime/tests/cancellation.rs) for
named-run precedence, retries, nested trees, cutoff and unrelated siblings.
[children.rs](../../crates/host/src/runtime/tests/children.rs) tests admission
between durable cancellation and the worker receiving its signal.

## Reload and restart

`ansi runtime reload` replaces the project revision that later ingress uses.
A turn that runs and work that is already queued keep the revision they were
admitted with. No session changes state, and the runtime process is the same.

`ansi runtime restart` replaces the runtime process at a turn boundary. The
[launcher](../../crates/frontend/src/launcher.rs) and the
[runtime executable](../../crates/ansi/src/serve.rs) share one record, the
[release list](../../crates/frontend/src/lifecycle/releases.rs).

| Step | The runtime | Sessions |
| --- | --- | --- |
| Drain | Starts no new turn, except a delegated turn whose parent turn runs. The drain is a state of the process: it ends at its end time or with the process | Running turns reach their boundaries. Queued work stays queued |
| Stop | Stops when no turn runs, or at the limit of the wait | A turn that still runs is interrupted. It is not executed again |
| Start | With the lease held and before it opens the store: records its release and decides whether it serves. Then it opens the store, rebuilds the projections when the epoch differs, and recovers interrupted work | A parked session stays parked on the same wait. Queued work is claimed one time |
| Trial | Checks its health every two seconds and becomes permanent at the end of the trial period | No difference |

The store decides which release serves it. The release list names the serving
release, and only `ansi runtime restart` changes it; the release of the client
that starts the runtime has no effect. A release that does not serve starts
the serving release in its place. There are three causes: it is not the
serving release, its start before failed, or it failed its trial at an
earlier start. One failed start ends the trial of a release, when the
permanent release can serve the store; when it cannot, the release on trial
keeps the store. The decision reads the release list, and looks at the store
only to see if the permanent release can read it.

Mail that arrives during the drain wakes a turn that stays in the queue: the
child of a parent with no running turn is not started. The turn runs one time
after the restart. A child whose parent is gone after a restart follows the
"Parent lost during restart" row above.

To reproduce, run `scripts/dev scenarios`. The `release_change_and_mail` cases
in [bounded.rs](../../crates/host/src/runtime/tests/script/bounded.rs) change
the release at four points of one scenario and stop the process at three
points of the change. See the [verification guide](../../tests/verification/README.md#runtime-regression-schedules).

## Parking and delivery

The latest queued or running turn is active. When the turn ends, an active
wait makes the session waiting. A blocking answer read keeps its lane and
locks. A delegated reader gets a deadlock error when the queued child needs
its lock, a full delegated lane or a saturated tree. Parking releases the
slot and locks so the child can run.

Dispatch checks mail from the turn's input cursor, including events that
arrived before the wait committed. It appends the match and continuation
together in a transaction. The scan cursor advances after commit. Reopening
starts a fresh scan of durable waits. A failed delivery is retried and a
consumed wait cannot match twice. Event, watch, mailbox, child and deadline
matching remain in dispatch. See [delivery](../../crates/dispatch/src/sqlite/resources.rs)
and [actor tests](../../crates/host/src/runtime/tests/script.rs).
