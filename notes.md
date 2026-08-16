# Typed shell experiment implementation plan

## Current observations

- The Rust harness already has the stable semantic boundary we want to preserve: `Action` enters the executor and typed `Observation` values update `KnowledgeState`.
- `ActionContract` carries opaque references, but it does not yet carry the canonical model-facing labels needed to serialize those references as familiar paths and test identifiers.
- `ModelContext` is intentionally lossy. Complete file and test label domains must therefore remain in the contract rather than being copied into the prompt.
- The current `Model` trait returns `Action`. That is sufficient for the first experiment: a model adapter can own command generation and decoding while the harness continues to receive a typed action.
- The repository has no established `.txt`/dotlambda integration API. The real compiler remains a boundary until that API is known; prompt instructions must not masquerade as constrained decoding.
- The proposed surface and its safety boundaries are documented in `docs/typed-shell.md`.
- I requested the required second opinion from Claude Code, but the installed CLI reported that its usage credits were exhausted. No external recommendation was incorporated into this plan.

## Objective

Test whether a model can use a small, familiar command-shaped language while the harness retains typed actions, typed observations, authoritative runtime domains, and revision-aware execution.

The first slice supports only:

```text
cat FILE
rg QUERY
pytest TEST [TEST ...]
```

`Edit` and `Finish` remain structured actions. There is no arbitrary shell fallback.

## Behavior that must remain unchanged

- One model turn produces exactly one `Action`.
- The executor is the only boundary for external side effects.
- Workspace observations, not model text, establish valid files, revisions, and tests.
- Complete action domains can be larger than `ModelContext`.
- File edits still require a current, previously read snapshot and an exact base revision.
- Execution-time stale-revision checks remain mandatory even for actions accepted by the turn contract.
- Test evidence is tied to the workspace revision on which the tests ran.
- Unsupported or invalid command text never becomes a generic command execution request.

## Smallest stable interface

Keep `Action` and `Observation` as the harness API. Add only the information and conversion boundary needed for an alternative model surface:

1. Extend `ActionContract` with deterministic model-facing labels for readable files and runnable tests.
2. Add a small codec that converts between the supported canonical command strings and existing typed actions using one exact `ActionContract`.
3. Keep the current `Model::generate_action(...) -> Action` signature during the experiment. A concrete model adapter will generate constrained text and decode it before returning.
4. Leave `.txt` compilation behind `ConstraintCompiler`; do not implement a fake compiler.

The codec should initially live in an existing model/compiler module rather than creating a general command framework. If real `.txt` integration later establishes a clearer ownership boundary, move it then.

Tradeoff: the contract becomes slightly larger because it includes labels as well as opaque references. In return, it is self-contained and can compile or decode the full valid domain without leaking that domain into model context. This supports changing model syntax while leaving execution semantics unchanged.

## Phase 1: Put authoritative labels in the contract

Write tests first in the existing contract and context test modules:

- every readable `FileRef` has its current canonical relative-path label;
- every runnable `TestRef` has its canonical test label;
- the context projection remains concise and does not expose the complete label domain;
- duplicate or ambiguous model-facing labels are detected before decoding.

Then make the smallest `ActionContract` change needed to satisfy those tests. Prefer direct maps over a registry or vocabulary abstraction.

Verification:

- run the targeted contract/context tests;
- run the full Rust suite;
- update the design document if the concrete representation differs from the proposal;
- run pre-commit because documentation changed.

## Phase 2: Add a canonical typed-command codec

Write codec tests first for:

- `cat FILE` round-tripping to `Action::Read`;
- `rg QUERY` round-tripping to `Action::Search`;
- one or more pytest labels round-tripping to `Action::RunTests`;
- spaces and quotes in labels or queries;
- unknown files and tests;
- ambiguous labels;
- empty test selections;
- unsupported commands, operators, redirections, substitutions, and trailing tokens;
- decoding against the exact compiled-turn contract rather than newer knowledge.

Implement one canonical POSIX-like word representation. Do not execute it with a shell. Before adding a quoting/parser dependency, inspect whether an existing dependency provides the exact behavior; otherwise implement only the deliberately small grammar and document its accepted syntax.

The codec should return typed errors that distinguish invalid syntax, unsupported commands, unknown references, ambiguous references, and contract violations.

Verification:

- run the codec tests first;
- run the contract and executor tests to prove semantic validation and stale checks are unchanged;
- run the full suite and configured lint/format gates.

## Phase 3: Prove the hybrid loop with a scripted model

Add an end-to-end test in the existing harness test module. Keep any test-only emission type local to the test unless a production caller needs it.

The trajectory should be:

1. command text `cat src/retry.py` decodes to `Action::Read`;
2. structured `Action::Edit` applies against the read revision;
3. command text for the known pytest test decodes to `Action::RunTests`;
4. structured `Action::Finish { status: Fixed, ... }` completes only after current-revision passing evidence.

Also test that invalid command text is rejected without invoking the executor and that an external mutation still causes the executor's stale-revision result in the contract-to-execution race.

Keep the production `Model` trait unchanged in this phase. This isolates the model-facing syntax experiment from the authoritative loop.

## Phase 4: Integrate the real constrained compiler

This phase starts only after we inspect and agree on the actual dotlambda/.txt API.

The compiler must produce a hybrid turn constraint with:

- a typed-command branch whose file/test arguments come from the current contract;
- a structured revision-aware `Edit` branch;
- a structured evidence-aware `Finish` branch;
- no raw command escape hatch.

The compiled object must retain the exact resolver used for that model turn so decoding cannot accidentally consult refreshed knowledge. Generation produces text; successful decoding produces an existing typed `Action`.

If the integration requires changing `Model`, `CompiledConstraint`, or public module boundaries, pause first for a second opinion and review because that is a separate public-interface refactor.

## Phase 5: Evaluate model surfaces

Compare on the same small scripted or real-model tasks:

- A: current fully structured actions;
- C: typed/constrained command surface plus structured `Edit` and `Finish`.

Measure at least:

- valid action rate;
- task completion rate;
- turns to completion;
- invalid actions blocked before execution;
- stale-world failures;
- executor failures;
- generated token count where available.

Treat raw Bash as a separate B experiment, not an implicit fallback. It needs an explicit permission/sandbox design and a typed `CommandResult`/workspace-delta policy before implementation.

## Expected files

Prefer editing existing files:

- `src/contract.rs` for authoritative labels in `ActionContract`;
- `src/model.rs` or `src/compiler.rs` for the narrow surface codec, after confirming ownership from nearby code;
- existing files under `tests/` for contract, context, codec, and loop behavior;
- `docs/typed-shell.md` and `README.md` only when implementation details or discoverability need updating.

Do not add a new Rust module until the codec has more than one concrete caller or an actual compiler integration gives it a distinct responsibility.

## Acceptance criteria

- Model-facing command syntax maps only to existing typed actions.
- Valid paths and tests come from the exact turn's `ActionContract`, not prompt text or ambient string matching.
- `ModelContext` remains lossy and omits the complete action domain.
- Unknown, ambiguous, or syntactically unsupported commands are rejected before execution.
- There is no arbitrary shell fallback.
- Typed observations and knowledge reduction are unchanged.
- Edit revision checks and current-workspace test evidence continue to pass all existing tests.
- The hybrid scripted trajectory passes end to end.
- Formatting, linting, tests, and pre-commit pass.

## Open decisions before Phase 4

1. What exact top-level representation should dotlambda use to select between command text, structured `Edit`, and structured `Finish`?
2. How should duplicate human-readable test labels be disambiguated without exposing opaque IDs unnecessarily?
3. Does the real model adapter need raw generated text in the trajectory trace, or is the decoded action plus a hash sufficient?
4. Is raw Bash worth evaluating at all before a permission and workspace-delta design exists?

V0 resolves canonical quoting with `shell-words` plus an exact parse/re-render equality check.

## Phase 4 review boundary

No real dotlambda/.txt integration should begin until its API and hybrid top-level representation have been reviewed.

## Implementation checkpoint

Phases 1 through 3 are implemented: action contracts carry authoritative labels, `TypedShellCodec` owns and validates an exact turn contract, and the hybrid scripted trajectory is covered end to end. Phase 4 remains blocked on inspection and agreement on the real dotlambda/.txt API; no prompt-based compiler emulation or raw shell fallback was added.

---

# Model-profile ABI implementation plan

## Current observations

- The existing Rust `Action` and `Observation` enums already are the canonical internal DSL. A new textual internal language would duplicate the semantic boundary without adding authority.
- `KnowledgeState`, `ActionContract`, `Executor`, and `reduce_knowledge` are model-independent and should remain unchanged by profile work.
- `ModelContext` is currently built by one global projection, `ConstraintCompiler` receives only `ActionContract`, and `Model::generate_action` returns a lowered `Action`.
- `TypedShellCodec` proves that one owned turn contract can render and lower a model-specific surface without consulting refreshed knowledge.
- The serde-tagged `Action` representation and typed-shell syntax are already two concrete serializations worth comparing, but only typed shell currently has an explicit codec.
- `TraceEntry` records the semantic contract and selected action, but not model/profile identity, raw model emission, or pre-action lowering failures.
- There is no real model adapter, dotlambda compiler, CLI, configuration loader, profile registry, or result renderer from which to infer provider-specific APIs.
- The broader design is documented in `docs/typed-shell.md`.
- The required Claude Code second-opinion attempt failed again because the installed account has exhausted its usage credits. No external recommendation was incorporated.

## Concrete pain

The semantic harness is reusable, but the model-facing ABI is implicit inside each model adapter. That makes profile selection hard to inspect, reproduce, compile, or evaluate independently. The smallest intended improvement is to make the resolved profile an explicit input to surface compilation and trace identity while preserving the existing context, action, and executor semantics.

## Behavior that must remain unchanged

- Ambient observations alone establish workspace files, revisions, tests, and edit policy.
- Model-visible text cannot mint typed references, revisions, or evidence.
- `ActionContract` is derived only from authoritative knowledge and remains independent from model profile choice.
- Every surface lowers to the existing `Action` enum and is validated against the exact turn contract.
- The executor is the only side-effect boundary and still rechecks live revision-sensitive preconditions.
- Typed observations remain the only reducer input; rendered output is never canonical state.
- One current harness iteration selects one semantic action.
- Passing evidence remains tied to the exact workspace revision.
- Raw command execution is never an implicit parse fallback.

## Smallest stable interface

Start with a resolved in-memory profile, not a configuration framework:

```rust
struct ModelProfile {
    identity: ProfileIdentity,
    action_surface: ActionSurfaceProfile,
}

enum ActionSurfaceProfile {
    StructuredJson,
    TypedShell,
}
```

