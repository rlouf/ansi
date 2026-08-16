# harness

`harness` is a Rust runtime for coding agents.

Its main idea is simple:

> The runtime keeps authoritative knowledge of the workspace. The model sees a
> smaller view for reasoning. The same knowledge defines exactly which actions
> the model can take next.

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

Rust defines the shape of each action. The current workspace state narrows the
valid values on every turn.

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
                       │
                       │ typed observations
                       ▼
KNOWLEDGE STATE
  facts established by the runtime
          │                         │
          │ lossy projection        │ exact runtime domains
          ▼                         ▼
MODEL CONTEXT                 ACTION CONTRACT
  what the model sees           what is valid now
          │                         │
          └──────────┬──────────────┘
                     ▼
             CONSTRAINT COMPILER
                     │
                     ▼
                   MODEL
                     │ one action
                     ▼
                  EXECUTOR
                     │ typed observation
                     └──────────────► KNOWLEDGE STATE
```

The two outputs of `KnowledgeState` serve different purposes:

- `ModelContext` is a concise view used for reasoning.
- `ActionContract` is the complete set of actions and values that are valid
  now.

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
3. Project the model context.
4. Build the current ActionContract.
5. Compile the contract for the selected model profile.
6. Ask the model for exactly one action.
7. Lower the model output into a canonical typed Action.
8. Validate and execute the action.
9. Reduce the typed result into KnowledgeState.
```

All external changes pass through the executor. Model prose cannot change the
workspace.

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

This is not a fixed workflow. The available actions follow from current
preconditions. The model can read another file, search again, or run more tests
at any point where those actions are valid.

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

Profiles control what the model sees and speaks. They do not change what an
action means, update authoritative knowledge, or execute side effects.

## OpenAI-compatible models

`OpenAiChatCompletionsModel` connects the harness to any compatible
`/v1/chat/completions` server. It sends the five canonical actions as native
function definitions and requires one function call per turn.

The provider call is preserved before the harness trusts it:

```text
OpenAI tool_call
  { name: "read", arguments: { file: "src/retry.rs" } }
        ↓
SurfaceCall
  exact provider name, argument JSON, and call ID
        ↓
exact-turn CompiledModelSurface
  resolves "src/retry.rs" only against the current ActionContract
        ↓
Action::Read { file: FileRef(7) }
        ↓
Executor
```

The HTTP adapter cannot create a `FileRef` or `TestRef`. A plausible but
unknown path is rejected during surface lowering and never reaches the
executor.

The vanilla and constrained conditions share this path. Vanilla exposes broad
string schemas and performs runtime-domain validation after generation. A
dynamic compiler narrows those same human-readable values during generation.
Both produce the same `SurfaceCall`, canonical `Action`, typed observation, and
trace.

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

Progress is written to stderr. The final status, summary, and number of turns
are written to stdout. Exit code `0` means `fixed` or `no_change_required`, `1`
means the run failed, and `2` means the model reported `blocked` or exhausted
the turn budget.

The local Qwen configuration above completed a real two-turn smoke task: it
read `Cargo.toml`, confirmed that `clap` and `ureq` were present, and finished
with `no_change_required` without editing the repository.

## Stateful constraints

The action contract is rebuilt from current knowledge on every turn. The
constraint compiler turns that contract into the model's exact next-action
space.

This supports dependent constraints such as:

```text
choose Edit.file = file_7
        ↓
Edit.base_revision is fixed to revision R12
        ↓
Edit.search is restricted to valid spans from file_7@R12
```

The contract is semantic and model-independent. A profile decides how the
contract is represented in JSON tools, typed shell syntax, or another
model-facing language.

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
- exact model context and digest;
- semantic action contract;
- model profile and constraint mode;
- raw model output;
- lowered canonical action;
- typed observation or failure;
- resulting workspace revision.

This lets evaluations distinguish between:

- a wrong but valid model choice;
- invalid output blocked by the contract;
- stale-world rejection;
- executor failure;
- compiler failure;
- successful completion.

## Code map

- `src/types.rs`, `src/actions.rs`, and `src/observations.rs` define the typed
  machine.
- `src/knowledge.rs` owns authoritative state reduction.
- `src/context.rs` builds the lossy model projection.
- `src/contract.rs` derives the valid action space.
- `src/model.rs` defines model profiles, action surfaces, and the
  OpenAI-compatible model adapter.
- `src/compiler.rs` connects semantic contracts to decoding constraints.
- `src/workspace.rs` and `src/executor.rs` own world access and side effects.
- `src/harness.rs` runs the one-action loop and records traces.

The detailed model-profile design is in
[`docs/typed-shell.md`](docs/typed-shell.md).

## Development

```bash
cargo test --all-targets --locked
cargo test --doc --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
uvx pre-commit run --all-files
```
