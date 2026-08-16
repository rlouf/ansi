# Agent policies, model profiles, and typed action surfaces

Status: state-refined exact-turn lowering for two presets implemented; token-level .txt integration pending

## Summary

The harness semantics should be model-independent. The language through which a
particular model experiences those semantics should be selected by a model
profile. A stateful `AgentPolicy` selects that profile and narrows the semantic
action space independently on every turn.

For example:

```text
semantic action
    RunTests { tests: [test_17] }

shell-oriented profile        tool-oriented profile
    pytest tests/test_retry.py::test_timeout
                              {"tool":"run_tests","arguments":{"tests":["test_17"]}}
```

Both emissions lower to the same typed `Action`, use the same executor, and
produce the same typed `TestRunResult`. They are alternative serializations of
one capability, not different harness architectures.

The existing Rust `Action` and `Observation` enums are the canonical internal
DSL. The DSL is data, not another model-facing text syntax. The implemented
surface boundary is narrower than the future formats shown here:

```text
MODEL-SPECIFIC SURFACE
shell / JSON tools / XML / native protocol
                │       ▲
          lower │       │ render
                ▼       │
      Action + Observation algebra
                │
         semantic executor
                │
              world
```

Typed shell is the first alternative surface implemented over this DSL. It is
not an architectural preference for Bash.

## Design principle

> Harness semantics are model-independent; the model-facing action language is
> a swappable model profile.

Models are post-trained against different chat templates, tool conventions,
names, result formats, and turn semantics. The best interface is therefore an
empirical property of a `(model, profile)` pair, not a universal harness rule.

```text
KnowledgeState ──► semantic ActionContract
semantic ActionContract + KnowledgeState + PolicyState
                         │
                         ▼
                  AgentPolicy::plan
                    ├──► ModelProfile
                    └──► ActionSpaceRefinement

semantic ActionContract + ActionSpaceRefinement ──► EffectiveActionContract
KnowledgeState + ModelProfile ──► ModelContext
EffectiveActionContract + ModelProfile ──► compiled surface

ModelContext + compiled surface ──► model ──► emission
emission + EffectiveActionContract ──► lower and validate ──► Action
Action ──► Executor ──► typed outcome ──► knowledge reduction + policy transition
```

`ActionContract` remains independent from the profile. It says which semantic
actions and runtime values are valid. Policy refinement may only select a
subset. Resolution materializes the normalized `EffectiveActionContract` used
by both model-surface compilation and post-generation validation. The selected
profile chooses how that effective domain is represented to one model.

## Canonical internal DSL

The canonical DSL is the closed typed algebra already used by the harness:

```rust
enum Action {
    Read(Read),
    Search(Search),
    Edit(Edit),
    RunTests(RunTests),
    Finish(Finish),
}

enum ActionKind {
    Read,
    Search,
    Edit,
    RunTests,
    Finish,
}

enum Observation {
    WorkspaceObserved(WorkspaceObserved),
    ReadResult(ReadResult),
    SearchResult(SearchResult),
    EditResult(EditResult),
    TestRunResult(TestRunResult),
    StaleRevision(StaleRevision),
    EditRejected(EditRejected),
}
```

The static Rust types define semantic shape. `ActionContract` supplies their
complete, currently valid semantic inhabitants. `ActionSpaceRefinement` can
only narrow them, and `EffectiveActionContract` stores the resolved result. A
surface must lower into this algebra and pass the same effective-contract and
executor checks as every other surface.

Adding a surface spelling does not add a capability. Adding a capability
requires an explicit semantic action, typed result, executor behavior, reducer
behavior, and contract policy.

## State-refined agent policy

`AgentPolicy` is immutable Rust configuration with separate mutable,
serializable episode state. Each turn it receives the current authoritative
knowledge and semantic contract, then returns a model profile and an
`ActionSpaceRefinement`. After the turn, it computes a new state from a typed
`PolicyEvent`:

```rust
pub trait AgentPolicy {
    type State: Serialize + DeserializeOwned;

    fn identity(&self) -> Result<PolicyIdentity, PolicyError>;
    fn initialize(&self, episode: &EpisodeSpec) -> Result<Self::State, PolicyError>;
    fn plan(
        &self,
        state: &Self::State,
        turn: PolicyTurn<'_>,
    ) -> Result<PolicyPlan, PolicyError>;
    fn update(
        &self,
        state: &Self::State,
        event: &PolicyEvent,
    ) -> Result<Self::State, PolicyError>;
}
```