This is an implementation direction, not a final API. Add only fields exercised by a test. Context, result, prompt, turn, and decoding sections should enter the Rust type only when a concrete experiment needs each one.

The first profile-aware seam should be:

```text
KnowledgeState
    ├──► project_context(task, knowledge)
    └──► ActionContract
              │
ModelProfile ─┴──► compile(profile, contract)
                         │
                         ▼
                  exact turn surface
                         │
                         ▼
                    model adapter
                         │
                         ▼
                     typed Action
```

The profile is data. Compilation/lowering code owns behavior. Neither receives an executor.

Do not pass the profile into `project_context` until a concrete context ablation requires it. The conceptual design allows profile-selected projection, but an unused parameter would only pretend that capability exists.

Tradeoff: passing a profile through context and compiler boundaries adds an explicit dependency to the loop. In return, a run can identify and vary its model ABI without changing world or semantic code. This supports reproducible surface evaluations and later dotlambda specialization.

## Phase 1: Make resolved profile identity first-class

Before changing interfaces, write tests that preserve:

- the same `KnowledgeState` produces the same `ActionContract` for different profiles;
- a testing compiler receives the exact resolved profile and contract for every turn;
- each trace entry identifies the resolved profile used for that turn;
- typed-shell and structured profiles do not alter executor or reducer outcomes;
- profile choice does not expand `ModelContext` with complete file/test domains.

Then introduce the smallest `ProfileIdentity`, `ModelProfile`, and `ActionSurfaceProfile` values in an existing model/compiler module. Avoid a new profile module until profile ownership becomes materially separate.

Change `ConstraintCompiler::compile` to accept `&ModelProfile` and `&ActionContract`. Update `TestingConstraint` to own both snapshots. Pass one resolved profile into `AgentHarness` construction and record it in the trace. Backward compatibility is not required; update every caller explicitly.

Do not add configuration parsing, inheritance, hashing, aliases, prompts, result formatting, or dynamic trait objects in this phase.

## Phase 2: Prove two explicit action surfaces

Write tests first for a `StructuredJson` codec using the existing serde-tagged `Action` representation:

- every semantic action round-trips through its canonical JSON representation;
- decoded actions are defensively checked against the owned exact turn contract;
- unknown references, unavailable finish statuses, stale edit domains, malformed JSON, unknown fields, and multiple actions are rejected before execution;
- the codec owns its contract snapshot and cannot reinterpret output against newer knowledge.

Keep `TypedShellCodec` behavior unchanged. Once both concrete codecs exist, introduce the smallest exhaustive enum that dispatches between them. Prefer an enum over a registry, boxed trait, plugin system, or generic mapping DSL.

Do not call `StructuredJson` a provider-native tool API. It is a canonical experimental surface. OpenAI, Anthropic, llama.cpp, or other native function-call transports require their real adapter APIs.

Hybrid top-level framing should remain adapter-local until the actual dotlambda and model APIs establish how text and structured branches are represented together.

## Phase 3: Make surface compilation distinct from semantic policy

Write tests proving:

- profile selection changes only model-facing encoding/lowering;
- both profiles receive identical semantic runtime domains;
- surface compilation retains the exact reference/label resolver for that turn;
- invalid surface output is classified separately from semantic contract violations and executor races;
- a valid lowered edit can still become a typed stale observation if the world changes before execution.

Introduce a concrete `CompiledModelSurface` value only when the two codecs reveal its stable fields. It may hold the resolved profile identity, semantic contract snapshot, surface-specific resolver/codec, and eventually an opaque token constraint. It must not expose workspace mutation.

Keep `Model::generate_action -> Action` until a real adapter or profile-inspection requirement proves that raw output must cross the core model boundary. If that change becomes necessary, stop for review because it changes trace and public model interfaces.

## Phase 4: Add one context or result ablation at a time

Do not implement the complete conceptual `ModelProfile` schema at once. Select one empirical question, such as whether native-looking pytest output improves one model, then:

1. add one typed profile field;
2. write paired profile tests holding semantics constant;
3. render from typed `Observation` values only;
4. record the resolved field in trace data;
5. measure the effect before adding another dimension.

Likewise, a context option may select among bounded projections of authoritative knowledge but may not expose unestablished facts or mutate state.

## Phase 5: Declarative files and inheritance

Begin only after the in-memory profile type has at least two real consumers.

Write resolution tests before choosing a parser or file format:

- unknown parent;
- inheritance cycle;
- scalar override;
- explicit list replace versus extend behavior;
- relative prompt/template asset resolution;
- deterministic fully resolved representation;
- stable identity/content digest;
- validation of unsupported surface/result combinations.

The harness should compile only fully resolved immutable profiles. Trace the complete identity and digest, not just a mutable filename. Do not add a registry, publishing workflow, clone/set CLI, remote code loading, or community marketplace in this phase.

## Phase 6: Real .txt and model adapters

Inspect the actual upstream APIs first. The dotlambda compiler should specialize the same semantic `ActionContract` according to the resolved profile and return an exact turn constraint/resolver. It must not emulate constraints through prompt text.

Real adapters may use shell text, JSON, XML, or provider-native calls. Each adapter lowers into `Action` before execution and renders typed observations according to the resolved profile.

## Phase 7: Profile inspection and evaluation

Changing the trace to include raw model output and pre-action lowering failures is a separate public-interface decision. When approved, capture enough structured data to inspect:

- model and resolved profile identity/digest;
- authoritative knowledge summary;
- exact projected context;
- semantic action contract;
- compiled surface summary;
- raw emission;
- lowered action;
- typed observation or classified failure;
- before/after workspace revisions.

Evaluation should compare `(model, resolved profile, harness version)` tuples over the same tasks and world adapters. Report task success, turns, tokens, invalid outputs, contract blocks, stale failures, executor failures, compilation latency, wall time, and evidence quality.

Do not build CLI commands until the in-process evaluation API and trace schema are stable.

## Generic Command escape hatch

`Command` is not part of the profile refactor. If later authorized, it must be a new explicit semantic action with typed permissions, `ProgramRef`/working-directory domains, `CommandResult`, and `WorkspaceDelta`/ambient refresh semantics. Profiles may expose or hide that capability, but cannot create it by accepting unmatched shell text.

## Expected files for the first implementation slice

Prefer editing existing files:

- `src/model.rs` for minimal profile identity/data;
- `src/compiler.rs` for profile-aware compilation and exact testing constraints;
- `src/harness.rs` for construction and trace identity;
- existing compiler, context, harness, and failure tests;
- `README.md` and `docs/typed-shell.md` when concrete names differ from this design.

Do not add a configuration file, CLI entry point, registry, profile directory, or new Rust module in the first slice.

## Acceptance criteria for the first implementation slice

- A resolved profile is an explicit, immutable input to a harness run.
- The compiler receives both profile and semantic contract.
- The same knowledge produces the same semantic contract under every profile.
- Trace entries identify the profile used.
- Existing structured and typed-shell trajectories preserve their semantic outcomes.
- Context remains lossy and runtime domains remain complete in the contract.
- No profile code can execute, mutate knowledge, mint references, or bypass validation.
- All Rust, Rustdoc, Clippy, and pre-commit gates pass.

## Open decisions

1. Should `ModelProfile` be stored by value in `AgentHarness`, or should a small immutable resolved-profile handle own shared assets?
2. Should the first trace representation store the complete resolved profile, a stable identity, or both identity and digest?
3. Does `Model::generate_action` remain the correct boundary once raw emissions must be inspected, or should it return a provider-neutral `ModelEmission`?
4. How should provider-native structured calls coexist with textual shell/XML branches in one compiled hybrid surface?
5. What concrete result-rendering experiment should introduce the first `ResultProfile` field?
6. What merge rules and asset-resolution rules are safe and unsurprising for declarative inheritance?
7. Which fields must affect a profile's reproducibility digest?
8. What permission and observation policy would make a generic `Command` action acceptable?

## Review boundary

No model-profile Rust refactor should begin until Remi has reviewed and, if needed, edited this plan.

## Implementation checkpoint

Phases 1 through 3 are implemented.

- `ProfileIdentity`, `ModelProfile`, and the `StructuredJson` / `HybridTypedShell` action-surface choices are explicit in-memory values.
- `ConstraintCompiler::compile` receives the resolved profile and the independent semantic `ActionContract`.
- `TestingConstraint` owns one exact `CompiledModelSurface`, including the profile, contract snapshot, and surface codecs used for that turn.
- `StructuredJsonCodec` canonically round-trips all five typed actions and rejects malformed, noncanonical, multi-action, unknown-field, and out-of-contract documents.
- The hybrid surface compiles typed shell for read/search/tests while its test adapter keeps structured edit/finish framing local. It has no arbitrary shell fallback and does not guess the future dotlambda top-level representation.
- `AgentHarness` owns the resolved profile by value and records the complete profile in every post-selection trace entry.
- Surface decode errors are `ModelError::InvalidSurface`; semantic contract violations, executor failures, and stale-world observations remain distinct.
- `Model::generate_action` still returns the canonical `Action`. Raw model output and pre-action failure traces remain adapter-local until a real integration establishes the right public boundary.

Formatting, all Rust targets, Rustdoc tests, Clippy with warnings denied, documentation generation, and pre-commit passed during implementation.

The next review boundary is one concrete context or typed-result rendering ablation, or inspection of the real dotlambda API. Declarative profile files, inheritance, CLI selection, provider-native transports, raw shell, and profile registries remain intentionally unimplemented.

---

# Superseded first-class context profile plan

This pre-implementation design record is retained for decision history. The
landed Phase B API is summarized in "Phase B implementation checkpoint" below;
in particular, it uses `ContextConfig`, trace-derived observation history, and
exact typed trace contexts rather than the provisional shapes in this section.

## Current observations

