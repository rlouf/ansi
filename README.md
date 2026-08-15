# harness

`harness` is a Rust bootstrap coding-agent runtime for experimenting with one
idea: the runtime keeps authoritative, typed knowledge of the world while the
model sees only a deliberately lossy projection of that knowledge.

This is not a complete coding agent. It is the smallest implementation that
makes the semantic boundaries executable and testable. There is intentionally
no TUI yet.

## Architecture

```text
Workspace
    │ ambient WorkspaceObserved
    ▼
reduce_knowledge ───────────────► KnowledgeState
                                      │
                         ┌────────────┴────────────┐
                         ▼                         ▼
              ContextConfig + trace        build_action_contract
                         │                         │
                         ▼                         │
                  project_context                   │
                         │                         │
                  ModelContext               ActionContract
                    (lossy)               (complete domains)
                                                   │
                              ModelProfile + ConstraintCompiler
                                                   │
                                     compiled model surface
                                                   │
                         ┌─────────────────────────┘
                         ▼
                    Model adapter
                         │ ModelGeneration
                         ├── trusted canonical test action
                         │
                         └── raw presentation + text + usage
                         ▼
             harness-owned exact-turn lowering
                         │ one canonical Action
                         ▼
                      Executor
                         │ typed Observation
                         └──────────────► reduce_knowledge
```

The model cannot create authority by mentioning a path, revision, or test in
text. References become actionable only when a workspace observation has
established them and the current `ActionContract` includes them.

`Action` and `Observation` form the canonical, model-independent internal DSL.
A resolved `ModelProfile` owns an independent context policy and maps every
`ActionKind` to exactly one implemented `ActionPresentation` while the semantic
contract stays unchanged. Profiles never execute actions or redefine their
semantics. Prompt and provider-specific result dimensions remain future
experiments. See
[the model-profile design](docs/typed-shell.md).

```text
ActionContract + ModelProfile
              │
              ▼
  exact-turn compiled surface
              │
              ▼
  presentation + model text
              │ lower with the same contract snapshot
              ▼
       canonical typed Action
```

The two V0 profiles use this exhaustive mapping:

| Profile | Read | Search | Edit | RunTests | Finish |
| --- | --- | --- | --- | --- | --- |
| `StructuredJson` | JSON | JSON | JSON | JSON | JSON |
| `HybridTypedShell` | shell | shell | JSON | shell | JSON |

Structured JSON is an experimental harness surface, not provider-native
function calling.

Rust defines the static action shape. The contract then refines the inhabitants
of those types for each model turn:

```text
FileRef                         {file_1, file_7, ...}
Revision for Edit(file_7)       one exact current revision
Edit.search                     one unique non-empty snapshot substring
TestRef                         discovered tests only
Finish(Fixed)                   current-revision passing evidence required
```

`FileId` and `TestId` are category-specific numeric newtypes. Their model-facing
serde representation is opaque (`file_7`, `test_3`), so a filename, test name,
or reference from another category cannot leak into a typed action by accident.

## Implemented

- A serde-tagged `Action` algebra for `Read`, `Search`, `Edit`, `RunTests`, and
  explicit `Finish`.
- Typed observations and a deterministic reducer as the only promotion path
  into `KnowledgeState`.
- Current file/test/revision domains plus historical read snapshots and
  revision-scoped test evidence.
- A typed-block `ModelContext` projection with `None`, bounded `TopLevel`, and
  `Full` workspace views plus explicit typed omission counts.
- A bounded recent-observation window derived from the ordered trace rather
  than reconstructed from authoritative maps. Typed observations render as
  tagged JSON or deterministic native-like text without becoming authority;
  ambient workspace observations are summarized rather than expanding hidden
  file and test domains.
- A semantic `ActionContract` rebuilt from authoritative state every turn.
- A minimal resolved `ModelProfile` containing stable identity, a closed
  `ContextConfig`, and an explicit `StructuredJson` or `HybridTypedShell`
  action-surface choice.
- A closed `ActionKind` discriminator and total per-profile
  `ActionPresentation` mapping for every canonical action.
- Profile-aware constraint compilation that owns the exact profile, semantic
  contract, and codecs used for one turn.
- Authoritative file-path and test-name labels in `ActionContract`, independent
  from the bounded model context.
- Unique exact-substring edit refinement and current-revision completion
  gating.
- A `TypedShellCodec` for canonical `cat FILE`, `rg QUERY`, and
  `pytest TEST...` model output. It owns the exact turn contract, rejects
  unknown or ambiguous labels, and never invokes a shell.