The pure `update` return value makes transitions atomic: an error leaves the old
checkpoint intact. Events describe outcomes such as observations, stale or
rejected actions, execution or compiler/model/lowering failures, completion,
and workspace identity changes. A policy therefore cannot treat an emitted but
rejected edit as a successful transition.

The refinement algebra is deliberately closed and typed. Each canonical tool
is inherited, disabled, or constrained. Collection domains can allow any
subset, a subset of an explicit set, or exactly one explicit set; string
domains can narrow finite values and Unicode-scalar length bounds. Test
collections are unique and canonically ordered. Requiring a full test suite
after a change is expressed as an exact `RunTests` domain, not as a prompt
instruction.

Resolution rejects invalid bounds, unknown semantic references or statuses,
empty exact selections, infeasible dependent edit domains, duplicate test
references, and an empty total action space. It produces:

```text
PolicyResolution
  semantic:   ActionContract
  refinement: ActionSpaceRefinement
  effective:  EffectiveActionContract
```

Only `effective` reaches codecs, compiler backends, provider schema generation,
lowering, and defensive validation. This keeps three failure boundaries
distinct: policy implementation failures, invalid refinement resolution, and
compiler inability to represent a normalized constraint. None falls back to a
broader action space.

Policy state expresses control intent; `KnowledgeState` continues to express
authoritative world facts. A policy can hide tools, narrow currently valid
argument values, and select a model profile. It cannot create tools,
references, revisions, permissions, or evidence.

V0 constrains model-selected actions only. A policy can force tests to be the
model's next action by exposing only the required `RunTests` domain, but it does
not execute tests automatically. Policy-selected automatic actions, multiple
model calls in one turn, custom tools, dynamic policy loading, arbitrary Rust
predicates, regex/general constraint languages, reward hooks, and arbitrary
shell execution remain outside this boundary.

## Model profile as harness ABI

A model profile describes how one model sees and speaks to the semantic
harness. The policy selects it before context projection for that turn. The
implemented V0 contains the action surface plus the context choices used by the
current ablations:

```rust
struct ModelProfile {
    identity: ProfileIdentity,
    context: ContextConfig,
    action_surface: ActionSurfaceProfile,
}

struct ContextConfig {
    workspace_view: WorkspaceView,
    history_observations: usize,
    observation_format: ObservationFormat,
}

enum ActionSurfaceProfile {
    StructuredJson,
    HybridTypedShell,
}

enum ActionPresentation {
    StructuredJson,
    TypedShell,
}
```

`ActionSurfaceProfile::presentation_for` is a total mapping over the closed
`ActionKind` enum. Adding a canonical action therefore forces every profile
preset to select a presentation:

| Profile | Read | Search | Edit | RunTests | Finish |
| --- | --- | --- | --- | --- | --- |
| `StructuredJson` | JSON | JSON | JSON | JSON | JSON |
| `HybridTypedShell` | shell | shell | JSON | shell | JSON |

Future experiments may add independent dimensions such as:

```rust
struct ModelProfile {
    identity: ProfileIdentity,
    context: ContextConfig,
    action_surface: ActionSurfaceProfile,
    results: ResultProfile,
    prompt: PromptProfile,
    turn: TurnProfile,
    decoding: DecodingProfile,
}
```

That larger shape remains a design direction, not an implemented Rust API. New
fields should enter only when a concrete ablation uses them.

A profile may control:

- context projection and which already-authoritative summaries are shown;
- action names, syntax, serialization, and aliases;
- how typed observations are rendered back to the model;
- system/tool instructions and examples;
- one-action, multi-call, or parallel-call surface conventions;
- whether compilation applies syntax-only, runtime-domain, or stateful
  constraints.

These are selectable only when the harness implements the corresponding
semantics. V0 implements closed workspace views, bounded typed-observation
history, structured/native-like observation projection, and the two action
surfaces. The bootstrap still permits exactly one semantic action per model
iteration; a profile cannot enable hidden multi-action execution merely by
declaring a different turn convention.