- `AgentHarness::step` is the only production caller of `project_context`; the other six Rust call sites are direct tests.
- Context policy is currently hidden in `context.rs` as fixed limits of eight repository-summary entries and ten inspected files.
- `ModelProfile` owns only identity and action-surface policy. It is already cloned into every trace entry, so adding context policy there makes the resolved choice reproducible without another registry or handle.
- `ModelContext` is an owned, typed value consumed by `Model`, but its repository summary and inspected files are stored as presentation strings. Omitted counts are encoded as sentinel prose inside those vectors.
- `TraceEntry` stores rendered context text plus its BLAKE3 digest, but not the exact typed `ModelContext` supplied to the model. Those two representations would be able to drift once context blocks become richer.
- `ModelContext` exposes `workspace_revision` to adapters even though `render()` omits it. Storing the exact typed view in the trace is necessary before claiming the rendered text is the complete historical context.
- The current real filesystem knowledge source is a direct recursive Rust filesystem walk, not `ls` or a shell. Ambient observation establishes UTF-8 files, paths, file revisions, aggregate workspace revision, and configured editability. Reads and literal search are lazy. Filesystem test discovery/execution, LSP, diagnostics, git, and editor state are not implemented.
- The current authoritative collections cannot reconstruct a truthful cross-kind chronological tool history: snapshots are stored in a map, search and test results use separate vectors, edit results are not retained as a sequence, and trace failures have distinct variants.
- A `ContextProjector` trait or boxed behavior inside `ModelProfile` would make the resolved profile harder to clone, compare, serialize, hash, and trace. There is currently one projector and no duplicated behavior requiring a trait.
- `context.rs` must not import `ModelProfile`, because `model.rs` already imports `ModelContext`. `ContextProfile` should live in `context.rs`, allowing `model.rs` to own it without creating a module cycle.
- The required Claude Code second-opinion command completed without returning usable output. Three parallel read-only reviews were considered; they agreed on closed profile data, profile-independent contracts, typed trace context, and deferring any invented history reconstruction.
- Baseline `cargo test --all-targets` passes. The rustup `rust-analyzer` shim is present, but the stable toolchain does not contain the binary; structural navigation therefore uses `sg` and the refactor should use explicit local patches unless a working SSR binary becomes available.

## Behavior that must remain unchanged

- Only typed `Observation` values may update `KnowledgeState` through `reduce_knowledge`.
- `build_action_contract` continues to accept only `KnowledgeState`; it must never consume `ModelContext`, context blocks, rendered text, or context policy.
- Hiding an established file from context must not remove its `FileRef` from the readable action domain.
- Mentioning an unknown path, test, revision, or opaque-looking ID in task/profile text must not mint a reference or expand the action domain.
- Model context remains bounded by default while the complete file and test domains remain available to the contract compiler.
- Context-profile choice must not change executor behavior, typed observations, reducer output, stale-revision handling, or completion evidence.
- One harness iteration still selects exactly one semantic `Action`.
- Action-surface compilation continues to use the same resolved `ModelProfile` and independently derived `ActionContract`.

## Smallest stable V0

Represent profile configuration as closed data in `context.rs`:

```rust
struct ContextProfile {
    workspace: WorkspaceContext,
    inspected_files: InspectedFilesContext,
}

enum WorkspaceContext {
    Hidden,
    TopLevel { limit: usize },
    Full,
}

enum InspectedFilesContext {
    Hidden,
    Limited { limit: usize },
    All,
}
```

The task remains present in every V0 context. This gives two independent, concrete ablation dimensions without introducing task omission, system-prompt assets, arbitrary block ordering, or a generic transformation language.

Make `ModelContext` the single typed view; do not add a parallel `ContextView` type. Its content becomes a fixed-order sequence of closed blocks:

```rust
enum ContextBlock {
    Task(String),
    WorkspaceSummary(WorkspaceSummary),
    InspectedFiles(InspectedFiles),
}
```

`WorkspaceSummary` and `InspectedFiles` retain entries and omitted counts as separate typed fields. Rendering remains deterministic in the order shown above. The default profile is `TopLevel { limit: 8 }` plus `Limited { limit: 10 }`, preserving the current rendered output.

Add `context: ContextProfile` to `ModelProfile`. Pass only `profile.context()` into:

```text
project_context(task, knowledge, context_profile)
```

The compiler still receives the complete profile for action-surface compilation and trace identity, but context projection stays independent from the compiler.

Replace `TraceEntry.context_summary: String` with the exact `ModelContext` passed to the model. Retain `context_digest`, derived from `context.render()`. Human-readable context remains available through `entry.context.render()` without storing a second mutable copy.

Tradeoff: a closed V0 requires Rust changes for each new context dimension. In return, profile behavior stays explicit, comparable, serializable in principle, and exhaustively matched. This supports the next context ablation without creating a plugin system before there is a second projector implementation.

## Phase 1: Lock context authority invariants with tests

Write tests first in existing test files:

1. The default context profile preserves current task, deterministic top-level summary, inspected-file rendering, and 8/10 bounds.
2. Omitted counts are typed data rather than sentinel entries while rendering remains unchanged.
3. `Hidden`, bounded, and `Full` modes produce the expected typed blocks in fixed order.
4. A known file hidden by the profile remains in `ActionContract.readable_files`; a current read snapshot remains editable when all context blocks hide it.
5. A task mentioning `src/unknown.rs`, `file_999`, or a nonexistent test may render that text but does not create a typed reference or make an action valid.
6. The same `KnowledgeState` produces exactly equal `ActionContract`s under different context profiles.
7. Complete runtime file/test domains remain in the contract even when context omits them.
8. Changing knowledge insertion order does not change typed context blocks, rendering, or digest.

## Phase 2: Add the profile-owned typed view

- Add `ContextProfile`, `WorkspaceContext`, `InspectedFilesContext`, `ContextBlock`, and typed block payloads to `src/context.rs`, with exhaustive rendering and Rustdoc examples.
- Change `project_context` to receive `&ContextProfile` and return the typed block sequence.
- Add `ContextProfile` to `ModelProfile`; update its constructor, accessor, Rustdoc, and every explicit test profile helper.
- Keep `Model::generate_action` and action-surface codec interfaces unchanged.
- Do not add a projector trait, trait object, closure, registry, new module, or configuration parser.

## Phase 3: Make context traceable and prove semantic equivalence

- Store the exact `ModelContext` in each `TraceEntry` and derive the digest from its canonical rendering.
- Update all four trace construction branches and the stale/failure trace assertions.
- Assert that the traced context equals the context received by `ScriptedModel`.
- Run the same scripted semantic trajectory under two context profiles and prove identical selected actions, observations, final knowledge, contracts, and finish result while contexts differ.
- Prove the profile snapshot in every trace entry contains the exact context policy used for projection.

## Phase 4: Documentation and verification

- Update `README.md` and `docs/typed-shell.md` to show `KnowledgeState -> ContextProfile -> ModelContext` independently from `KnowledgeState -> ActionContract`.
- Document real knowledge sources separately from context sources: filesystem inventory and typed lazy observations are implemented; LSP, diagnostics, git/editor state, and filesystem tests remain adapter work.
- Run `cargo fmt --all -- --check`, `cargo check --all-targets`, `cargo test --all-targets`, `cargo test --doc`, Clippy with warnings denied, `cargo doc --no-deps`, and pre-commit because documentation changes.

## Explicitly deferred

- Chronological action/tool history and result rendering. Before adding them, choose an honest ordered source: either a neutral typed trajectory input derived from trace or an ordered reducer-owned observation log. Do not reconstruct chronology from current domain-specific maps and vectors.
- `ObservationRenderer` and native-versus-structured result profiles.
- System-note/prompt assets, user/assistant provider roles, chat templates, and arbitrary context-block transforms.
- Token budgets, summarization, retrieval, diagnostics relevance, git status, open files, LSP data, and editor state.
- TOML, CLI overrides, inheritance, profile digesting, registry/plugin loading, and executable profile code.
- Raw model emissions and pre-action model/compiler failure trace entries.

## Next review boundary

This plan intentionally implements first-class context selection and typed blocks without pretending that ordered trajectory history or observation rendering already exists. Remi should edit or approve this boundary before code changes begin, particularly if chronological history must be included in the first slice.

---

# Canonical action profile seam plan

## Current observations

- The canonical model-independent DSL already exists as the closed, typed `Action` enum. `ActionContract` supplies its exact per-turn runtime inhabitants, and `Executor` owns its meaning and side effects.
- `ModelProfile` and `ActionSurfaceProfile` already select `StructuredJson` or `HybridTypedShell`. `CompiledModelSurface` already owns the exact profile and contract snapshot used for one turn.
- The current implementation has the right pieces but not one complete profile seam. `StructuredJsonCodec` and `TypedShellCodec` expose and lower individual representations, while model adapters match concrete codec variants themselves.
- The hybrid profile is incomplete as an explicit surface: it compiles only `TypedShellCodec`. Test adapters lower `Read`, `Search`, and `RunTests` through typed shell, but pass `Edit` and `Finish` directly as canonical `Action` values. The profile therefore does not currently own the complete model-facing action language it claims to select.
- `ConstraintCompiler::compile(profile, contract)` is already the single production construction point for an exact-turn surface. `TestingConstraint` retains that surface for model adapters and compiler-history assertions.
- `Model::generate_action` intentionally returns a canonical `Action`. No provider model adapter or provider-neutral raw-output type exists yet, so moving raw emissions across this core trait would guess an interface we do not have.
- `ActionContract::allows` remains the semantic authority after lowering, and the harness repeats that check before the executor. Executor race checks remain necessary after both layers.
- Baseline `cargo test --all-targets` passes: 65 Rust integration tests and all crate targets are green.
- The required Claude Code second-opinion command completed without usable output. Three parallel read-only reviews agreed on a closed per-action presentation mapping, a complete hybrid surface, centralized exact-turn lowering, and deferring registries, generic adapters, and raw provider output.

## Intended invariant

Adopt Zeta's canonical-capability/model-presentation separation without importing its generic JSON capability subsystem:

```text
ActionContract
      +
ModelProfile
      │
      ▼
exact-turn CompiledModelSurface
      │
      ├── presents each canonical ActionKind exactly once
      │
      ▼
model-facing presentation + text
      │
      ▼
CompiledModelSurface::lower
      │
      ▼
typed canonical Action
      │
      ▼
ActionContract::allows
      │
      ▼
Executor
```

The profile may change syntax, names, labels, and argument adaptation. It may not change canonical action meaning, mint references, widen runtime domains, update knowledge, or execute effects.

The exact-turn resolved surface, rather than the static profile alone, must lower output because path/test labels and edit refinements belong to one particular `ActionContract` snapshot.

## Behavior that must remain unchanged

- `Action`, its typed argument structs, and typed references remain the canonical executable representation.
- `ActionContract` remains explicit domain data derived only from `KnowledgeState`; it is not replaced by JSON Schema, arbitrary maps, or a generic capability registry.
- A model profile never mutates or filters the semantic contract. Profile choice changes only how currently valid actions are represented.
- Every lowered action is checked against the exact contract snapshot owned by the surface that decoded it.
- The harness repeats semantic validation immediately before handling `Finish` or dispatching to `Executor`.
- Executor-side revision and workspace checks remain the final authority over races.
- One model call returns one canonical action. Arbitrary shell remains unavailable.
- `ModelContext`, context policy, observations, reducer behavior, workspace adapters, evidence policy, and trace outcome taxonomy remain outside this refactor.
- Existing serde action names remain model-surface spellings, not new canonical capability IDs.