- A `StructuredJsonCodec` for the canonical serde-tagged form of all five
  actions, with exact-document and semantic-contract validation.
- An exhaustive `CompiledModelSurface`: structured profiles own the JSON codec;
  hybrid profiles own typed-shell and JSON codecs pinned to the same contract.
  Its single lowering boundary decodes the explicitly selected presentation,
  validates the action, and rejects profile/presentation mismatches.
- A provider-neutral `ModelOutput` carrying exact text, explicit presentation,
  and optional token usage. The harness lowers it through the compiled surface
  for that same turn; model adapters do not own semantic interpretation.
- An `InMemoryWorkspace` with stable references, ambient inventory, lazy reads
  and search, edits, seeded test outcomes, and external mutation.
- A `FilesystemWorkspace` with recursive UTF-8 inventory, stable opaque IDs,
  BLAKE3 file/workspace revisions, lazy reads and search, explicit edit
  allow-listing, and symlink/path checks.
- An executor that rechecks live revisions before side effects and returns a
  typed `StaleRevision` instead of silently retrying.
- A synchronous one-action `AgentHarness` loop with ambient refresh at the
  beginning of every iteration. Context history is scoped by every observed
  workspace identity transition, including transitions on compilation-failure
  paths that do not create a trace entry.
- Structured in-memory trace entries containing the complete resolved profile,
  exact typed model context plus digest, workspace identity, semantic contract,
  raw output and usage, lowered or trusted canonical action, typed
  lowering/model/contract/executor outcome, and before/after revisions.
- A scripted model and testing compiler for deterministic end-to-end tests.
  `ScriptedModel` is an explicit trusted canonical-action seam for semantic
  tests; its actions still pass defensive contract validation.
- A hybrid end-to-end test combining typed-shell `Read`/`RunTests` emissions
  with JSON `Edit`/`Finish` emissions. All five actions pass through the same
  exact-turn lowering boundary before execution.

The end-to-end test demonstrates:

```text
ambient inventory
    ↓
Read(src/retry.rs) at revision R1
    ↓
Edit(src/retry.rs, base_revision=R1)
    ↓
RunTests(test_retry) at workspace revision W2
    ↓
Finish(Fixed), enabled by passing evidence for W2
```

The concurrency tests separately cover an ambient refresh invalidating an old
snapshot and the harder race where the world changes after contract compilation
but before executor dispatch.

## Explicit stubs

`DotTxtConstraintCompiler` returns `CompilerError::Unsupported` because the
actual .txt/dotlambda compiler API has not been selected. It does not emulate
constrained decoding with prompt instructions.

There is no declarative profile loader or inheritance, profile digest, prompt
profile, provider-native result capture, real model adapter, provider-native
function calling, persistent trace format, timing capture, token-level
typed-shell constraint compiler, filesystem test discovery/execution, editor or
VS Code integration, shell execution, general permission system, async runtime,
or ratatui interface. Those boundaries remain decisions rather than invented
APIs.

## Filesystem boundary

`FilesystemWorkspace` is read-only by default. Construction accepts an explicit
list of canonical relative paths that may be edited. Ambient observation hashes
UTF-8 file bytes without retaining every file's content as a snapshot. Contents
become authoritative snapshots only through `read`.

`.git`, `.venv`, `.pytest_cache`, and `__pycache__` directories are ignored.
Symlinks and non-UTF-8 files are not advertised. References resolve through the
workspace's own ID registry rather than model-supplied paths.

Revision checks exist in both the executor and `apply_edit`. They detect normal
external mutation but are not an OS-level compare-and-swap or a hostile
filesystem sandbox.

## Important Rust modules

- `types.rs`, `actions.rs`, and `observations.rs` define the closed typed values.
- `knowledge.rs` owns authoritative state reduction.
- `context.rs` and `contract.rs` derive deliberately different views.
- `workspace.rs` and `executor.rs` own world access and side effects.
- `compiler.rs` and `model.rs` define model-integration seams.
- `harness.rs` owns orchestration and structured trajectory tracing.

## Development

The Rust crate uses edition 2024 and the stable toolchain:

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets --all-features -- -D warnings
cargo doc --no-deps
```

GitHub Actions runs formatting, all-target tests, and Clippy on every push and
pull request. Compiler and Clippy warnings fail CI, and the workflow uses
`Cargo.lock` for reproducible dependency resolution.

The original Python implementation remains temporarily under `src/harness` as
a behavior reference while the Rust replacement is reviewed. It is not a
compatibility target. Its existing tests still run with:

```bash
uv run pytest
uv run pre-commit run --all-files
```