A profile must not:

- execute an action;
- mutate `KnowledgeState`;
- redefine what `Read`, `RunTests`, `Edit`, or `Finish` mean;
- mint `FileRef`, `TestRef`, revision, or evidence values from model text;
- bypass `EffectiveActionContract` validation or executor race checks;
- upgrade unstructured output into typed evidence without an adapter that can
  establish it.

The boundary to defend is:

> A profile controls what the model sees and speaks; policy controls which
> semantically valid subset it may speak on this turn; neither changes what an
> action means.

This adopts the useful Zeta invariant—stable canonical capability semantics
behind model-facing profile adaptations—without importing Zeta's generic
capability registry, JSON-schema executor representation, or effect-delivery
system. In this harness the closed Rust `Action` algebra is the canonical
capability layer.

## Profile definition and runtime code

Declarative configuration may eventually describe common profiles. The V0
mapping is deliberately explicit Rust code: `ModelProfile` owns a closed
`ContextConfig` and one of two exhaustive action-surface presets, with no stable
configuration schema. The policy-selected profile and normalized action space
meet at one narrow runtime boundary:

```text
PolicyPlan.profile + EffectiveActionContract
      │
      ├──► profile-selected ModelContext
      │
      └──► CompiledModelSurface
              ├── model constraint
              ├── exact label/reference resolver
              ├── lower(ActionPresentation, text) -> Action
              └── render(Observation) -> ModelMessage
```

The resolved profile and compiled surface should be immutable for one turn.
Lowering must use the exact resolver created during compilation, never refreshed
knowledge.

## Independent profile dimensions

Profiles should not collapse every experiment into `shell | tools | hybrid`.
Useful dimensions include:

| Dimension | Example alternatives |
|---|---|
| Action surface | shell, typed functions, hybrid, custom DSL |
| Result surface | native stdout, structured, native plus typed summary |
| Context | minimal, repository summary, full tree, diagnostics, previous observations |
| Naming | `cat` vs `read` vs `read_file`; `pytest` vs `run_tests` |
| Serialization | shell words, JSON tools, XML, model-native calls |
| Prompt | system instructions, tool instructions, demonstrations |
| Turn semantics | one action, multiple calls, parallel calls |
| Generation enforcement | defensive-only, static, dynamic |

Keeping these knobs independent permits meaningful ablations. A result that
"shell beats tools" otherwise conflates syntax, prompt, naming, result
rendering, action count, and post-training expectations.

The implemented context dimension is deliberately small:

- `WorkspaceView::None`, `TopLevel`, or `Full` changes only ambient inventory
  visibility;
- a bounded observation count selects the newest ordered executor results;
- `ObservationFormat::Structured` or `NativeLike` changes only their rendering.

History is derived from the trace's ordered typed observations and scoped to
the current contiguous workspace identity. It is not reconstructed from
snapshot/search/test collections, and the projected history does not retain
the complete action contract used to resolve labels.

## Future declarative surface mappings

Once multiple concrete naming experiments reveal a stable schema, structural
mappings could become declarative:

```toml
[[action_surface.shell.commands]]
program = "cat"
maps_to = "read"

[[action_surface.shell.commands.arguments]]
position = 0
field = "file"
domain = "FileRef"
render = "path"
```

`render = "path"` means the model sees `src/retry.py`, while the compiled turn
resolver knows the selected value is `FileRef(17)`. Other surfaces may render
the same reference as `file_17` or another unique profile-defined label.

Aliases are also surface mappings. `pytest T`, `python -m pytest T`, and
`uv run pytest T` may all lower to `RunTests([T])` when a profile explicitly
declares those spellings. They do not create three executor capabilities.

Do not implement a generic mapping language until at least two concrete
surfaces reveal the stable schema. Initial Rust mappings should remain explicit
and boring.

## Typed shell as the first alternative surface

The implemented V0 profile experiment uses:

- a canonical shell-shaped codec for familiar read, search, and test
  operations;
- structured, revision-aware `Edit`;
- structured, evidence-aware `Finish`;
- no implicit fallback to arbitrary shell execution.

The authoritative `Action` and `Observation` algebra remains the semantic
center. Shell syntax is one possible encoding of that algebra.

## Motivation