## Smallest stable interface

Add a closed semantic discriminator beside `Action`:

```rust
enum ActionKind {
    Read,
    Search,
    Edit,
    RunTests,
    Finish,
}

impl Action {
    const fn kind(&self) -> ActionKind;
}
```

Add a closed model-facing presentation discriminator:

```rust
enum ActionPresentation {
    StructuredJson,
    TypedShell,
}

impl ActionSurfaceProfile {
    const fn presentation_for(
        self,
        kind: ActionKind,
    ) -> ActionPresentation;
}
```

The V0 mappings are total and exhaustive:

| Profile | Read | Search | Edit | RunTests | Finish |
| --- | --- | --- | --- | --- | --- |
| `StructuredJson` | JSON | JSON | JSON | JSON | JSON |
| `HybridTypedShell` | shell | shell | JSON | shell | JSON |

Make the compiled hybrid surface own both codecs, each pinned to the same exact contract:

```rust
enum CompiledActionSurface {
    StructuredJson {
        structured_json: StructuredJsonCodec,
    },
    HybridTypedShell {
        typed_shell: TypedShellCodec,
        structured_json: StructuredJsonCodec,
    },
}
```

Centralize lowering:

```rust
impl CompiledModelSurface {
    fn lower(
        &self,
        presentation: ActionPresentation,
        output: &str,
    ) -> Result<Action, ModelSurfaceError>;
}
```

`lower` performs four steps:

1. Select the explicitly named presentation; do not try parsers in sequence.
2. Decode using the codec and resolver owned by this exact turn.
3. Derive the canonical `ActionKind` and verify that this profile maps it to the selected presentation.
4. Return only the typed `Action` already accepted by the codec's owned `ActionContract`.

A valid JSON `Read` must therefore be rejected under `HybridTypedShell`: the syntax is valid and the action may be semantically valid, but JSON is not that profile's declared presentation for `Read`. Conversely, `Edit` and `Finish` under the hybrid profile must pass through structured JSON rather than bypassing lowering.

Replace the current stringly `UnsupportedEncoding` classification with a typed presentation mismatch that records the action kind, expected presentation, and actual presentation. Syntax/decoding failures remain distinct from presentation mismatch, semantic contract violation, and stale-world executor observations.

For V0, `CompiledModelSurface::new(profile, contract)` is the concrete equivalent of `Profile::expose(contract)`. Do not introduce a `Profile` trait or trait objects while there is only one closed profile data type and two exhaustive presets. The compiler trait signature remains unchanged.

Keep `Model::generate_action(...) -> Result<Action, ModelError>`. A concrete model adapter owns provider transport, normalizes one provider response into `(ActionPresentation, text)`, calls `constraint.surface().lower(...)`, and returns the canonical action. Raw provider output should cross the core model boundary only after a real adapter or trace requirement establishes that type.

## Phase 1: Lock the canonical-to-presentation mapping with tests

Write tests first in existing files:

1. Every `Action` variant returns exactly one stable `ActionKind`.
2. Both profile presets map every `ActionKind` according to the table above.
3. The same semantic `Read` lowers from structured JSON and typed shell under their respective profiles to an equal canonical `Action`.
4. Profile choice leaves the complete `ActionContract`, its file/test domains, and canonical action kinds unchanged.
5. A compiled surface retains its original contract and label resolver after caller-side contract or knowledge changes.

Do not add provider-qualified string IDs, capability registries, or configurable name maps in this phase. `ActionKind` is an exhaustive Rust discriminator, not a model-facing name.

## Phase 2: Make both profile surfaces complete

- Add `ActionKind` and `Action::kind` to `src/actions.rs`.
- Add `ActionPresentation` and the total `presentation_for` mapping to `src/model.rs`.
- Make `CompiledActionSurface::HybridTypedShell` own both `TypedShellCodec` and `StructuredJsonCodec` built from the same contract snapshot.
- Add `CompiledModelSurface::lower` and the typed presentation-mismatch error.
- Keep concrete codecs public enough for focused unit tests, but stop requiring model adapters to match `CompiledActionSurface` variants directly.
- Keep `CompiledModelSurface`, codecs, and adapters side-effect-free.

Tradeoff: adding a new canonical action now requires one extra exhaustive presentation match. In return, Rust forces every profile preset to decide how that action is represented instead of silently inheriting an accidental fallback.

## Phase 3: Remove adapter-local bypasses

Update test adapters before production interfaces:

- Replace `HybridEmission::Structured(Action)` with an explicitly tagged structured JSON emission.
- Make the hybrid scripted adapter call `constraint.surface().lower(...)` for all five actions.
- Make the invalid typed-shell adapter use the same centralized lowering path.
- Preserve `ScriptedModel` as a semantic test double; document that it tests the harness state machine, not surface parsing.

Add end-to-end assertions:

1. `Read -> Edit -> RunTests -> Finish` completes under the hybrid profile with shell `Read`/`RunTests` and JSON `Edit`/`Finish`.
2. Hybrid JSON `Read` and structured-profile shell `Read` fail as typed presentation mismatches before executor dispatch.
3. Malformed output, wrong presentation, out-of-contract action, and stale execution remain four distinguishable failures.
4. Two profiles lowering different representations to the same canonical action produce the same typed executor observation and knowledge update.
5. The harness trace continues to store only the canonical selected action and profile identity; model-facing text does not become authoritative state.

## Phase 4: Documentation and verification

- Update `README.md` and `docs/typed-shell.md` with the complete canonical-action/profile/lowering pipeline and the explicit hybrid mapping table.
- State that structured JSON is an experimental harness surface, not provider-native function calling.
- State that profiles control presentation only; contract derivation and execution remain independent.
- Update this plan's checkpoint with implemented versus deferred pieces.
- Run `cargo fmt --all -- --check`, `cargo check --all-targets`, `cargo test --all-targets`, `cargo test --doc`, Clippy with warnings denied, `cargo doc --no-deps`, and pre-commit because documentation changes.

## Expected existing files

- `src/actions.rs`
- `src/model.rs`
- `src/compiler.rs` only if surface construction needs a mechanical call-site update
- `tests/actions.rs`
- `tests/compiler.rs`
- `tests/harness.rs`
- `tests/harness_failures.rs`
- `README.md`
- `docs/typed-shell.md`
- `notes.md`

`src/harness.rs`, `src/contract.rs`, `src/executor.rs`, `src/knowledge.rs`, `src/observations.rs`, and workspace adapters should not need semantic changes.

## Explicitly deferred

- Importing Zeta crates or reproducing Zeta's generic capability registry, JSON schemas, executor pointers, and effect delivery semantics.
- Provider-qualified string `CapabilityId` values. Add them only when per-capability naming, effect identity, or cross-runtime compatibility becomes a concrete consumer.
- A generic `Profile` trait, boxed implementations, executable profile code, a registry, configuration files, inheritance, or plugins.
- Arbitrary argument-adapter DSLs. The typed-shell resolver remains explicit; shallow JSON field renaming should wait for a real naming experiment.
- Profile-based hiding of canonical actions. In V0, availability comes exclusively from `ActionContract`; a statically known action with an empty runtime domain has no valid inhabitants.
- Provider tool descriptors, provider-native structured calls, chat templates, raw model emissions in core traces, and the actual `.txt` compiler API.
- Moving raw model output across `Model::generate_action`, result rendering profiles, context profile implementation, and generic shell execution.
- Effect identity and delivery semantics. If later added, derive identity only after lowering from canonical typed action data plus required world revision—not from model-facing names or raw arguments.

## Review boundary

This plan deliberately imports Zeta's invariant, not its subsystem. It makes the current two surface presets exhaustive and forces every non-semantic representation through one exact-turn lowering boundary, while leaving provider and `.txt` APIs unguessed. Remi should edit or approve this boundary before implementation begins.

## Implementation checkpoint

- Added the closed `ActionKind` discriminator and exhaustive `Action::kind` mapping.
- Added `ActionPresentation` and a total per-action mapping for both `StructuredJson` and `HybridTypedShell` profiles.
- Made the hybrid compiled surface own typed-shell and structured-JSON codecs built from the same exact `ActionContract` snapshot.
- Centralized decoding in `CompiledModelSurface::lower`. It selects the explicitly named presentation, decodes with the owned turn state, checks the profile mapping, and returns only a canonical typed `Action`.
- Replaced the stringly unsupported-encoding failure with a typed presentation mismatch containing the action kind, expected presentation, and actual presentation.
- Updated hybrid test adapters so `Read`, `Edit`, `RunTests`, and `Finish` all pass through profile-owned lowering. `ScriptedModel` remains the semantic state-machine test double.
- Added tests for exhaustive kind/presentation mappings, cross-surface semantic equivalence, retained contract snapshots, wrong-presentation rejection before executor dispatch, the full hybrid trajectory, and unchanged canonical trace/knowledge behavior.
- Kept the `Model` and `ConstraintCompiler` trait signatures, semantic contract, executor, reducer, workspace adapters, and trace boundary unchanged.
- Provider-native calls, raw provider emissions in core traces, declarative profiles, generic capability registries, arbitrary argument adapters, result surfaces, generic shell, and real dotlambda integration remain deferred.
- Verification is green: Rust formatting and all-target checking, 73 Rust integration tests, 20 Rust doc tests, Clippy with warnings denied, and Rustdoc generation. Pre-commit ran but skipped its file-filtered hooks because the repository files were untracked; the underlying commands were run directly.

---

# Runnable CLI and configuration plan

## Current observations

- The crate is library-only. `AgentHarness`, `FilesystemWorkspace`, the two action-surface profiles, and the exact-turn lowering boundary are real, but there is no binary composition root.
- There is no provider model adapter. `ScriptedModel` returns canonical actions directly, while `DotTxtConstraintCompiler` remains explicitly unsupported. A CLI advertised as autonomous model inference would therefore be misleading.
- `TestingConstraintCompiler` does construct the complete exact-turn `CompiledModelSurface`. A small manual adapter can honestly accept an explicit `(ActionPresentation, text)` envelope and call `CompiledModelSurface::lower` for every turn without claiming token-level constraints.
- `FilesystemWorkspace` already enforces an explicit relative-path edit allow-list and is read-only when the list is empty. It still cannot discover or run tests, so a filesystem CLI cannot establish `Finish(Fixed)` evidence yet.
- `ModelProfile` currently contains stable identity plus one closed `ActionSurfaceProfile`. This is enough to implement strict profile authoring, scalar inheritance, exact selection, and a behavior digest without inventing context, result, prompt, tokenizer, or provider configuration.
- The repository is already initialized as Git but has no commits or remote. All files are currently untracked. `.gitignore` exists but needs a small cleanup. GitHub CLI is installed and authenticated as the personal account `rlouf`; `rlouf/harness` does not currently exist.
- The required Claude Code second-opinion command completed without output. Three parallel read-only reviews agreed that configuration must resolve once into immutable runtime values, profile lowering must remain exact-turn and profile-owned, and a runnable V0 must identify its local/manual model boundary honestly.
- The `rust-analyzer` shim exists, but the stable toolchain does not contain the actual rust-analyzer component. Structural searches will use `sg`; edits will remain explicit `apply_patch` changes unless the component becomes available.

