# harness

`harness` is a small Rust runtime for testing one coding-agent idea:

> The runtime should keep authoritative, typed knowledge of the workspace. The
> model should see only the smaller view it needs for reasoning. The same
> knowledge should determine which actions are valid on each turn.

The model chooses one typed action. Only the executor can change the world.

This is a research bootstrap, not a production coding agent. There is no real
model adapter, token-level constraint integration, arbitrary shell, CLI, or TUI
yet.

## The problem we are testing

A traditional agent harness often sends the model a fixed list of tools. Tool
arguments are usually broad strings such as a path, test name, revision, or
shell command. The model must remember which values are real and current.

This harness keeps those facts in runtime state instead:

| Model sees | Harness knows |
| --- | --- |
| A short repository summary | Every observed file reference and current revision |
| A rendered read or test result | The exact typed snapshot or test result |
| One model-facing action syntax | The complete set of valid actions for this turn |

Prompt text is not authority. Mentioning `file_999` does not create a valid
`FileRef`. Hiding a known path from the prompt does not remove that file from
the valid read domain.

## A concrete example

```text
Ambient workspace observation
  knows src/retry.rs and tests/retry.rs exist
  knows retry_passes is a real TestRef
        ↓
Read(src/retry.rs)
  returns FileSnapshot(file_7, revision R1, content)
        ↓
Edit(file_7, base_revision R1, search "false", replacement "true")
  is valid only while R1 is still current
        ↓
RunTests([retry_passes])
  records passing evidence for workspace revision W2
        ↓
Finish(Fixed)
  is valid because the passing evidence matches W2
```

The model does not need to spend a turn running `ls`. The contract also gives a
constraint compiler the exact current revision and test identifiers it may
allow. That generation-time enforcement is not integrated yet; today the
harness rejects invalid values after generation. If the file changes before
execution, the executor returns a typed stale-revision result. The harness then
refreshes its knowledge and builds a new action contract.

This is not a fixed `Read -> Edit -> Test -> Finish` workflow. The contract is
rebuilt from preconditions. The model can read more files, search again, or run
more tests whenever those actions remain valid.

## Architecture

```text
Workspace
   │ typed ambient and action observations
   ▼
KnowledgeState
   ├── project_context(...) ──► ModelContext
   │                             small, model-visible view
   │
   └── build_action_contract ─► ActionContract
                                 complete valid domains
                                        │
                           model-facing surface + model
                                        │ one canonical Action
                                        ▼
                                    Executor
                                        │ typed Observation
                                        └──────────────► KnowledgeState
```

The important boundary is between `ModelContext` and `ActionContract`:

- `ModelContext` is evidence presented to the model for reasoning. It is
  deliberately incomplete.
- `ActionContract` is derived independently from `KnowledgeState`. It contains
  the exact values that are valid now.
- `Action` and `Observation` are typed Rust values, not generic string output.
- Every external effect passes through the executor and is checked again just
  before execution.

The model produces exactly one canonical action per iteration.

## Model-facing action styles

The internal action stays the same even when models prefer different syntax.
Two in-memory profiles are implemented:

| Profile | Read, Search, RunTests | Edit, Finish |
| --- | --- | --- |
| `StructuredJson` | Tagged JSON | Tagged JSON |
| `HybridTypedShell` | `cat`, `rg`, and `pytest`-shaped text | Tagged JSON |

The typed-shell form is a small command-shaped language. It is not Bash and it
never invokes a shell. Both profiles lower into the same `Action` enum and use
the same executor.

Profiles also select how much workspace context is visible (`None`,
`TopLevel`, or `Full`), how many recent typed observations are shown, and
whether observations look like structured JSON or native command output.
These choices cannot change the action contract.

## Generation constraint modes

The compiler mode is separate from the model profile:

| Mode | Current status |
| --- | --- |
| `Unconstrained` | Implemented baseline. It applies no token-level constraint. Output still goes through exact-turn parsing, contract validation, and executor checks. |
| `Static` | Explicit stub. It returns `Unsupported` until a real decoder can enforce stable syntax and argument types. |
| `Dynamic` | Explicit .txt/dotlambda stub. It returns `Unsupported` until the real compiler API is integrated. |

Every trace records the requested mode. Compiler failures are recorded before
the model or executor runs. The harness also rejects a compiler artifact that
reports a different mode from the one requested.

`TestingConstraintCompiler` supports deterministic tests. It preserves the
exact turn surface but does not constrain model logits.

## What works today

- Typed actions for `Read`, `Search`, revision-aware `Edit`, `RunTests`, and
  explicit `Finish`.
- Typed observations and one deterministic reducer that updates
  `KnowledgeState`.
- Ambient file inventory and current revisions without reading every file.
- Runtime domains for readable files, runnable tests, editable snapshots, and
  evidence-gated `Finish(Fixed)`.
- Unique, non-empty edit search spans from the exact file snapshot that was
  read.
- An in-memory workspace with seeded tests and external-mutation support.
- A filesystem adapter for UTF-8 inventory, stable references, lazy reads,
  literal search, guarded edits, and stale-revision checks.
- Typed, bounded context blocks and trace-derived observation history.
- Exact in-memory traces containing context, contract, profile, constraint
  mode, model output, lowered action, typed result, and workspace revisions.
- Deterministic end-to-end and concurrency tests.

## What is still stubbed or deferred

| Real now | Not implemented yet |
| --- | --- |
| Authoritative state, reducer, and contracts | Real LLM/provider adapter |
| JSON and typed-shell parsing | Static or .txt token-level constraints |
| Defensive lowering and executor checks | Filesystem test discovery and execution |
| In-memory test outcomes | Arbitrary shell and sandboxing |
| Filesystem inventory, read, search, guarded edit | VS Code/editor integration and TUI |
| In-memory traces | Persistent trace format and evaluation runner |

“Native-like” observation output is deterministic rendering of typed results.
It is not captured `pytest` or shell stdout. The typed result remains the
authoritative value.

The filesystem adapter is not a hostile-filesystem sandbox or an operating
system compare-and-swap implementation. It is read-only by default, ignores
common generated directories, does not advertise symlinks, and edits only an
explicit allow-list of canonical relative paths.

## Try it

Run the Rust checks:

```bash
cargo test --all-targets --locked
cargo test --doc --locked
cargo clippy --all-targets --all-features --locked -- -D warnings
```

Run the focused end-to-end trajectory:

```bash
cargo test --test harness \
  scripted_harness_rebuilds_runtime_domains_until_fixed_finish_is_evidenced \
  -- --exact
```

The original Python bootstrap remains under `src/harness` as a temporary
behavior reference. It is not a compatibility target. Its tests run with:

```bash
uv run pytest
uv run pre-commit run --all-files
```

## Where to read the code

- `src/knowledge.rs`: the authoritative state and typed reducer boundary.
- `src/context.rs` and `src/contract.rs`: the lossy model view versus the
  complete executable domain.
- `src/model.rs` and `src/compiler.rs`: model-facing syntax, defensive
  lowering, and the unfinished decoder seam.
- `src/workspace.rs`, `src/executor.rs`, and `src/harness.rs`: world access,
  side effects, the one-action loop, and traces.
- `tests/harness.rs` and `tests/harness_failures.rs`: successful trajectories,
  stale-world races, and failure attribution.

For the deeper rationale behind model-specific action surfaces, see
[`docs/typed-shell.md`](docs/typed-shell.md).

## Next step

Select one concrete model endpoint and inspect its real decoding and constraint
API. Then connect the implemented unconstrained baseline to that model. Static
syntax and knowledge-derived constraints should be added only when the decoder
actually consumes them, so the experiment measures generation behavior rather
than differently named post-processing.