The current harness proves that static Rust types and runtime-refined domains
can prevent cross-category references, stale edits, unknown tests, and
unsupported completion claims. Its initial model-facing representation is a
tagged structured action.

That representation may not be the most effective language for a coding model.
Models have extensive prior exposure to commands such as `cat`, `rg`, `pytest`,
and `git diff`. A short familiar command may require less adaptation and fewer
generated tokens than a bespoke function call while still denoting the same
typed operation.

The design question is therefore not "shell or typed actions." It is:

> Can a familiar command-shaped surface decode into typed actions whose valid
> inhabitants are still derived from authoritative state?

## Goals

- Preserve the existing typed `Action`, `Observation`, `KnowledgeState`,
  `ActionContract`, and executor boundaries.
- Let profiles expose familiar syntax suited to a model's post-training.
- Constrain paths and test names to authoritative runtime domains during
  generation.
- Decode generated text using the exact effective-contract snapshot against
  which it was compiled.
- Keep model-visible context bounded even when command argument domains are
  large.
- Preserve exactly one selected model action per harness step.
- Produce rich typed observations for recognized commands.
- Make profiles comparable while holding semantic actions, world, executor, and
  evaluation tasks fixed.

## Non-goals

- Implementing Bash.
- General shell parsing, expansion, or sandboxing.
- Pipes, redirects, command substitution, heredocs, globs, aliases, compound
  commands, loops, or conditionals.
- Inferring rich semantic evidence from arbitrary stdout.
- Replacing revision-aware edits with `sed`, `perl`, or shell redirection.
- Adding commands without a corresponding typed action and observation.
- Choosing or emulating the .txt/dotlambda API before inspecting its real
  compiler interface.
- Implementing profile discovery, a registry, inheritance, CLI management, or a
  community marketplace in the bootstrap.
- Loading policy code dynamically or selecting policies through the CLI.
- Letting a policy add custom tools or execute an action without a model turn.
- Assuming one profile is universally best for a model family.

## Core principle

Model syntax is not authoritative state.

```text
AUTHORITATIVE KNOWLEDGE
        │
        └──► semantic ActionContract
                       │
              + policy refinement
                       │
                       ▼
          EffectiveActionContract
                       │
                       ▼
                ConstraintCompiler
             ┌─────────┴──────────┐
             │                    │
    unconstrained baseline   static/dynamic
          (real)             (explicit stubs)
             │
             ▼
         model output
             │
             ▼
 model output + EffectiveActionContract
                       │
                       ▼
      exact-turn lowering and validation
                       │
                       ▼
                   typed Action
                       │
                       ▼
                    Executor
                       │
                       ▼
                typed Observation
```

The model may spell `src/retry.py`, but that text becomes `file_7` only when the
exact-turn effective surface contains an authoritative mapping for that path.
Mentioning a path in the task, file content, stdout, or prior prose does not
mint a `FileRef`. Today this is defensive post-generation validation; the
token-level static and dynamic compiler integrations remain explicit stubs.

## Typed-shell profile surface

The hybrid V0 profile assigns one explicit presentation to every canonical
action:

```text
typed shell       Read, Search, RunTests
structured JSON  Edit, Finish
```

The model adapter normalizes its provider response into `ModelOutput` with an
explicit `ActionPresentation`, exact text, and optional usage. The harness calls
`CompiledModelSurface::lower` against the compiled surface for that same turn.
The surface never guesses the presentation by trying parsers in sequence.
There is no `Command` action and no fallback to arbitrary shell execution.

### Initial command language

The first experiment should support only operations already represented by the
Rust action algebra:

```text
cat FILE
rg QUERY
pytest TEST [TEST ...]
```

Their semantic mapping is:

| Model command | Typed action | Runtime refinement |
|---|---|---|
| `cat FILE` | `Read` | `FILE` maps to a currently readable `FileRef` |
| `rg QUERY` | `Search` | `QUERY` is non-empty and search is currently available |
| `pytest TEST...` | `RunTests` | each `TEST` maps to a discovered `TestRef`; the list is non-empty |

`rg QUERY PATH` should wait until the harness has an explicit typed directory
or search-scope domain. `git diff` should wait for a typed diff action and
result. Familiar syntax alone is not sufficient reason to add an operation.

### Canonical shell words