## Behavior that must remain unchanged

- `Action` remains the canonical model-independent executable DSL.
- `ActionContract` remains independently derived from authoritative `KnowledgeState`; profile or model configuration cannot filter, widen, or mint its runtime domains.
- Every manual model emission is explicitly tagged with one `ActionPresentation` and lowered through the exact `CompiledModelSurface` for that turn. There is no parser fallback and no direct canonical-action bypass.
- External effects continue through `Executor`, including live revision checks immediately before edits.
- The CLI defaults to no editable files. Repeated `--editable` values authorize only those canonical relative paths.
- The real dotlambda compiler, provider inference, filesystem test execution, raw shell, TUI, and profile-controlled context/result rendering remain explicit future boundaries.

## Smallest stable configuration

Use one strict, versioned TOML document as the local registry:

```toml
schema_version = 1

[profiles.structured]
action_surface = "structured_json"

[profiles.shell]
extends = "structured"
action_surface = "hybrid_typed_shell"

[models.manual]
adapter = "manual_stdin"
```

`HarnessConfiguration::from_toml` resolves private authoring structs into two owned registries:

```text
TOML
  ├── ProfileRegistry ── select(name) ──► immutable ModelProfile
  └── ModelRegistry   ── select(name) ──► immutable ModelDefinition
```

V1 rules:

- reject unknown fields and unsupported `schema_version` values;
- require at least one profile and one model;
- accept exact, case-sensitive identities matching `[A-Za-z0-9][A-Za-z0-9._-]*`;
- support one optional profile parent by identity;
- inherit `action_surface` and allow the child scalar to replace it;
- reject missing root fields, unknown parents, self-cycles, and multi-profile cycles deterministically;
- accept only `structured_json` and `hybrid_typed_shell` profile surfaces;
- accept only the honest `manual_stdin` model adapter in V0;
- resolve once before constructing `AgentHarness`; no live reload or registry lookup occurs during a run.

Do not add generic merge rules, executable profiles, provider settings, aliases, directory scanning, environment overrides, remote registries, or capability mappings.

## Profile digest

Add a `ProfileDigest` newtype owned by every `ModelProfile`, including profiles constructed directly in tests. Compute it with the existing BLAKE3 dependency over an explicit versioned canonical encoding of fully resolved behavior:

```text
harness-model-profile\0v1\0
action_surface\0<resolved-surface>\0
```

The digest excludes profile identity, TOML formatting, comments, declaration order, `extends`, and source path. Differently named profiles with identical resolved behavior therefore share a digest, while the trace records identity and digest separately through its existing owned `ModelProfile`. Future behavior fields must extend the canonical encoding deliberately.

## Runnable command surface

Add a real Cargo binary with explicit subcommands:

```text
harness profile list --config harness.toml
harness profile show --config harness.toml --profile shell

harness run \
  --config harness.toml \
  --task "Inspect retry behavior" \
  --repository . \
  --model manual \
  --profile shell \
  --editable src/retry.rs
```

`run` composes `FilesystemWorkspace`, the selected immutable profile, the selected model adapter, and `TestingConstraintCompiler`. The CLI and README must label this as semantic/manual decoding, not dotlambda-constrained inference.

`manual_stdin` reads one strict JSON object per turn:

```json
{"presentation":"typed_shell","output":"cat src/retry.rs"}
```

or:

```json
{"presentation":"structured_json","output":"{\"tool\":\"finish\",\"arguments\":{\"status\":\"no_change_required\",\"summary\":\"No edit needed.\"}}"}
```

The adapter prints the lossy `ModelContext`, resolved profile identity/digest, and a human/debug view of the current contract before reading. After each harness step, the CLI prints the selected canonical action and typed observation as JSON. This console rendering is not authoritative state and is not yet a profile-controlled result surface.

EOF before `Finish`, malformed envelopes, wrong presentations, configuration failures, contract violations, workspace failures, and executor failures exit nonzero. Any contract-valid explicit `Finish` ends the harness normally; the printed typed status distinguishes `fixed`, `no_change_required`, and `blocked`.

## Tests-first implementation

### Phase 1: Profile identity, digest, and TOML validation

Add failing tests for:

1. deterministic `ProfileDigest` values from direct construction;
2. digest equality across names, comments, whitespace, table order, and explicit-versus-inherited equivalent profiles;
3. digest changes when resolved action presentation behavior changes;
4. strict schema versions, unknown fields/surfaces/adapters, invalid identities, empty registries, missing root surface, and exact selection errors;
5. parent inheritance, child replacement, unknown parents, self-cycles, and deterministic multi-node cycle errors;
6. selected profiles compiling the existing complete surface while leaving `ActionContract` unchanged.

Then implement `ProfileDigest`, `HarnessConfiguration`, `ProfileRegistry`, `ModelRegistry`, their typed errors, and strict deserialization. Filesystem reads remain at the CLI boundary; library parsing accepts TOML text for deterministic tests.

### Phase 2: Manual model adapter

Add failing unit/integration tests proving:

1. a tagged shell or JSON emission lowers through `CompiledModelSurface::lower`;
2. a wrong presentation returns the existing typed mismatch before execution;
3. malformed input and EOF return adapter errors rather than inferred completion;
4. the adapter never produces canonical actions without the compiled surface.

Implement the smallest manual adapter. Do not add provider SDKs, arbitrary external commands, prompt emulation, or generic transport traits.

### Phase 3: Binary composition and edit policy

Add process-level tests using only `std::process::Command` and existing `tempfile` support:

1. help, profile list, and profile show output are deterministic;
2. invalid configuration/profile/model fails before workspace construction;
3. a hybrid manual run can `Read` and explicitly `Finish` one action per turn;
4. typed observations are visible but do not mint new contract values;
5. no `--editable` value leaves a file unchanged and rejects an edit;
6. an exact repeated `--editable` path permits only that file;
7. a wrong surface presentation fails before executor dispatch and leaves the repository unchanged.

Use `clap` for the binary parser and `toml` for strict authoring deserialization. Do not add a command framework, async runtime, logging framework, or snapshot-test dependency.

### Phase 4: Documentation and verification

- Document the configuration schema, inheritance semantics, digest meaning, manual input envelope, edit-policy default, and explicit unsupported integrations in `README.md` and `docs/typed-shell.md`.
- Update this checkpoint with implemented versus deferred pieces.
- Run the exact warning-denying CI commands, doc tests, Rustdoc, and pre-commit.

## Expected files

This request necessarily authorizes new binary/configuration boundaries despite the repository's usual preference for editing existing files:

- `src/main.rs` for the binary-private CLI composition and manual adapter;
- `src/config.rs` for strict authoring configuration and owned registries;
- `src/lib.rs`, `src/model.rs`, `Cargo.toml`, and `Cargo.lock` for exports, digest state, serialization support, and dependencies;
- `tests/config.rs` and `tests/cli.rs` for focused integration coverage;
- `README.md`, `docs/typed-shell.md`, and `notes.md` for the public boundary and checkpoint;
- `.gitignore` for build, macOS, and local coverage artifacts.

The new module is justified because configuration parsing/inheritance is not model execution and `model.rs` is already large. No generic `registry`, `manager`, or plugin layer is introduced beyond the two concrete owned maps explicitly requested.

## Git and private GitHub publication

After implementation and all checks pass:

1. inspect every untracked path and exclude generated, local, credential, and editor artifacts;
2. update `.gitignore` minimally and verify no secrets or build artifacts are staged;
3. rename the unborn branch from `master` to `main`;
4. create one intentional initial commit containing the coherent bootstrap repository;
5. create `rlouf/harness` as a private GitHub repository with no generated README/license/gitignore;
6. add it as `origin`, push `main`, and verify the remote visibility/default branch and GitHub Actions registration.

No pull request is needed for the initial private-repository push. `rlouf` is a personal GitHub account, not an organization, and the requested repository name is currently available.

## Explicitly deferred

- Real LLM/provider adapters, credentials, chat templates, streaming, tokenizers, and inference.
- Dotlambda/.txt token-level compilation and model probability constraints.
- Model inheritance, provider registries, remote profiles, profile plugins, and arbitrary adapter configuration.
- Profile-based context/result/prompt behavior; configuration admits no dead fields for these concepts.
- Filesystem test discovery/execution and real `Finish(Fixed)` evidence.
- Stable replay manifests across CLI invocations; filesystem `FileRef` values are stable only within one workspace-adapter lifetime.
- Shell execution, approval workflows, async orchestration, evaluation commands, TUI, and persistent traces.

## Review boundary

The central reversible assumption is that the first configured `model` is `manual_stdin`: a debug adapter that exercises the complete profile lowering and harness loop without claiming inference. The CLI name remains `run` because it genuinely runs the filesystem harness, but its output and documentation state that the selected adapter is manual. Remi should edit or approve this boundary before implementation, especially if the first model entry must instead target a specific real provider.

---

# Research V0 plan — measurable reference harness

This plan supersedes the preceding runnable CLI and configuration plan. TOML profile inheritance, a model registry, manual-stdin configuration, and a profile playground move out of the immediate V0. A thin experiment CLI still matters, but only after the trace/model/compiler path can support a controlled ablation.

## Existing implementation mapped to the research phases

