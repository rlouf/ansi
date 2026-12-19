# Seven changes to try

Start in the repository root with the [local prerequisites](README.md#local-test-loop).
Run `cargo build --locked` before the CLI, namespace and plugin examples so
the companion binaries are available. Each command below selects one
existing test. Check that the summary says one passed, then extend that
test or add a case beside it for your change.

## Adapt a provider request

Trace a chat request through [the adapter](../../crates/agent/src/model/chat_completions.rs).
Add an input and expected wire object to [the model vectors](../../spec/vectors/agent/models.json).
[The vector test](../../crates/agent/src/model/vector_tests.rs) compares
the entire object without contacting a provider.

```sh
cargo test --locked -p ansi-agent --lib chat_completion_requests_match_python_vectors
```

Check omitted fields as well as explicit defaults. For a streaming change,
also exercise fragmented events, tool calls and errors in the decoder.
Keep credentials out of recorded examples.

## Add a CLI command

Declare the arguments in [args.rs](../../src/cli/args.rs) and follow
[CLI dispatch](../../src/cli/mod.rs) to the client call. For operations
that require the runtime executable, see [runtime operations](../../crates/ansi/src/cli/ops).
Check help and flag combinations in the parser tests in [args.rs](../../src/cli/args.rs).
Keep a [binary check](../../tests/cli.rs) for process exit and output streams.

```sh
cargo test --locked -p ansi-cli --lib cli::args::tests
cargo test --locked -p ansi-cli --test cli help_exits_successfully_on_stdout
```

Check that help advertises the command at the intended level and flags
stay in scope. Test the exit code, stdout and stderr separately. Keep
the standalone CLI build free of host dependencies.

## Add a session action

Start with [the request and envelope](../../crates/session/src/session_request.rs).
Add a request, reply and expected control path to [the shared examples](../../spec/vectors/namespace/sessions.json).
Review [caller policy](../../crates/host/src/runtime/session_control/policy.rs),
[reply encoding](../../crates/host/src/runtime/session_control/reply.rs) and
the [lifecycle rules](session-lifecycle.md) before choosing a handler.

```sh
cargo test --locked -p ansi-session --lib every_action_round_trips_and_maps_to_ctl
```

The test checks the action count, round trip and control mapping. Update
the count deliberately. Cover a denied caller and a retry. Route writes
through the actor. Run `scripts/dev protocol` to check the live service and
Python client alongside the Rust examples.

## Expose a namespace resource

Find the containing directory in [the server](../../crates/host/src/server/agents).
Follow [session files](../../crates/host/src/server/agents/session.rs) or
[streams](../../crates/host/src/server/agents/streams.rs) for the appropriate
read behavior. Update the [namespace specification](../../spec/namespace-v1.md)
and [expected tree](../../spec/vectors/namespace/tree.json) together.

```sh
cargo test --locked -p ansi-cli --test namespace the_served_namespace_matches_its_specification
```

[The walk](../../tests/namespace.rs) compares a running server with the
declared tree, including session and turn entries. Test permissions, empty
reads and offsets for the new resource. Preserve existing paths and wire
shapes. An incompatible change needs a contract version decision.

## Expose a plugin command

Follow [plugin mounts](../../crates/host/src/plugins/mounts.rs) to
[the host service](../../crates/host/src/plugins/service.rs) and
[the plugin client](../../crates/plugin-client/src). Extend
[the fake service fixture](../../tests/host_plugin_service.rs) with the
command and its required grant.

```sh
cargo test --locked -p ansi-cli --test host_plugin_service only_granted_plugins_appear_on_the_path
```

The shell must fail to invoke an ungranted command. Add a positive case
with the narrowest grant and a case after lease release. Check that
credentials stay in the host and that a recorded call can be read after
restart. See [runtime ownership](ownership.md#restart-and-external-effects) for delivery guarantees.

## Change a projection

A projection is a table that Dispatch derives from the journal. Change the
table in [the schema](../../crates/dispatch/src/sqlite/schema.rs) and the
replay that fills it in [projection.rs](../../crates/dispatch/src/sqlite/projection.rs),
and raise `PROJECTION_EPOCH` in the schema. Leave the journal tables and
`BASE_EPOCH` as they are: a release refuses a store with another base epoch.

```sh
cargo test --locked -p ansi-dispatch --test runtime a_store_goes_to_a_newer_layout_and_back_with_the_same_projections
```

A release rebuilds the projections from the journal when their epoch differs
from its own, whether the epoch is older or newer. So a change of projection
needs no migration, and a person can go back to the release before with
`ansi runtime restart --previous`. Check both directions: the new release on
a store of the old one, and the old release on a store of the new one. A
table of the new release that references a projection table is dropped by the
old release before its rebuild. Keep everything that a rebuild needs in the
journal. `ansi runtime restart --check` then says that the projections are
built again and that the way back is possible. Run `scripts/dev scenarios`
for the [release change schedules](../../tests/verification/README.md#runtime-regression-schedules).

## Add a journal event type

Add the type to [the vocabulary](../../spec/journal-v0.md#appendix-ansi-event-vocabulary)
with its owner and its payload, and append it through the owner's adapter.
Then decide whether the journal level changes, with [the rule](../../spec/journal-v0.md#turn-and-run-lifecycle-owned-by-dispatch)
and its two examples. A type that an older release can skip keeps the level.
A type that must feed a projection of an older release, or a changed meaning
of a field that a projection reads, raises `JOURNAL_LEVEL` in
[release.rs](../../crates/dispatch/src/sqlite/release.rs).

```sh
cargo test --locked -p ansi-dispatch --test runtime a_store_above_the_journal_level_of_the_release_is_refused_unchanged
```

A higher level has a cost for every person who upgrades. An older release
refuses the store from then on, so `ansi runtime restart --previous` cannot go
back, and ansi keeps no copy of the journal from before the change. Prefer a
type that an older release can skip. The first release that raises the level
must also bring the way back: a snapshot of the journal before the change, and
a return to it. When the level must go up, say so in the release notes, and
test the refusal with the release at the lower level.
