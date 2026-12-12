# Changing ansi

For a first change, trace `ansi cancel --cascade tests` through the table
below. Run `cargo test --locked -p ansi-host --lib childless_cancel_scope_and_rebuild`
from the checkout. It parks a session on a real SQLite store with scripted
workers, cancels it, rebuilds the projections and checks the surviving resources.
No provider or VM is needed.

## Find the owner

| Change | Entry point | Check first |
| --- | --- | --- |
| CLI argument or terminal output | [CLI](../../src/cli), [UI](../../crates/ui/src) | [CLI tests](../../tests/cli.rs) |
| Client request, editor or transport | [remote](../../crates/remote/src), [client](../../crates/client/src), [transport](../../crates/transport/src) | [ACP](../../tests/acp.rs) |
| Wire record or transcript | [protocol](../../crates/protocol/src) | [contracts](../../spec/README.md) |
| Session action or journal projection | [session](../../crates/session/src) | [request tests](../../crates/session/src/session_request.rs) |
| A resource visible to an agent | [server](../../crates/host/src/server) | [live namespace walk](../../tests/namespace.rs) |
| Caller, tree limits or cancellation | [session control](../../crates/host/src/runtime/session_control.rs) | [lifecycle table](session-lifecycle.md) |
| Timers, scheduling and workers | [actor](../../crates/host/src/runtime/actor.rs) | [runtime tests](../../crates/host/src/runtime/tests) |
| Leases, locks and atomic writes | [dispatch](../../crates/dispatch/src/sqlite) | [dispatch tests](../../crates/dispatch/tests) |
| Event identity and retained bytes | [journal](../../crates/journal/src), [substrate](../../crates/substrate/src) | [vectors](../../spec/vectors) |
| Model steps or provider format | [agent](../../crates/agent/src/runner.rs) | [model vectors](../../crates/agent/src/model/vector_tests.rs) |
| Tool grants, credentials or plugin calls | [host plugins](../../crates/host/src/plugins), [plugin client](../../crates/plugin-client/src) | [plugin tests](../../tests/host_plugin_service.rs) |

## Four paths through the code

* **Submit a prompt.** The CLI and ACP use the remote client. The session
  control handler pins the project revision and asks dispatch to queue a
  message. The actor claims work, a worker calls the agent, and the actor
  persists the outcome. See [the full walkthrough](../../ARCHITECTURE.md).
* **Read status.** A validated list or show can use a journal reader.
  The actor and reader share the same projection. Keep lightweight wire
  records in ansi-protocol. ansi-session also uses dispatch and manifest,
  so it cannot be a shortcut around the frontend dependency checks.
* **Cancel.** The transport establishes caller identity. The actor resolves
  the selector, checks access, decides scope and records intent through
  dispatch. The live worker receives a cooperative abort.
* **Restart.** Before claiming new work, the host reopens the store, finishes
  interrupted cancellations and closes open calls. Rebuilding SQLite views
  must preserve event identities. Never edit stored bytes to fit a new type.

## Vocabulary

| Term | Meaning |
| --- | --- |
| Agent, revision | A declared worker and the retained version of its project configuration. |
| Session, delegation | A conversation and the parent-child relationship created by admission. A transcript fork is a separate operation. |
| Turn, queue item | One submitted unit of work in a session and its durable scheduling record. |
| Attempt, run | One try at a queue item and its execution identity. Follow the stored request or attempt through `Projection::turn_run`. Do not infer identity from the turn number. |
| Claim, lease | The token authorizing a worker's writes and the time limit on that authority. A late result must pass the same checks as a timely one. |
| Effect, event | An operation with delivery guarantees and a recorded fact. A missing result does not prove that the effect never happened. |
| Wait, watch, mailbox | A condition for resumption, a standing subscription, and the pending messages for that session. Ending a turn can leave a wait active. |
| Projection | A view derived from journal facts. Historical `ansi.job.*` event names and `job-*` keys are persisted identities. Keep them stable. |
