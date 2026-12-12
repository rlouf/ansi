# Five changes to try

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
