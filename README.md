# harness

`harness` is a Rust runtime for coding agents.

Its main idea is simple:

> The runtime keeps authoritative knowledge of the workspace. The model sees a
> smaller view for reasoning. That knowledge defines everything semantically
> valid, and a stateful policy may select the subset available on the next turn.

The model does not need to rediscover facts that the environment already
knows. It also cannot turn a guess into an executable action.

## Why this matters

Most coding-agent harnesses give the model a fixed set of tools with broad
string arguments:

```text
read(path: String)
run_tests(names: Vec<String>)
edit(path: String, search: String, replacement: String)
```

The model must remember which paths exist, which tests are real, and which file
revision it read. Mistakes are discovered only after a tool call fails.

This harness keeps those facts as typed runtime state:

```text
read(file: FileRef)
run_tests(tests: Vec<TestRef>)
edit(
    file: FileRef,
    base_revision: Revision,
    search: String,
    replacement: String,
)
```

Rust defines the shape of each action. The current workspace state defines the
valid values on every turn; policy may only narrow them further.

For example:

```text
FileRef
  ∈ files that currently exist

TestRef
  ∈ tests discovered by the workspace

Edit.base_revision
  = the exact revision previously read

Edit.search
  ∈ unique, non-empty substrings of that file snapshot
```

## Architecture

```text
ACTUAL WORLD
  repository, filesystem, tests, diagnostics
        │ typed observations
        ▼
KNOWLEDGE STATE
  facts established by the runtime
        └──► semantic ActionContract
                    + KnowledgeState + PolicyState
                         │
                         ▼
                  AgentPolicy::plan
                    ├──► ModelProfile
                    └──► ActionSpaceRefinement

semantic ActionContract + ActionSpaceRefinement
                         │
                         ▼
                 resolve intersection
                         │
                         ▼
               EffectiveActionContract

KnowledgeState + ModelProfile ──► ModelContext
EffectiveActionContract + ModelProfile ──► compiled surface

ModelContext + compiled surface ──► MODEL ──► Action
Action + EffectiveActionContract ──► validator ──► EXECUTOR
                                                        │
                                                        └──► typed observation
                                                               │
                                                               └──► KNOWLEDGE STATE
```

Authoritative knowledge serves two different purposes:

- `ModelContext` is a concise view used for reasoning.
- The semantic `ActionContract` is the complete set of actions and values that
  are valid now.

An `AgentPolicy` may narrow that semantic space for one turn by hiding tools,
restricting argument domains, or requiring an exact test set. It also selects
the model-facing profile before context projection. Refinement resolution
materializes one normalized `EffectiveActionContract`; both the model surface
and the post-generation validator consume that same object. A policy cannot
create a tool, reference, revision, permission, or other semantic capability.

They do not need to contain the same information. The harness may know 10,000
file references while showing the model a five-line repository summary. All
10,000 files can still remain valid `Read` targets.

Prompt text is never authoritative. Mentioning `file_999` does not create a
`FileRef`. Hiding a file from the prompt does not remove it from the action
contract.

## One turn

Each iteration is deliberately small:

```text
1. Observe cheap workspace state.
2. Reduce typed observations into KnowledgeState.
3. Build the current semantic ActionContract.
4. Ask the AgentPolicy for a profile and ActionSpaceRefinement.
5. Validate the refinement and resolve an EffectiveActionContract.
6. Project model context using the selected profile.
7. Compile the effective contract into the model-facing action surface.
8. Ask the model for exactly one action.
9. Lower and defensively validate a canonical typed Action.
10. Execute it and reduce the typed result into KnowledgeState.
11. Update policy state from the typed outcome.
```

All external changes pass through the executor. Model prose cannot change the
workspace. Policy transitions observe outcomes rather than merely selected
actions, so a rejected or stale edit does not count as a successful edit.

## Example trajectory

```text
Ambient observation
  src/retry.rs exists at revision R1
  tests/retry.rs::retry_passes is a known TestRef
        ↓
Read(src/retry.rs)
  returns the exact snapshot at R1
        ↓
Edit(src/retry.rs, base_revision=R1, ...)
  is available because the model read the current revision
  produces workspace revision W2
        ↓
RunTests([retry_passes])
  records passing evidence for W2
        ↓
Finish(Fixed)
  is available because passing evidence matches W2
```