| Research phase | Current status |
| --- | --- |
| Frozen invariants | Implemented and documented: world, typed observations, authoritative knowledge, lossy context, independent contract, profile surface, canonical action, executor. |
| Canonical typed machine | Implemented for `Read`, `Search`, `Edit`, `RunTests`, and `Finish`. `Bash` is intentionally absent. |
| Fake world | Implemented as `InMemoryWorkspace`, including revisions, reads, edits, tests, outcomes, and external mutation. |
| KnowledgeState | Implemented with historical revision-keyed snapshots and revision-scoped test evidence. |
| Dynamic ActionContract | Implemented for known files/tests, fresh read snapshots, exact unique edit substrings, and current-workspace fixed evidence. |
| Independent context | Partial: projection is bounded and independent, but it is one fixed rendered value without typed blocks, trajectory history, file-content blocks, observation rendering, or context ablations. |
| Zeta profile invariant | Partially implemented as two closed profile presets and a centralized exact-turn lowering boundary. Context and observation surfaces are not profile-owned. |
| Command lowering | Implemented for canonical `cat`, `rg`, and `pytest`; aliases and a generic `Bash` fallback are absent. |
| Model boundary | `ScriptedModel` exists. No real model adapter exists. The current trait returns canonical `Action`, hiding raw output and lowering from the harness trace. |
| Compiler seam | `ConstraintCompiler` exists; the testing compiler builds exact-turn codecs and the dotlambda compiler is an explicit stub. No unconstrained/static/dynamic experimental modes exist. |
| Filesystem world | Implements scan, content-hash revisions, lazy read/search, exact edits, edit allow-listing, symlink checks, and stale revalidation. Test execution and subprocesses are absent. |
| Harness loop | Implemented synchronously and remains small. |
| Trajectory/evals | Partial trace after action selection only. Raw output, surface, lowering failure, timing, usage, persistence, scoring, microbench tasks, and ablation runner are absent. |
| TUI | Intentionally absent. |

The current single crate should remain a single crate. Splitting it into a workspace would add packaging work without improving the first experiment.

## Hard V0 boundaries

1. `KnowledgeState` is authoritative; model text is never promoted without a typed observation.
2. Canonical actions and observations remain ordinary typed Rust values.
3. Runtime-refined domains remain explicit data in `ActionContract`, not Rust typestate or a generic fact system.
4. Profiles control context/action/result presentation only; they never change canonical action meaning or semantic availability.
5. One turn produces at most one canonical action.
6. Generation-time constraints and executor-time race validation remain separate.
7. Every experimental condition must emit enough trace data to attribute failures mechanically.

## Immediate milestone

The next milestone is not “a configurable agent.” It is one microbenchmark task executable under the same model/world/profile with three constraint conditions:

```text
unconstrained
static schema
knowledge-derived dynamic contract
```

Each run must persist the exact context, semantic contract, model-facing surface, raw model output, lowering result, canonical action or typed failure, observation, timing, and usage. Until that exists, broader CLI/profile configuration is premature.

## Phase A — Make the model/output/lowering seam traceable

Concrete behavior to preserve:

- profile mappings and exact-turn runtime domains remain unchanged;
- `CompiledModelSurface::lower` remains the only surface-to-canonical boundary;
- the executor still receives only `Action`;
- existing scripted semantic tests remain available as focused core-loop tests.

Smallest intended design improvement:

```text
Model::generate
      │
      ▼
ModelOutput { presentation, text, usage }
      │
      ▼
CompiledModelSurface::lower
      │
      ├──► typed lowering failure
      ▼
Action
```

Move lowering out of model adapters and into the harness loop so the trace can distinguish:

- transport/model failure;
- malformed output;
- presentation mismatch;
- semantic contract violation during lowering;
- valid canonical action later rejected by a refreshed contract;
- stale-world executor failure.

Do not introduce a `Profile` trait yet. The existing closed `ModelProfile` plus `CompiledModelSurface` has exactly two concrete presets and already provides exhaustive behavior. Add a trait only when a third implementation or duplicated behavior forces it.

Tests first:

1. raw output and successful lowering are both recorded;
2. invalid output produces a trace entry without executor dispatch;
3. wrong presentation remains distinct from malformed syntax and semantic contract rejection;
4. the same canonical action produced by tools and shell surfaces reaches the same executor behavior;
5. scripted canonical-action tests remain possible without fabricating raw model text.

## Phase B — Typed context blocks and observation rendering

Replace the monolithic projection internals with typed blocks while retaining a rendered boundary:

```rust
enum ContextBlock {
    System(String),
    Task(String),
    WorkspaceSummary(WorkspaceSummary),
    FileContents(FileSnapshot),
    Observation(RenderedObservation),
    History(Vec<HistoryItem>),
}
```

Add a small in-memory `ContextConfig` only:

- workspace view: none, top-level, or full;
- bounded observation history;
- structured or native-like observation rendering.

No TOML yet. Profiles select concrete context/result behavior in Rust so the ablation is reproducible and exhaustive.

Tests must retain the central property: a short context may coexist with a complete 1,000-file read domain. Adding text to context cannot mint references; hiding text cannot remove authoritative actions.

## Phase C — Experimental compiler modes

Represent the experiment explicitly:

```rust
enum ConstraintMode {
    Unconstrained,
    Static,
    Dynamic,
}
```

- `UnconstrainedCompiler` exposes the selected surface without runtime-domain token constraints; defensive lowering and executor checks still apply.
- `StaticSchemaCompiler` represents the static-syntax condition but must return
  a typed unsupported error until a real decoder/schema transport can enforce
  the stable action syntax and argument types.
- `DotTxtCompiler` compiles live file/test/revision/substring domains when the real API is known.

Do not let compilers own knowledge, context, profiles, execution, or observation rendering. They receive an already instantiated surface/contract and return the model-consumable compiled artifact.

The first dynamic integration scope is only readable file references, runnable test references, edit file/revision, and edit search substrings.

## Phase D — One real model adapter

Keep `ScriptedModel` for deterministic tests. Add one real adapter for one selected local endpoint after inspecting its actual transport and constraint API. Do not create provider registries, inheritance, generic auth, cloud fallback, or an async framework before that concrete adapter establishes the requirements.

The adapter must return raw `ModelOutput` plus timing/usage data. It must not lower actions or mutate knowledge.

The exact endpoint/model is a required implementation input before this phase begins.

## Phase E — Trace and microbenchmark spine

Introduce serializable `TurnTrace` and `Trajectory` values with a versioned JSON/JSONL persistence format:

- task and task identifier;
- workspace revision before/after;
- exact typed context blocks and rendered context;
- semantic `ActionContract`;
- resolved profile identity;
- model-facing surface description;
- constraint mode and compiled-surface summary;
- raw `ModelOutput`;
- lowered canonical action or typed lowering failure;
- typed observation/executor failure;
- wall-clock timing and model usage.

Start with 10 surgical tasks that validate the evaluator itself, then grow to roughly 50. Initial scoring categories:

- nonexistent/similarly named file references;
- nonexistent/stale test references;
- stale edit revisions;
- missing or duplicate edit search spans;
- premature fixed completion;
- unnecessary discovery despite ambient knowledge;
- full, summary, and minimal context projections.

Every score must be mechanical. Avoid a benchmark task whose only label is final prose quality.

## Phase F — Thin experiment CLI

Only after phases A–E, add the smallest CLI needed for reproducible runs:

```text
harness run --model MODEL --profile tools --constraints dynamic TASK
harness eval --model MODEL --profiles tools,shell --constraints none,static,dynamic SUITE
harness inspect RUN --turn 7
```

Flags select closed Rust values. No profile TOML, inheritance, model registry, marketplace, TUI, or general session system in the research V0.

## Bash decision

The proposed research plan includes a canonical `Bash` escape hatch while also listing general shell semantics as a non-goal. Treat this as an experimental design decision, not an automatic implementation step.

The smallest safe sequence is:

1. keep known `cat`, `rg`, and `pytest` spellings mapped to typed semantic actions;
2. measure unsupported-command attempts as model outputs without executing them;
3. add canonical `Bash` plus a typed generic result only if the baseline experiment requires it;
4. define isolation, permission, cwd, environment, timeout, output limits, and filesystem-delta observation before enabling real subprocess execution.

Do not silently fall through to shell execution during command parsing.

## Updated non-goals

- TOML profile inheritance and model registries before the profile playground phase;
- multi-agent orchestration, planners, critics, reflection, skills, MCP, connectors, durable sessions, event sourcing, SQLite, queues, schedulers, browser, GitHub actions as agent tools, LSP/debugger integrations, cloud fallback, and TUI;
- generic knowledge/fact systems;
- general shell parsing or unbounded subprocess execution;
- repo/workspace restructuring for hypothetical scale.

## Verification and publication

Each implementation phase follows tests first, focused checks, documentation, warning-denying full CI commands, Rustdoc, and pre-commit. After the agreed research slice is implemented and green, create the intentional initial commit and private `rlouf/harness` repository requested earlier, push `main`, and verify GitHub Actions.

## Review boundary

This revision interprets the research roadmap as superseding the previous request to implement TOML profile inheritance and a model registry immediately. The first concrete code slice is Phase A: make raw model output, lowering, and pre-executor failures first-class and traceable while preserving the typed semantic core. The first real-model phase remains blocked on choosing the actual local endpoint/model rather than inventing an API.

## Phase A implementation checkpoint

Implemented the approved model/output/lowering seam:

- `Model::generate` returns `ModelGeneration`, separating production-style raw `ModelOutput` from the trusted canonical `ScriptedModel` test seam.
- `ModelOutput` preserves the explicit presentation, exact text, and optional token usage.
- every compiled constraint exposes its exact-turn `CompiledModelSurface`; the harness owns lowering and never asks a model adapter to interpret semantic actions;
- trace outcomes distinguish model failure, lowering failure, canonical selection, contract rejection, finish, executor failure, and typed observation;
- malformed JSON, unknown typed-shell labels, and presentation mismatches are traced before executor dispatch;
- equivalent JSON and typed-shell reads lower to the same canonical action and typed observation;
- historical semantic-loop, ambient refresh, and stale-world behavior remains unchanged.

The next implementation phase is typed context blocks and observation rendering. The first real-model phase still requires choosing and inspecting one concrete endpoint rather than inventing a provider abstraction.

## Phase B implementation checkpoint

Implemented the approved typed-context and observation-rendering slice:

- `ContextConfig` is closed in-memory data selecting `WorkspaceView::{None, TopLevel, Full}`, a bounded count of recent observations, and `ObservationFormat::{Structured, NativeLike}`;
- `ModelProfile` owns the resolved context configuration independently of its action surface;
- `ModelContext` is an ordered sequence of typed task, workspace, inspected-file, and observation-history blocks with omission counts kept as typed data rather than sentinel entries;
- the complete `ActionContract` remains derived only from `KnowledgeState`, so hiding or expanding workspace context cannot grant or revoke actions;
- recent observations are derived from the ordered trace, not reconstructed from domain-specific knowledge collections, and only the current contiguous workspace segment is eligible;
- workspace-history epochs advance immediately after ambient reduction, so an identity transition cannot be hidden by a later compiler failure and resurrect older history;
- exact-turn contracts are borrowed only while resolving native-like labels; the resulting model context retains rendered projection data rather than complete executable domains;
- structured ambient observations expose counts rather than complete file, edit-policy, and test domains;
- every `TraceEntry` now stores the exact typed `ModelContext` supplied to the model, its digest, and the workspace identity that scoped the turn;
- structured and native-like rendering cover every executor observation variant, while rendered text is never reduced back into authoritative knowledge.

