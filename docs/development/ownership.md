# Runtime ownership

At the [starting revision](https://github.com/rlouf/ansi/tree/4d7221143b43af8050dacb9074a46bbf7496b1a4)
a reader first classified a parameter map, then the selected handler parsed
it again. Cancellation and recovery each walked families. The actor shared
mutable worker and inbox maps between command handling and lane refresh.

```text
Before
connection -> map classifier -> reader or actor -> parse -> JSON
live cancel -> live family walk -> dispatch
recovery    -> replay family walk -> dispatch
commands / refresh / completion -> active workers + inboxes

Now
connection -> SessionEnvelope -> reader or actor -> typed reply -> wire
live scope or historical fact -> Tree -> CancellationPlan -> dispatch
actor -> command batch -> completion and refresh -> Workers
```

## Where a change belongs

* [Runtime startup](../../crates/host/src/runtime.rs) wires one built-in
  executor, reader pool and namespace for both interactive and server
  modes. Lane configuration distinguishes them. Tests supply a worker at
  the inner constructor.
* [The request type](../../crates/session/src/session_request.rs) owns the
  vocabulary. [Policy](../../crates/host/src/runtime/session_control/policy.rs)
  checks caller authority after transport authentication. The host resolves
  IDs and loads retained revisions before submitting work to dispatch.
* [Tree selection](../../crates/host/src/runtime/session_control/tree.rs)
  works on delegation edges. [Cancellation](../../crates/host/src/runtime/session_control/cancel.rs)
  applies the chosen scope. Replay supplies historical cutoffs. The graph
  code needs no connection, clock or database.
* [Delegation](../../crates/session/src/delegation.rs) describes the child
  and its limits. [Dispatch](../../crates/dispatch/src/sqlite/sessions.rs)
  reports session activity across all turns, claims and waits.
* [The summary](../../crates/session/src/summary.rs) combines the latest
  turn's queue outcome, run events and any active wait for display. A
  completed turn can leave its session waiting. A failed wait lookup must
  surface an error. The [join coordinator](../../crates/host/src/runtime/session_control/results.rs)
  checks the latest child turn and its wait before delivering a result.
* [The actor](actor.md) owns command order, maintenance and scheduling.
  [The server](../../crates/host/src/server) manages connections, read-only
  views and transport errors. Keep protocol encoding at those edges.

## Build boundaries

```text
CLI / ACP -> remote and client libraries -> protocol / transport
protocol -> interpreter
host -> session -> dispatch, journal, manifest, protocol, interpreter, substrate
host -> executor, namespace and VM adapters
```

Run `scripts/check-dependencies` for the shipping dependency graph. This
uses normal and build edges so live client tests may still start the host.
Session projections already need storage. Move a record needed by a thin
client into the existing protocol crate only if its dependencies fit there.
A separate crate for the actor's private worker registry would have one
consumer and no independent build target.

The public [host exports](../../crates/host/src/lib.rs) support the
[embedding library](../../crates/ansi/src/lib.rs), the local server and
integration fixtures. Preserve public names across internal moves and check
the headless build with
`cargo check --locked -p ansi --lib --no-default-features`.

## Tracing a request

| Request | Earlier path | Current path |
| --- | --- | --- |
| Cancel by name | Server and actor built separate name and ID sets. Live and recovery code walked descendants separately. | `Selector::Named` builds one candidate set per lookup. `Caller::cancel` authorizes the target. `Scope`, `Tree` and `CancellationPlan` determine affected work. Dispatch persists the change before the registry signals selected claims. |
| Show | Classify a map, parse again in the selected path, assemble a summary by inserting JSON keys. | `SessionEnvelope::parse` chooses an immutable reader or the actor. Both pass the request to `session_read`. `session_summary` projects the latest state. `Reply::encode` serializes the record for the caller. |
| Publish to a session | Queue and idle steer constructed separate maps for the same send. | The [server](../../crates/host/src/server.rs) offers a live steer once. Idle steer and queue use the same typed send. An unknown publication target still falls through to the operation's validation. |

### Compatibility decisions

* The public `session_read_action` and `answer_session_read` accept maps
  for embedding callers. The server uses the parsed request directly.
  The private map entry point on Runtime remains only in test builds so
  malformed input can be exercised through the mailbox adapter.
* The session namespace and host projection callers still consume the
  JSON form of `session_status`. The typed version owns the projection.
  `JournalRead` supports local dispatch and remote readers. The worker
  callback lets tests substitute controlled outcomes.
* The host's re-exports remain the names downstream libraries use.
  `runtime_services` collects the scheduled, identity and lifecycle
  services. Implementations stay at their owning crate or module.
* Historical event names, idempotency keys and stored queue statuses
  remain unchanged. The projection translates them for display. A turn's
  completion and a session's readiness to join answer different questions.

## Restart and external effects

The actor can [retry a worker outcome](actor.md) while it retains the
outcome in memory. After process loss, recovery can use only durable
evidence. Follow [the lifecycle table](session-lifecycle.md) for cancellation
and joins. A remote call may have succeeded before its result was saved.

For a journaled external effect, check the
[recorded delivery semantics](../../crates/dispatch/src/dispatch/effect.rs)
before adding a retry. Reuse the provider key for `IdempotentWithKey`.
With `ConnectorDeduplicated` the connector must recognize a retry.
`AtLeastOnce` permits duplicates. An interrupted `UnsafeToRetry` operation
requires manual resolution. The [verification guide](../../tests/verification/README.md)
explains what the crash tests and models establish.