Arguments should use a single canonical POSIX-like shell-word serialization so
paths and test names containing whitespace or quotes remain representable. The
command language is never passed to a shell; its decoder accepts the canonical
form generated by its codec.

Equivalent but noncanonical spellings do not need to be accepted initially.
Constrained generation should produce exactly one spelling for each valid
runtime value. This avoids implementing general Bash tokenization while
retaining familiar command appearance.

V0 uses `shell-words` for POSIX word splitting and joining. Decoding accepts an
input only when joining its parsed words reproduces the input exactly. Tests
lock spaces, apostrophes, literal metacharacters, and rejection of alternate or
operator-shaped spellings. This codec is not the future token-level compiler.

## Action-contract labels

The current `ActionContract` contains opaque `FileRef` and `TestRef` domains.
That is sufficient for JSON actions using `file_7` and `test_3`, but a shell
surface also needs authoritative human-readable spellings.

Those spellings must not come from `ModelContext`, because context is lossy and
bounded. They must not be resolved from mutable `KnowledgeState` after
generation, because the world may have changed since compilation.

The implemented contract carries labels for values already in the valid
domains:

```rust
pub struct ActionContract {
    pub readable_files: Vec<FileRef>,
    pub readable_file_labels: BTreeMap<FileRef, RelativePath>,
    pub editable_files: BTreeMap<FileRef, EditFileDomain>,
    pub runnable_tests: Vec<TestRef>,
    pub runnable_test_labels: BTreeMap<TestRef, String>,
    // existing search and finish policy
}
```

These maps are not prompt context. They are part of the exact semantic domain
from which refinement resolution builds filtered effective labels. Keeping
them in `ActionContract` avoids giving a surface compiler arbitrary access to
`KnowledgeState` and avoids introducing a separate vocabulary abstraction
before a second concrete consumer exists.

Labels must be unique within their command domain. V0 preserves reference-to-
label mappings through the normalized effective contract and rejects missing
or duplicate labels before decoding any model output.

## Compilation and decoding

The compiled surface owns the exact effective resolver used for that model
turn:

```text
"src/retry.py"                         -> file_7
"tests/test_retry.py::test_timeout"   -> test_17
```

Generation and decoding then behave as one state-scoped operation:

```text
semantic ActionContract at W41
    ↓ policy refinement + normalization
EffectiveActionContract at W41
    ↓ compile
command grammar + exact label resolver for W41
    ↓ generate
cat 'src/retry.py'
    ↓ decode with W41 resolver
Read { file: file_7 }
```

The decoder must not consult a newer workspace observation to reinterpret the
text. The executor still performs live precondition checks after decoding. If
the world changed between compilation and execution, the existing typed stale
or workspace-error behavior applies.

`CompiledModelSurface::lower(presentation, text)` centralizes four checks:

1. Select the explicitly named codec without parser fallback.
2. Decode with the resolver and `EffectiveActionContract` snapshot owned by
   that turn.
3. Derive the canonical `ActionKind` and verify that the profile maps it to the
   selected presentation.
4. Return only the typed `Action` already accepted by the owned effective
   contract.

The hybrid surface owns both codecs, pinned to the same exact effective
contract. A valid JSON `Read` is rejected under `HybridTypedShell` because that
profile assigns `Read` to typed shell. JSON `Edit` and `Finish` use the same
lowering boundary; they are not passed to the executor as preconstructed
actions.

The `Model` trait returns `ModelGeneration`. Production adapters return raw
`ModelOutput`; the harness owns exact-turn lowering and records both the output
and canonical action. `ModelGeneration::Canonical` is restricted by convention
to trusted semantic test doubles such as `ScriptedModel`; it bypasses surface
parsing but not the harness's defensive contract check.

## Typed observations and model-readable output

Recognized commands use existing semantic executors:

- `cat` produces `ReadResult { snapshot: FileSnapshot }`;
- `rg` produces `SearchResult` with typed files and exact searched revisions;
- `pytest` produces `TestRunResult` tied to the current workspace revision.

The model may also receive familiar rendered output. That rendering is a
projection of the typed observation, not the canonical result.

```text
model sees                         harness knows
-----------                        -------------
file contents                      FileSnapshot(file_7, revision_12)
src/retry.py:14:RetryPolicy        SearchMatch(file_7, revision_12, line 14)
1 passed in 0.42s                  Passed(test_17, workspace_revision_41)
```