Without additional policy constraints, the available actions follow from
current semantic preconditions. A stateful policy can further require the next
model-selected action—for example, after a successful edit it can expose only
`RunTests` with an exact required test set. V0 does not execute that action on
the model's behalf.

## Ambient and lazy knowledge

The harness learns through both ambient observation and explicit actions.

Ambient observations capture cheap facts the runtime already has:

- workspace identity and revision;
- files that currently exist;
- current file revisions;
- edit policy;
- discovered tests.

Lazy actions collect information that is more expensive:

- file contents;
- search results;
- test results;
- runtime values and diagnostics supplied by environment adapters.

This means the model does not need to spend a turn calling `ls` before it can
read a file.

## Canonical actions and model profiles

The executor receives the same canonical Rust action regardless of the syntax
preferred by a model:

```rust
enum Action {
    Read(Read),
    Search(Search),
    Edit(Edit),
    RunTests(RunTests),
    Finish(Finish),
}
```

A structured-tool profile may expose:

```json
{"tool":"run_tests","arguments":{"tests":["test_17"]}}
```

A shell-oriented profile may expose:

```text
pytest tests/retry.rs::retry_passes
```

Both lower to the same semantic action:

```text
RunTests { tests: [TestRef(17)] }
```

The policy selects a profile before context is projected for the turn.
Profiles control what the model sees and speaks. They do not change what an
action means, update authoritative knowledge, or execute side effects.

## OpenAI-compatible models

`OpenAiChatCompletionsModel` connects the harness to any compatible
`/v1/chat/completions` server. It derives the native function definitions for
each request from that turn's `EffectiveActionContract` and requires one
function call per turn. Disabled tools are omitted; representable argument
domains and bounds are narrowed in their schemas.

The provider call is preserved before the harness trusts it:

```text
OpenAI tool_call
  { name: "read", arguments: { file: "src/retry.rs" } }
        ↓
SurfaceCall
  exact provider name, argument JSON, and call ID
        ↓
exact-turn CompiledModelSurface
  resolves "src/retry.rs" only against the current EffectiveActionContract
        ↓
Action::Read { file: FileRef(7) }
        ↓
Executor
```

The HTTP adapter cannot create a `FileRef` or `TestRef`. A plausible but
unknown path is rejected during surface lowering and never reaches the
executor.

The unconstrained compiler is still a no-token-mask baseline, but its provider
schema presents the effective per-turn action space rather than five static,
broad tools. Constraints that the provider schema cannot express remain
enforced by exact-turn lowering and defensive validation. Future static and
dynamic compilers use the same normalized contract and fail explicitly when
they cannot represent a constraint.

The adapter accepts an API base URL, a model identifier, and an optional bearer
token. For the local Qwen server used during development:

```text
base URL: http://127.0.0.1:8080/v1
model:    mlx-community/Qwen3.8-27B-4bit
```

Run the ignored live smoke test with:

```bash
HARNESS_OPENAI_BASE_URL=http://127.0.0.1:8080/v1 \
HARNESS_OPENAI_MODEL=mlx-community/Qwen3.8-27B-4bit \
cargo test --test harness local_qwen_openai_adapter_smoke_test \
  --locked -- --ignored --exact
```

## Run the harness

Run the agent from the repository you want it to work on. The current working
directory is the workspace, so there is no separate `--repo` option:

```bash
cd /path/to/repository
cargo run --manifest-path /path/to/harness/Cargo.toml --locked -- run \
  --task "Inspect the project and make the requested change." \
  --base-url http://127.0.0.1:8080/v1 \
  --model mlx-community/Qwen3.8-27B-4bit \
  --max-turns 20
```

Use an explicit environment-variable name when the endpoint requires a bearer
token:

```bash
cargo run --manifest-path /path/to/harness/Cargo.toml --locked -- run \
  --task "Inspect the project and make the requested change." \
  --base-url https://example.com/v1 \
  --model example-model \
  --bearer-token-env OPENAI_API_KEY
```

The CLI exposes every ordinary observed workspace file to `Read`. A file enters
the `Edit` domain only after its current revision has been read. Edits still use
an exact base revision and a unique search span, and the executor rechecks the
file immediately before writing.

The packaged CLI uses a fixed-profile, inherit-all policy. V0 adds no
`--policy` flag or dynamic policy-loading path. A custom Rust policy can link
the same CLI entry point into its own binary:

```rust
use std::process::ExitCode;

use harness::harness::InheritAllPolicy;

fn main() -> ExitCode {
    harness::run_cli(InheritAllPolicy::new)
}
```

Replace `InheritAllPolicy::new` with a function that accepts the supplied
`ModelProfile` and returns the custom policy. See
[`docs/linked-policy-cli.md`](docs/linked-policy-cli.md) for a short guide.

Progress is written to stderr. The final status, summary, and number of turns
are written to stdout. Exit code `0` means `fixed` or `no_change_required`, `1`
means the run failed, and `2` means the model reported `blocked` or exhausted
the turn budget.

The local Qwen configuration above completed a real two-turn smoke task: it
read `Cargo.toml`, confirmed that `clap` and `ureq` were present, and finished
with `no_change_required` without editing the repository.

## State-refined agent policies

The semantic contract is rebuilt from current knowledge on every turn. A Rust
`AgentPolicy` returns a per-turn `ActionSpaceRefinement` and model profile.
Refinement can only narrow semantic validity:

- preserve or hide a canonical tool;
- restrict files, tests, finish statuses, and finite string values;
- set string-length or test-cardinality bounds;
- require an exact, unique test set.

The runtime validates and intersects those constraints once. Empty or invalid
refinements fail closed rather than falling back to the semantic contract. The
normalized `EffectiveActionContract` then drives compilation, provider-visible
tools, lowering, and defensive validation.

This supports dependent constraints such as:

```text
choose Edit.file = file_7
        ↓
Edit.base_revision is fixed to revision R12
        ↓
Edit.search is restricted to valid spans from file_7@R12
```

The contract is semantic and model-independent. Policy state is separate from
`KnowledgeState`: knowledge records authoritative facts, while policy state
records control intent such as whether tests are due. The policy-selected
profile decides how the effective contract is represented in JSON tools, typed
shell syntax, or another implemented model-facing language.

## Stale-world safety

Generation-time constraints do not remove execution-time race conditions.

```text
contract compiled against R12
        ↓
model selects an edit against R12
        ↓
another process changes the file to R13
        ↓
executor rejects the edit as stale
        ↓
typed stale observation updates KnowledgeState
        ↓
next turn is compiled against R13
```

The executor never silently retries or changes the model's action.

Historical knowledge is preserved. A snapshot read at R12 remains a true
historical observation after the file changes, but it no longer makes an edit
against R12 valid.

Passing test evidence is also tied to a workspace revision. Tests that passed
for W2 do not prove that W3 is correct.

## Traces

Each turn records enough typed information to explain what happened:

- workspace identity and revision;
- policy identity and canonical state checkpoint before the turn;
- semantic action contract, policy plan, and refinement resolution;
- exact model context and digest;
- model profile and constraint mode;
- raw model output;
- lowered canonical action;
- typed observation or failure;
- policy event and either the state-after checkpoint or transition failure;
- resulting workspace revision.

This lets evaluations distinguish between:

- a wrong but valid model choice;
- invalid output blocked by the contract;
- stale-world rejection;
- executor failure;
- compiler failure;
- successful completion.

V0 replay is deliberately scoped to policy determinism. Given the recorded
episode, turn checkpoint, state, and typed event, a caller-supplied linked
policy can be checked for the same plan and transition. Replay does not rerun
workspace side effects, provider calls, or model sampling, and does not claim
that the world or model is deterministic.

## Code map

- `src/types.rs`, `src/actions.rs`, and `src/observations.rs` define the typed
  machine.
- `src/knowledge.rs` owns authoritative state reduction.
- `src/context.rs` builds the lossy model projection.
- `src/contract.rs` derives semantic domains and resolves policy refinements
  into normalized effective contracts.
- `src/model.rs` defines model profiles, action surfaces, and the
  OpenAI-compatible model adapter.
- `src/compiler.rs` connects normalized effective contracts to decoding
  constraints and exact-turn lowering.
- `src/workspace.rs` and `src/executor.rs` own world access and side effects.
- `src/harness.rs` owns the policy lifecycle, runs the one-action loop, records
  staged policy traces, and verifies policy replay checkpoints.

The detailed policy and model-profile design is in
[`docs/typed-shell.md`](docs/typed-shell.md).

## Development

```bash
cargo test --all-targets --locked
cargo test --doc --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
uvx pre-commit run --all-files
```
