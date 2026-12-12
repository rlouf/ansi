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
* [The session projection](../../crates/session/src/delegation.rs) owns the
  status vocabulary. The [join coordinator](../../crates/host/src/runtime/session_control/results.rs)
  observes only the latest child turn. SQLite transactions and queue
  fencing belong to [dispatch](../../crates/dispatch/src/sqlite).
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