Deliberately deferred: arbitrary block transforms, system/prompt blocks, provider roles, per-observation token budgets, summarization, generic conversation history, profile files, and persistent trajectories. Phase C is the next planned slice: represent unconstrained, static-schema, and knowledge-derived dynamic compiler conditions without changing semantic contracts or executor checks.

## Phase C implementation checkpoint

Implemented the experimental compiler-mode boundary without claiming an
unavailable decoder integration:

- `ConstraintMode::{Unconstrained, Static, Dynamic}` belongs to compilers and compiled artifacts, not model profiles;
- `UnconstrainedCompiler` is a real baseline that supplies no generation-time constraint while retaining the exact-turn surface for defensive lowering;
- `TestingConstraintCompiler` self-identifies as unconstrained and remains the deterministic history-preserving test seam;
- `StaticSchemaCompiler` and `DotTxtConstraintCompiler` are distinct typed unsupported boundaries with uninhabited placeholder artifact types;
- every successful compiled artifact reports its applied mode, and the harness rejects requested/compiled mode disagreement as `CompilerError::ModeMismatch`;
- trace entries record the requested constraint mode and now include typed compiler failures before model or executor dispatch;
- compiler-failure turns still participate in workspace chronology without contributing observation history;
- every mode keeps the same independently derived `ActionContract`, defensive lowering, canonical-action validation, and executor race checks.

The three modes are now honest, traceable run conditions, but they are not yet
a three-way decoding ablation. Only the unconstrained condition can execute.
Static and dynamic comparisons become meaningful after one real model/decoder
adapter consumes the corresponding compiler artifacts.

## Phase D plan — OpenAI-compatible model adapter

### Decision

Implement one synchronous `OpenAiChatCompletionsModel` against an
OpenAI-compatible API base URL, appending the standard `/chat/completions`
operation.

OpenAI recommends the Responses API for new OpenAI-native projects. This first
adapter deliberately uses Chat Completions because the experiment also needs to
run against local and hosted OpenAI-compatible servers. Chat Completions is the
smallest widely implemented common transport. A Responses adapter should be a
separate concrete adapter rather than a protocol switch hidden inside this one.

The implementation will follow the current official request/response schema:

- https://api.openai.com/v1/chat/completions
- https://developers.openai.com/api/docs/guides/function-calling

No live API key or remote request is required for this phase. Authentication is
optional runtime configuration, and all tests use a local fake HTTP server.

### Behavior that must remain unchanged

- `Model<Constraint>::generate` produces one `ModelGeneration` per turn.
- production model adapters return `ModelGeneration::Output`, never the
  test-only `Canonical` variant;
- the adapter does not deserialize provider text into `Action`, consult
  `KnowledgeState`, lower output, validate the `ActionContract`, or execute
  side effects;
- the harness lowers exact output through the exact-turn
  `CompiledModelSurface`, checks the independent semantic contract, and then
  dispatches through the executor;
- raw output that contains a hallucinated reference remains raw output until
  the surface rejects it;
- one model failure remains one typed `TraceOutcome::ModelFailure` with no
  executor dispatch.

### Smallest stable interface

Add a provider-neutral raw call plus a concrete adapter and configuration in
the existing `src/model.rs`:

```text
ModelEmission::{Text, Call}
SurfaceCall
OpenAiChatCompletionsModel
OpenAiChatCompletionsConfig
BearerToken
ModelTiming
```

`SurfaceCall` preserves the provider-emitted function name, exact argument JSON
string, and optional provider call ID. It is not a canonical `Action` and it
cannot mint typed references. `CompiledModelSurface::lower_output` owns both
text lowering and call lowering against its exact-turn contract.

`OpenAiChatCompletionsConfig` owns private, validated values for:

- the API base URL resolved once to the complete Chat Completions endpoint;
- the non-empty model identifier;
- an explicit optional system prompt;
- an optional bearer token supplied by the caller;
- a bounded request timeout and response-body limit.

`BearerToken` has a redacted `Debug` implementation. The adapter does not read
environment variables, log authorization headers, or include credentials in
errors. It performs no automatic retries, redirects, streaming, provider
registry lookup, organization/project routing, or cloud fallback.

The adapter implements only:

```text
Model<UnconstrainedConstraint>
```

Do not use a blanket `Model<C: CompiledConstraint>` implementation. Such an
implementation would silently ignore future static or dynamic compiler payloads
and prevent later specialized implementations from owning their real decoder
transport.

The request contains:

- the configured model;
- at most one explicit system message;
- one user message containing `ModelContext::render()`;
- `n = 1` and non-streaming output;
- five provider-native function definitions using human-readable path and test
  labels;
- `tool_choice = required`, `parallel_tool_calls = false`, and broad static
  argument schemas;
- no prompt-emulated runtime domains or current file/test enum values.

The first adapter supports the structured action profile and requires exactly
one provider-native function call. It rejects the hybrid profile before network
access. Guessing a presentation from text prefixes would move ambiguous profile
interpretation into the provider adapter.

On success, the adapter preserves the exact function name and argument JSON as
`ModelEmission::Call(SurfaceCall)`. It maps provider `prompt_tokens` and
`completion_tokens` to `ModelUsage` and records request wall time as optional
`ModelTiming`. Timing and provider call IDs are observational metadata and
cannot affect action lowering.

The exact-turn surface resolves human labels while lowering:

```text
SurfaceCall { name: "read", arguments: { file: "src/retry.rs" } }
    -> exact label lookup in the compiled ActionContract
    -> Action::Read(Read { file: FileRef(7) })
```

Unknown and ambiguous labels remain typed lowering failures. The OpenAI adapter
does not consult the contract or synthesize opaque `file_7`/`test_3` values.

### Typed failures

Extend `ModelError` with owned, cloneable, equality-comparable variants rather
than exposing an HTTP-client error type:

- invalid endpoint/model/token configuration;
- unsupported action surface;
- transport failure;
- non-success HTTP status with a bounded remote error/body summary and optional
  request ID;
- oversized response;
- malformed JSON response;
- missing or multiple choices;
- missing, multiple, or mixed executable calls;
- incomplete output such as length, content-filter, refusal, or tool-call
  responses without exactly one call.

Errors must never include the bearer token. Non-success and malformed bodies
are bounded before entering a trace.

### Transport

Add `ureq` with JSON support. It matches the existing synchronous `Model` trait,
uses a reusable agent, and avoids adding an async runtime solely for one HTTP
request. Configure it to preserve non-success response bodies for typed errors,
disable redirects, and enforce explicit time and body limits.

The tradeoff is deliberate: synchronous generation keeps the current harness
simple, but blocks the calling thread. Revisit async only after a concrete
parallel or streaming requirement exists.

### Tests first

Use a small `std::net::TcpListener` fake server in existing Rust test files; do
not add a mock-server framework or make a remote request.

Transport tests must cover:

1. exact request path, method, content type, model, messages, and rendered
   context;
2. optional bearer authentication without exposing the token through `Debug`;
3. exact function name/argument/call-ID preservation plus usage and timing
   mapping;
4. unknown response fields accepted for compatible servers;
5. hybrid profile rejection before network access;
6. refused connection and timeout as transport failures;
7. `401`, `429`, and `500` responses with bounded remote errors and request ID;
8. malformed JSON, zero/multiple choices, zero/multiple calls, mixed text and
   call output, incomplete finish reasons, and oversized bodies;
9. invalid configuration rejected before request dispatch.

Add one harness-level fake-endpoint test proving:

```text
HTTP function call
    -> ModelGeneration::Output
    -> exact-turn surface lowering
    -> independent contract validation
    -> typed executor observation
```

Add a second harness-level case where valid HTTP contains a well-formed call
with an unknown path. It must become a lowering failure rather than an adapter,
contract, or executor failure.

### One vanilla/dynamic path

Do not synthesize tagged JSON from OpenAI `tool_calls` and claim it is exact raw
model text. Both vanilla and dynamic runs use the same provider-neutral call
and exact-turn lowering path:

```text
ActionContract
    -> CompiledModelSurface + optional decoder constraint
    -> model-facing function definitions
    -> SurfaceCall
    -> exact-turn label resolution
    -> canonical Action
    -> executor
```

The vanilla condition exposes broad string schemas and rejects invalid labels
after generation. The dynamic condition compiles the same human-readable label
domains into generation-time constraints. No second semantic action or
execution path is introduced.

### Verification

Run focused adapter and harness tests first, then:

```text
cargo +stable fmt --all -- --check
RUSTFLAGS='-D warnings' cargo +stable check --all-targets --locked
cargo +stable test --all-targets --locked
cargo +stable test --doc --locked
RUSTFLAGS='-D warnings' cargo +stable clippy --all-targets --all-features --locked -- -D warnings
RUSTFLAGS='-D warnings' cargo +stable doc --no-deps --locked
rust-analyzer diagnostics .
rust-analyzer analysis-stats .
uvx pre-commit run --all-files
```

The Claude Code planning check was attempted and returned no usable response.
Three independent repository reviews agreed on preserving transport-only model
ownership, exact raw output, harness-owned lowering, local fake-server tests,
and a synchronous Chat Completions baseline.

### Phase D implementation checkpoint

Implemented the provider-neutral `ModelEmission::{Text, Call}` boundary,
exact-turn `SurfaceCall` lowering, the synchronous OpenAI-compatible adapter,
bounded typed failures, optional redacted bearer authentication, request usage
and timing capture, fake HTTP tests, and harness-level reference-safety tests.

The live baseline passed through the real harness using:

```text
base URL: http://127.0.0.1:8080/v1
model: mlx-community/Qwen3.8-27B-4bit
```

The model selected `read("src/model.rs")`; the compiled turn surface resolved
the path to the existing `FileRef`, and the executor returned a typed
`ReadResult`. The vanilla adapter exposes broad schemas, while future static
and dynamic compilers can constrain the same surface labels without adding a
second model, action, lowering, or execution path.

## Phase E — Small runnable CLI

### Verified starting point

The OpenAI-compatible model path was tested in two ways against:

```text
base URL: http://127.0.0.1:8080/v1
model: mlx-community/Qwen3.8-27B-4bit
```