Test evidence must come from the known test adapter. A process exit code or
stdout fragment alone must not become `TestRunResult` evidence.

## Result surfaces are symmetric

Profiles should render typed observations just as they render actions. The
authoritative result stays unchanged:

```text
TestRunResult {
    outcomes: [Passed(test_17)],
    workspace_revision: W42,
}
```

One profile may render native-looking pytest output, another structured JSON,
and another both. Native text remains a projection of the typed observation;
parsing a plausible text fragment does not create test evidence.

This symmetry permits focused evaluation of whether a model benefits from the
result format it saw during post-training without weakening the reducer.

## Structured-JSON actions in the hybrid preset

The V0 hybrid preset presents `Edit` as structured JSON. Its fields have
dependent revision and substring refinements:

```rust
Edit {
    file: FileRef,
    base_revision: Revision,
    search: String,
    replacement: String,
}
```

It also presents `Finish` as structured JSON while its status is gated by typed
evidence. These profile choices do not imply that refinements inherently
require JSON; a later profile may select another representation while
preserving the same contract checks.

Future approval, user-question, or debugger actions will likewise need an
explicit safe presentation when their semantics are not naturally represented
as command syntax.

## Raw shell is a separate experiment

Raw shell must never be a parse fallback:

```text
typed command parse fails
    └──► invalid model output

not

typed command parse fails
    └──► execute arbitrary shell
```

Allowing raw commands to write files also bypasses revision-aware `Edit`.
Therefore raw shell should initially be unavailable, read-only and sandboxed,
or evaluated as an intentionally weaker separate configuration.

If a generic `Command` escape hatch is later justified, it becomes an explicit
member of the internal action DSL rather than a parser fallback:

```rust
Command {
    program: ProgramRef,
    arguments: Vec<String>,
    working_directory: DirectoryRef,
}
```

Its result is necessarily weaker than a known semantic adapter:

```rust
CommandResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
    workspace_delta: WorkspaceDelta,
}
```

The harness learns only what execution and subsequent ambient observation can
establish. A profile may decide whether to expose `Command`; it cannot promote
its output into `FileSnapshot` or `TestRunResult` without typed observation
logic.

## Failure classification

Policy planning and surface compilation introduce distinct failures before
executor dispatch:

- `PolicyError` for identity, initialization, planning, transition, or
  configuration/state-checkpoint failures;
- `RefinementError` for unknown semantic references, invalid bounds, dependent
  empty domains, or an empty total effective action space;
- `CompilerError` when a compiler cannot represent the normalized effective
  constraint;
- model transport/generation failure;
- lowering failures such as an unsupported command, malformed canonical
  syntax, absent or ambiguous effective-domain label, or presentation mismatch;
- a canonical action rejected by the exact effective contract.

These are not executor failures. Stale-world observations and executor
integration failures remain separate outcomes. If a policy transition fails
after a side effect, authoritative knowledge retains the real observation and
the old policy state remains intact; the trace records both the turn outcome
and transition error.

Even with constrained generation, defensive decoding and
`EffectiveActionContract` validation remain necessary. Compiler bugs and world
races are separate failure classes. No policy, refinement, or compiler failure
falls back to the broader semantic contract.

## Identity and reproducibility

Most experiments should vary one dimension. Profiles may therefore inherit
from a base definition, but inheritance must be resolved and validated before a
run begins.

The resolved profile should have a stable identity and content digest recorded
with the trajectory:

```text
model:   qwen3-coder-30b
profile: dottxt/qwen-shell@7
digest:  blake3:...
harness: 0.3.1
```

Evaluation should use the fully resolved profile, not an environment-dependent
chain of mutable files. Merge semantics, cycle errors, unknown parents, list
replacement/extension, and prompt-file resolution must be explicit before
profile inheritance is implemented.

Profile registries, cloning commands, remote publishing, and community code are
later product concerns. The bootstrap should first prove one in-memory profile
boundary with two concrete action surfaces.

Policy identity separately includes a stable implementation version and a
canonical configuration value and digest. Policy state checkpoints retain the
canonical serialized value as well as its digest, so replay can restore and
inspect the state rather than compare opaque hashes alone.

