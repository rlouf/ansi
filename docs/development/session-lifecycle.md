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