A direct Chat Completions request confirmed native function calls. The ignored
Rust smoke test then exercised the actual `AgentHarness`: Qwen selected
`read("src/model.rs")`, the exact-turn surface resolved the path to the
authoritative `FileRef`, and the executor returned a typed `ReadResult`.

### Goal

Add the smallest command that can run the existing vanilla harness against a
real repository and OpenAI-compatible model without creating a separate CLI
execution path:

```text
CLI parsing
    -> FilesystemWorkspace
    -> OpenAiChatCompletionsModel
    -> UnconstrainedCompiler
    -> ModelProfile
    -> AgentHarness::step
```

The CLI owns construction, a turn budget, progress rendering, and process exit
status. It does not lower model output, validate actions, execute side effects,
or update knowledge.

### Proposed command

```bash
harness run \
  --task "Inspect src/model.rs and explain whether a change is needed." \
  --base-url http://127.0.0.1:8080/v1 \
  --model mlx-community/Qwen3.8-27B-4bit \
  --max-turns 20
```

V0 arguments:

| Argument | Behavior |
| --- | --- |
| `run` | Leaves room for later `inspect` and `eval` commands without implementing them now. |
| `--task TEXT` | Required explicit task. Task files and stdin can be added after a concrete need. |
| `--base-url URL` | Required OpenAI-compatible API base URL. No provider registry or fallback. |
| `--model ID` | Required exact server model identifier. |
| `--max-turns N` | Non-zero hard limit, default 20, enforced by calling the existing one-action `step` method. |
| `--bearer-token-env NAME` | Optional explicit environment-variable name. The secret value is never accepted as a CLI argument or printed. |

The repository is always the process's current working directory. Targeting a
different repository means changing directory before invoking the harness. V0
does not expose a redundant `--repo` option.

The only real adapter currently supports the tools profile, so V0 selects that
profile directly rather than exposing a one-value `--profile` option.

Do not bake the local Qwen endpoint or model into product defaults. They should
appear in documentation and manual smoke commands only.

### Profile used by the command

The current default `ModelProfile` shows no observation history. That was
appropriate for early context-ablation tests but is not sufficient for a real
multi-turn model: after `Read`, Qwen must see the returned file contents on the
next turn.

The `tools` CLI preset should therefore remain an ordinary `ModelProfile` but
use an explicit useful context configuration:

```text
identity: generic-tools
action surface: StructuredJson/provider-native tools
workspace view: TopLevel
history observations: 8
observation format: NativeLike
```

This changes only model context. The full file domain remains in the semantic
contract. Do not change `ModelProfile::default` or the existing ablation tests.

Eight observations is a reversible starting point, not a token-budget policy.
Read results are not yet size-bounded, so very large files can still make a
later prompt too large. Context payload budgeting remains a separate design
problem.

### Turn loop and output

The command must call `AgentHarness::step` rather than duplicate `run`:

```text
for turn in 1..=max_turns
    step(task)
    print one concise typed progress line to stderr
    if Finished
        print final status and summary to stdout
        return status-derived exit code

return turn-limit failure
```

Progress should be derived from the newest `TraceEntry`, with explicit matching
over action and outcome variants. Do not print raw prompts, file contents,
bearer tokens, or `Debug` dumps by default.

V0 stdout:

```text
status: no_change_required
summary: The requested file does not need a change.
turns: 2
```

V0 process status:

| Exit code | Meaning |
| --- | --- |
| `0` | `fixed` or `no_change_required` |
| `1` | configuration, workspace, model, lowering, contract, or executor failure |
| `2` | explicit `blocked` finish or exhausted turn budget |

Persistent JSON/JSONL trace output should wait until `TraceEntry` and its
closed child types have an intentional serialization design. V0 retains the
complete in-memory trace and prints only a small human progress view.

### Edit behavior

The V0 CLI exposes `Edit` for every ordinary file in the observed repository.
There is no CLI permission flag, approval request, glob, or per-path allow-list.
This is an explicit bootstrap behavior, not a general authorization design.

An observed file is not immediately editable. The semantic preconditions
remain unchanged:

```text
file exists in the current ambient observation
    AND its contents were read at the current revision
    AND search is a unique, non-empty exact snapshot substring
```

The executor still rechecks the current revision immediately before writing,
rejects stale edits, refuses symlink escapes, and writes only inside the
workspace root. Removing an approval step does not remove these world-integrity
checks.

Keep this implementation concrete. Add an all-observed-files editable
constructor/mode to `FilesystemWorkspace`; do not introduce a generic approval
or permission framework. The existing exact-path constructor remains useful
for workspace-level policy tests.

### Current filesystem test limitation

`FilesystemWorkspace::observe` returns no discovered tests and
`FilesystemWorkspace::run_tests` is explicitly unsupported. Therefore:

```text
RunTests domain = empty
Finish(Fixed) = unavailable
```

The CLI must not weaken this evidence policy. It can read, search, and edit real
files, but it can only finish honestly as `no_change_required` or `blocked`
until typed filesystem test discovery/execution can establish passing evidence
for the current workspace revision.

Do not add arbitrary shell execution merely to make the demo finish fixed.

### Implementation boundary

Recommended concrete shape:

1. Add `clap` derive support for closed parsing, generated help, and non-zero
   turn validation. This is justified local machinery for the requested CLI,
   not a general configuration framework.
2. Add one thin Rust binary target. All semantic work continues through public
   library types.
3. Keep CLI-only configuration, output rendering, and exit-code mapping in the
   binary until a second caller demonstrates a reusable library boundary.
4. Add executable integration tests to the existing Rust test suite using a
   local fake OpenAI server and a temporary repository.
5. Add the exact local Qwen command to the README and run it manually after
   deterministic tests pass.

The repository instruction to edit existing files conflicts with the physical
requirement for a new Rust binary target: there is no existing binary source
file. Implementation therefore requires explicit approval to add
`src/main.rs`; reusing a library module as a binary target would create a worse
and misleading structure.

### Tests first

Lock these behaviors before implementation:

1. help text exposes only implemented V0 choices;
2. missing task/base URL/model and zero turn limits fail before workspace or
   network access;
3. every currently observed ordinary repository file enters ambient edit
   policy without a CLI authorization flag;
4. an edit remains unavailable before the file's current revision is read;
5. an exact read-then-edit trajectory changes only the selected workspace file;
6. stale, ambiguous, missing, and escaping edits retain their existing typed
   rejection behavior;
7. a fake provider `Finish(NoChangeRequired)` produces stdout and exit `0`;
8. a fake provider `Finish(Blocked)` produces exit `2`;
9. repeated non-finish actions stop exactly at the turn budget;
10. a bearer token is read only from the explicitly named environment variable
   and does not enter output;
11. the command's model output still goes through `SurfaceCall`, exact-turn
    lowering, the semantic contract, and the executor.

### Explicit non-goals

- TOML profiles, inheritance, registry, or model aliases;
- implicit `.env` or provider credential lookup;
- task files, stdin tasks, interactive prompting, or a TUI;
- static/dynamic constraint selection before a real compiler exists;
- shell execution, test discovery, or test command configuration;
- JSON trace persistence, replay, or eval commands;
- retries, streaming, cancellation orchestration, or background sessions.

### Approved implementation choices

- add the necessary `src/main.rs` binary target;
- accept `--task TEXT` without stdin in V0;
- use the fixed useful tools/context preset;
- use the current working directory as the repository;
- expose edits for every observed ordinary repository file without a CLI
  authorization option.

The required Claude Code second-opinion attempt hung without returning a
response and was terminated. The design above is based on the concrete current
workspace, model, profile, compiler, and harness APIs.

### Phase E implementation checkpoint

Implemented the approved CLI as a thin composition root:

- `harness run` uses the current working directory and accepts only the task,
  OpenAI-compatible endpoint, model identifier, turn limit, and optional bearer
  token environment-variable name;
- `FilesystemWorkspace::new_editable` gives every currently observed ordinary
  file the same edit policy while retaining read-before-edit, exact-revision,
  exact-search, workspace-root, and symlink checks;
- every provider response still lowers through the exact compiled model surface
  into a canonical typed action before the executor sees it;
- CLI integration tests cover the public help surface, successful and blocked
  finishes, turn exhaustion, and zero-turn rejection;
- a real run against `mlx-community/Qwen3.8-27B-4bit` at
  `http://127.0.0.1:8080/v1` read `Cargo.toml` and correctly finished
  `no_change_required` in two turns without changing a file.

---

# Prototype residue cleanup plan

## Observations

- The superseded prototype sources, tests, packaging, and generated artifacts
  are already gone.
- Early sections of this planning record preserve obsolete prototype and
  migration details. Later sections contain stale verification clauses for the
  removed reference suite.
- The V0 hybrid profile intentionally spells `RunTests` as
  `pytest TEST [TEST ...]`. The compiled typed-shell surface enforces that exact
  spelling and lowers it to the canonical typed action without executing shell
  text.
- Language-specific paths, test labels, and ignored cache directories describe
  repositories the Rust harness can operate on; they are not remnants of a
  second implementation.
- The worktree was clean before this plan was added. The current branch tracks
  its matching branch in the existing private remote.
- The required external second-opinion command hung without returning a result
  and was terminated. Two independent read-only repository audits agreed on
  the affected code, tests, documentation, and historical notes.

## Smallest coherent change

1. Keep the V0 typed-shell command, target-repository examples, and cache
   exclusions unchanged. Do not add a configurable test-command abstraction
   before a second concrete profile needs one.
2. Remove superseded prototype and migration sections as units rather than
   rewriting history inaccurately.
3. Delete stale references to the removed reference suite from retained plans
   and verification checkpoints.
4. Verify that no removed source, test, packaging, or generated artifact has
   returned and that active documentation describes only the Rust runtime.
5. Run formatting, all-target checks and tests, doctests, warning-denying
   Clippy, documentation generation, and pre-commit.
6. Commit only this reviewed cleanup and push the current tracked branch. Do
   not create a pull request because none was requested.

## Tradeoff

The checked-out planning record loses obsolete implementation history, which
remains recoverable through Git. In return, current contributors no longer see
verification instructions for a suite that does not exist. Keeping the V0
command spelling hard-coded avoids a profile configuration abstraction with
only one concrete value.

## Stop point

Remi approved the narrowed scope: retain the V0 command vocabulary and remove
only references to the deleted implementation and migration.

## Implementation checkpoint

Removed the three superseded opening plans and stale verification clauses for
the retired reference suite. The V0 typed-shell spelling, target-repository
examples, and cache exclusions remain unchanged. All Rust, Rustdoc, Clippy,
documentation, and pre-commit gates pass.