## Profile inspection

The in-memory staged trace makes early policy failures and later compilation or
execution attempts explainable:

```text
policy identity + state-before checkpoint
semantic ActionContract
PolicyPlan + PolicyResolution, when produced
model + policy-selected profile identity
exact model context, when projected
raw model emission
lowered typed Action
typed result or failure classification
PolicyEvent + state-after checkpoint or transition failure
```

The replay helper reruns only `AgentPolicy::plan` and `AgentPolicy::update`
against a caller-supplied linked implementation. It verifies the recorded plan
or transition from the episode, authoritative turn checkpoint, canonical state,
and typed event. It does not replay workspace side effects, provider calls, or
model sampling, and makes no claim that those systems are deterministic.
Timing, token usage, provider IDs, and raw trace history are not policy inputs.
Persistent trajectory storage and a profile inspector remain later work.

## Evaluation

Evaluation should treat performance as a property of `(model, resolved
profile, harness version)`. Hold tasks, world adapter, semantic action algebra,
executor, and evidence policy fixed while varying profile dimensions.

An initial matrix may compare:

### A. Structured custom tools

The current tagged action representation.

### B. Raw shell

An explicit unrestricted or separately sandboxed command action with generic
results.

### C. Typed shell

The constrained command language decoded into existing typed actions and rich
observations.

### D. Hybrid profiles

Model-specific combinations such as shell-shaped exploration with structured
`Edit` and `Finish`.

The variants should run the same task corpus and model where possible. Record:

- task success;
- valid action rate;
- contract or decoding failures;
- stale-world failures;
- model turns;
- generated action tokens;
- repeated file/test discovery;
- raw-shell escape frequency;
- constraint compilation size and latency;
- execution and task-completion evidence quality.

Variant C should not be declared successful merely because its syntax is
shorter. It must preserve or improve task success and semantic correctness.

Aggregate tables should retain the complete model/profile identity rather than
reporting a model score divorced from its harness ABI. Useful metrics include
task success, turns, tokens, invalid outputs, contract blocks, stale-world
failures, executor failures, compilation latency, wall time, and evidence
quality.

## Implemented V0

`AgentPolicy` is the per-episode control boundary. Its serializable state is
initialized once, its per-turn plan selects an immutable `ModelProfile` and
`ActionSpaceRefinement`, and its pure transition consumes the typed turn
outcome. A fixed-profile inherit-all policy preserves the original runtime and
CLI behavior.

`run_cli` is the compile-time linkage boundary for policy-specific binaries.
It supplies the standard structured-tools `ModelProfile` to one policy factory,
then constructs the same filesystem workspace, OpenAI-compatible model,
unconstrained compiler, episode, and bounded step loop as the packaged binary.
The packaged binary passes `InheritAllPolicy::new`; another binary can pass a
different linked Rust factory without copying the CLI or changing
`AgentHarness`.

Refinement resolution intersects policy constraints with the semantic
`ActionContract` and materializes one normalized `EffectiveActionContract`.
`PolicyResolution` retains all three separately for inspection. Only the
effective contract reaches `ConstraintCompiler`, `CompiledModelSurface`, its
codecs, provider schema construction, lowering, and defensive validation. The
executor remains policy-blind and receives only canonical `Action` values.

`ModelProfile` remains an immutable in-memory value with a stable identity,
context configuration, and one action-surface choice. Because policy planning
precedes context projection, a policy can select the model-facing profile for
the current turn without making model identity, credentials, checkpoint
selection, or rollout sampling parameters into policy authority.

`ConstraintMode::{Unconstrained, Static, Dynamic}` is independent from the
profile. Only `Unconstrained` succeeds today, and it supplies no token-level
constraint. `StaticSchemaCompiler` and `DotTxtConstraintCompiler` return
distinct typed `Unsupported` errors until real decoder integrations exist.
Trace entries record the requested mode and compiler failures before model
generation.

Provider-native function calls and text surfaces converge before execution:

```text
ModelEmission::Text ──► text codec ────────┐
                                           ├──► Action ──► Executor
ModelEmission::Call ──► SurfaceCallCodec ──┘
```

