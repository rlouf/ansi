# Changing ansi

For a first change, trace `ansi cancel --cascade tests` through the table
below. Run `cargo test --locked -p ansi-host --lib childless_cancel_scope_and_rebuild`
from the checkout. It parks a session on a real SQLite store with scripted
workers, cancels it, rebuilds the projections and checks the surviving resources.
No provider or VM is needed.

Try [seven contributor recipes](recipes.md) for focused changes to a provider,
the CLI, a session action, the namespace, a plugin, a projection or the
journal vocabulary.

Use [runtime ownership](ownership.md) for the call paths, [the actor loop](actor.md)
for command ordering and [session lifecycle](session-lifecycle.md) for
cancellation, resumption and restart. The [namespace reference](../../spec/namespace-v1.md)
covers the files clients read. The [verification guide](../../tests/verification/README.md)
explains the bounds of the tests and formal models.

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

## Local test loop

Use the stable Rust toolchain (workspace minimum 1.91) with rustfmt and
Clippy, a C compiler, CMake, Git and Bash. Use Python 3.10+ for the SDK.
Run `cargo fetch --locked` once with network access before setting
`CARGO_NET_OFFLINE=true`. No provider keys or VM setup are needed for the
scripted tests. From a clean checkout run `scripts/dev demo`. Look for
passing deadline and cancellation cases. The temporary databases go away
when the tests exit.

| Command | Underlying check |
| --- | --- |
| `scripts/dev demo` | `cargo test --locked -p ansi-host --lib runtime::tests::script::scripted_ -- --nocapture` |
| `scripts/dev runtime tests::parking` | `cargo test --locked -p ansi-host --lib runtime::tests::parking`. Omit the filter for the full runtime. |
| `scripts/dev scenarios` | Twelve deterministic schedules. Use the printed test and order to reproduce a failure. |
| `scripts/dev unit` | `cargo test --locked -p ansi-session -p ansi-agent -p ansi-dispatch --lib` |
| `scripts/dev protocol` | `cargo build --locked`, then `ANSI_TEST_PYTHON_SDK=1 cargo test --locked -p ansi-cli --test namespace` and Python unittest discovery under sdk/python. |
| `scripts/dev check` | `cargo fmt --all -- --check`, the dependency graph check and the workspace Clippy command in CI. |
| `scripts/dev integration` | All workspace targets with `ANSI_TEST_PYTHON_SDK=1`. The bounded schedules run separately with tracing, using the same workspace build. Install zsh too. |

The protocol tests bind loopback sockets. If a binary is missing, build the
default workspace members together. For a failed script, replay its test
name with `cargo test -p ansi-host --lib NAME -- --nocapture`. Keep the
claim trace in the issue. Run `cargo test --workspace --doc --locked`
separately. Live provider and real VM exercises require the additional
configuration described in the [README](../../README.md).

## Documentation discovery

After changing a public command, API or example, follow the
[Context7 guide](context7.md) to refresh the library and verify what
coding agents retrieve.

## Homebrew releases

After publishing the assets for a stable `vX.Y.Z` release, the
[Release workflow](../../.github/workflows/release.yml) starts
[Update ansi](https://github.com/rlouf/homebrew-tap/actions/workflows/update.yml)
in the tap. The tap verifies the latest release, tests the upgrade on Apple
Silicon and publishes the formula.

Store a fine-grained GitHub token as the `TAP_REPOSITORY_TOKEN` Actions secret
in `rlouf/ansi`. Select only `rlouf/homebrew-tap` and grant **Actions** read
and write access. The tap uses its own workflow token to commit the formula.

If the trigger fails, retry just **Trigger Homebrew update**. If the tap
fails, fix the cause and run **Update ansi** on `main` in the tap. Both
paths reuse the published release assets.

## Python SDK releases

The [Python package workflow](../../.github/workflows/publish-python.yml)
publishes `ansi-runtime` independently of the Rust binaries. PyPI must trust
the GitHub owner `rlouf`, repository `ansi`, workflow `publish-python.yml` and
environment `pypi`. For the first release, register a
[pending publisher](https://pypi.org/manage/account/publishing/) for
`ansi-runtime`. Restrict the GitHub environment to the `main` branch.
Only the publish job requests a short-lived token.

1. Choose an unused version in [pyproject.toml](../../sdk/python/pyproject.toml).
   Check the [SDK README](../../sdk/python/README.md), which PyPI displays.
   The pull request builds both distributions and tests each against a local
   runtime on Python 3.10 and 3.14.
2. After merge, run **Python package** on `main` with that exact version.
   For example, use `gh workflow run publish-python.yml --ref main -f version=0.1.0`
   for the first release. The publish job uploads the tested files.
3. Wait for **verify** before recommending the install command. It fetches
   both formats from PyPI, checks their hashes and repeats the tests in
   fresh environments. If verification fails after upload, retry that job.
   A changed distribution needs a new version.

To repeat the package tests from the repository root, install `build` and
`twine` in a virtual environment and run the following commands. The check
downloads a checksum-pinned Linux x86-64 release. Set `ANSI_TEST_CLI` to an
existing `ansi` binary to test another runtime or platform.

```sh
python -m build sdk/python
python -m twine check --strict sdk/python/dist/*
scripts/check-python-package 0.1.0
```