`SurfaceCallCodec` is compiled from the exact turn effective contract. It
resolves human file paths and test names into the same opaque references used
by the typed shell and canonical JSON codecs. Provider output therefore cannot
mint a reference merely by supplying a plausible string.

`OpenAiChatCompletionsModel` implements the unconstrained baseline against an
OpenAI-compatible API base URL. For every request it derives the visible native
tools and representable file/test/status enums, string bounds, and collection
constraints from the exact `EffectiveActionContract`. A disabled tool is not
sent. The adapter requires exactly one call and preserves the exact function
name, argument JSON, and call ID; it does not lower, validate, or execute the
call. Constraints outside the provider schema's expressivity remain enforced
by exact-turn lowering and defensive validation.

Two concrete action surfaces are implemented over the existing action algebra:

- `StructuredJson` uses the canonical serde-tagged JSON representation for all
  five actions;
- `HybridTypedShell` encodes `cat`, `rg`, and `pytest` for read/search/tests;
  edit/finish use the same canonical structured-JSON representation.

`CompiledModelSurface` owns the codecs required by its profile, each built from
the same exact `EffectiveActionContract`. Its centralized `lower` method accepts
an explicit `ActionPresentation`, decodes to the canonical action, checks the
total profile mapping for that `ActionKind`, and returns a typed presentation
mismatch when the syntax is valid but the profile assigns a different surface.

Neither surface adds raw command execution, new semantic commands, a general
shell parser, or a new harness action.

The tests prove:

1. authoritative paths and test names can live in `ActionContract` without
   entering `ModelContext`;
2. inherited, disabled, subset, exact-set, string-bound, and collection-bound
   refinements resolve once into normalized effective domains;
3. policies cannot introduce semantic references, revisions, permissions, or
   an empty action space, and invalid plans fail without fallback;
4. duplicate tests and semantic-valid but policy-invalid actions are rejected;
5. `cat`, `rg`, and `pytest` canonical strings round-trip to existing typed
   actions;
6. unknown and ambiguous labels are rejected;
7. shell metacharacters cannot create a second operation;
8. canonical JSON rejects malformed, noncanonical, unknown-field, multi-action,
   and out-of-contract documents;
9. selecting a profile changes only encoding/lowering, not the semantic action
   contract;
10. hybrid JSON `Read` and structured-profile shell `Read` are rejected before
   executor dispatch, while hybrid JSON `Edit` and `Finish` lower normally;
11. OpenAI requests expose only effective tools and narrowed representable
    argument domains for that turn;
12. trace entries retain the policy checkpoints, semantic contract, plan,
    resolution, selected profile, context, outcome, and transition result;
13. replay checks the same policy plans and state transitions without claiming
    world or model determinism;
14. unsupported static and dynamic modes do not fall back to prompt emulation;
15. the existing executor, stale-revision, observation, and reducer behavior
    remains unchanged.

A test-local hybrid model emits both text surface variants and lets the harness
decode them through the exact turn surface. Fake HTTP tests cover the native
function-call path, and a live smoke test passes through the complete harness
against `mlx-community/Qwen3.8-27B-4bit` at a local OpenAI-compatible endpoint.
Static decoder integration and the .txt compiler remain separate boundaries.

The packaged CLI intentionally uses the fixed-profile inherit-all policy and
exposes no policy-selection or policy-loading option. `run_cli` permits a
separately compiled binary to substitute one linked policy factory. Dynamically
loaded policies, custom tools, automatic policy actions, profile
inheritance/configuration, profile digests, XML/provider-native result
rendering, prompt templates, persistent traces, evaluation commands, and a
generic `Command` action remain design work.

## Open questions

1. How should dotlambda compile the explicit per-action presentation mapping
   and return the selected `ActionPresentation` alongside generated text?
2. Which provider stop-reason details should be retained beyond typed failures
   and request wall time?
3. How should test display names be made unique when an environment reports
   duplicate labels?
4. Which read-only commands beyond `cat`, `rg`, and `pytest` justify new typed
   actions and observations?
5. What isolation policy would make raw-shell variant B a meaningful comparison
   without silently changing the safety objective?
6. Which profile fields must affect the reproducibility digest, and how should
   prompt/template assets be resolved?
7. What deterministic truncation/token-budget policy should bound individual
   observation payloads without corrupting structured JSON?
