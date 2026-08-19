# Semantic runtime reorganization

## Status

Implemented. Built-in coding operations now have one semantic execution path:

```text
profile output -> Action -> World -> Observation -> KnowledgeState
```

Programmatically registered custom functions use a deliberately separate
opaque path and cannot add observations to semantic knowledge. The runtime
records exact-turn `Trajectory` values and passes the pinned profile surface
and `ActionContract` through the public `ActionCompiler` boundary before every
model call.

`UnconstrainedCompiler` and `StaticSchemaCompiler` are operational.
`DotTxtCompiler` is an explicit unsupported backend marker until an application
links a concrete `.txt` API; applications can implement `ActionCompiler`
without changing the harness runtime. The CLI exposes all three conditions and
does not silently downgrade dynamic compilation.

This is a reorganization and boundary refactor, not a new agent framework. The
existing CLI, Pi and Claude Code profiles, shell-command profile, packaged
custom functions, filesystem safety checks, and conversation protocol must
remain working throughout.

## Objective

The production loop should have one model-independent semantic path:

```text
World.observe
    -> Observation
    -> KnowledgeState.apply

KnowledgeState
    -> project_context
    -> build_contract

ModelContext + compiled model surface
    -> ModelOutput
    -> Profile.lower
    -> Action
    -> ActionContract.validate
    -> World.execute
    -> Observation
    -> KnowledgeState.apply
    -> Profile.render_observation
    -> model-visible result
```

The model may see JSON functions, constrained shell-shaped text, or another
presentation. Those representations must lower to the same `Action` values and
must not change what an action means.

## Hard invariants

1. `KnowledgeState` changes only through typed `Observation` values.
2. One model step selects one canonical `Action` per emitted call.
3. `ActionContract` is derived from current knowledge, never prompt text.
4. Profiles own model-facing syntax and rendering, not execution semantics.
5. Exactly one authoritative `World` owns workspace observation and revision
   identities for a session.
6. The world revalidates state-changing actions immediately before mutation.
7. Historical observations live in `Trajectory`; knowledge retains only the
   state and indexes needed for context and contract derivation.
8. Provider transport types and `serde_json::Value` stop at the presentation
   boundary.
9. Opaque custom functions cannot silently assert semantic knowledge.
10. Every migration phase leaves the existing test suite green.

## Organizational problems addressed

### `coding_tools.rs` owns too much

The former module contained model schemas, canonical JSON argument structs,
filesystem reference allocation, workspace hashing, read/write/edit logic,
glob and grep logic, Bash process management, output rendering, and provider
routing. At more than 1,800 lines it obscures the semantic boundaries.

### Ambient observation is attached to every tool executor

`ToolExecutor::observe()` let every provider emit workspace snapshots. If two
providers do so, applying the second `WorkspaceObserved` can incorrectly mark
the first provider's files absent. Ambient state must instead come from one
session-owned `World`.

### Built-ins use a hidden observation buffer

`FilesystemCodingTools::pending_observations` was cleared before execution,
mutated by operation helpers, and drained afterward. That made an operation's
semantic result implicit and risked stale observations if execution was
rearranged. Operations now return their observations directly.

### Semantic and presentation errors are mixed

`ToolErrorCode`, `ToolOutcome`, and `ToolExecution` crossed execution and
rendering boundaries. The world now uses typed rejection values, while profiles
decide how those values are rendered for a model.

### Knowledge retains trajectory-shaped data

Unbounded search, glob, and command histories were stored directly in
`KnowledgeState`. Complete history now belongs to `Trajectory`; knowledge keeps
only the state and explicit derived indexes needed by contracts and context.

## Target source layout

Keep one crate until the semantic interfaces stabilize:

```text
src/
  semantic/
    mod.rs
    refs.rs
    action.rs
    observation.rs
    knowledge.rs
    contract.rs

  world/
    mod.rs
    filesystem/
      mod.rs
      index.rs
      observe.rs
      read.rs
      mutate.rs
      search.rs
      process.rs

  surface/
    mod.rs
    profile.rs
    presentation.rs
    shell.rs
    builtin/
      pi.rs
      claude.rs

  runtime/
    mod.rs
    agent.rs
    harness.rs
    trajectory.rs

  provider/
    mod.rs
    conversation.rs
    openai.rs

  capability/
    mod.rs
    opaque.rs

  lib.rs
  main.rs
```

Dependency direction:

```text
semantic <- world
semantic <- surface
semantic <- runtime -> world
                    -> surface
                    -> provider

capability/opaque -> runtime
provider          -/-> world
surface           -/-> filesystem implementation
semantic          -/-> serde_json::Value
```

The `semantic` module may derive `Serialize`/`Deserialize` for tracing, but no
semantic executor interface accepts raw JSON as its meaning.

## Target semantic interfaces

### Actions

The canonical DSL must cover the behavior the shipped profiles already expose.
Do not force current tools through an underspecified action merely to preserve
the first sketch.

```rust
pub enum Action {
    Read(Read),
    Write(Write),
    Edit(Edit),
    Glob(Glob),
    Search(Search),
    RunTests(RunTests),
    Bash(Bash),
    Finish(Finish),
}
```

Important details:

- `Read` selects a `FileRef` and may include a model-independent range.
- overwriting an existing file carries its `FileRef` and `base_revision`;
- creating a file carries a validated workspace-relative path;
- `Edit` carries a `FileRef`, `base_revision`, and one or more exact
  replacements because Pi already emits atomic edit batches;
- `Glob` and `Search` preserve their semantic options without copying either
  Pi's or Claude's argument names;
- `Bash` carries a command and bounded deadline, not presentation-only
  description text;
- `RunTests` remains distinct even if the initial shell profile lowers
  `pytest`-shaped syntax to it;
- `Finish(Fixed)` remains evidence-gated even if existing compatibility
  profiles initially continue to finish with ordinary prose.

One action may contain a batch, such as multiple exact replacements, but it is
still one atomic semantic action with one observation.

### Observations and failures

Successful execution returns one typed observation. Ambient observation uses
the same top-level type.

```rust
pub enum Observation {
    WorkspaceObserved(WorkspaceObserved),
    FileRead(FileRead),
    FileWritten(FileWritten),
    EditApplied(EditApplied),
    FilesFound(FilesFound),
    SearchCompleted(SearchCompleted),
    TestsFinished(TestsFinished),
    CommandFinished(CommandFinished),
    ActionRejected(ActionRejected),
}
```

`ActionRejected` should cover stale revisions and recoverable semantic
failures. It retains the attempted action, a stable semantic reason, and the
current relevant revision when available. Provider/presentation errors such as
malformed JSON are not world observations because no action existed yet.

### World

Use one object-safe execution boundary:

```rust
pub trait World: Send {
    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError>;

    fn execute(
        &mut self,
        action: Action,
    ) -> Result<Observation, WorldError>;
}
```

`WorldError` is reserved for inability to observe or execute at all, such as a
lost workspace root. Normal action rejection is an `Observation` so it can be
recorded, reduced, rendered, and learned from.

### Filesystem world

`FilesystemWorld` owns:

- canonical workspace authority;
- root identity checks;
- the stable path-to-`FileRef` index;
- file and workspace content revisions;
- read snapshots required for safe mutation;
- filesystem traversal and ignore policy;
- exact atomic edits and writes;
- search/glob implementations;
- subprocess execution and post-command observation.

Operations return typed values directly:

```rust
fn read(&mut self, action: Read) -> Result<FileRead, ActionRejected>;
fn edit(&mut self, action: Edit) -> Result<EditApplied, ActionRejected>;
fn bash(&mut self, action: Bash) -> Result<CommandFinished, ActionRejected>;
```

There is no `pending_observations` field. When an action can change arbitrary
workspace state, the runtime performs a fresh `world.observe()` immediately
after applying the action observation.

### Knowledge

Keep authoritative current and historical semantic state:

```rust
pub struct KnowledgeState {
    files: HashMap<FileId, KnownFile>,
    current_revisions: HashMap<FileId, Revision>,
    snapshots: HashMap<FileId, BTreeMap<Revision, FileSnapshot>>,
    tests: HashMap<TestId, KnownTest>,
    test_runs: Vec<TestsFinished>,
    workspace_revision: Option<WorkspaceRevision>,
}
```

Do not keep complete command output, every search result, or every glob result
here merely because they are observations. Those belong in the trajectory.
Add a knowledge index only when `build_contract` or `project_context` has a
specific query that needs it.

### Trajectory

Trajectory is the complete append-only execution record:

```rust
pub struct TurnTrace {
    pub workspace_revision: WorkspaceRevision,
    pub context: ModelContext,
    pub contract: ActionContract,
    pub surface: ModelSurfaceDescription,
    pub model_output: ModelOutput,
    pub action: Option<Action>,
    pub observation: Option<Observation>,
    pub timing: TurnTiming,
    pub usage: Option<ModelUsage>,
}
```

The existing payload-free conversation trace may remain for operational
diagnostics, but semantic evaluation needs exact per-turn context, contract,
surface, output, action, and observation. Large payload policy should be
explicit rather than accidentally duplicating the conversation.

## Target profile and surface interfaces

Profiles remain authored programmatically:

```rust
let profile = ModelProfile::new("pi", PI_SYSTEM_PROMPT)
    .bind(pi::read())
    .bind(pi::bash())
    .bind(pi::edit())
    .bind(pi::write());
```

The runtime interface becomes contract-aware:

```rust
pub trait Profile: Send + Sync {
    fn build_context(&self, input: ContextInput<'_>) -> ModelContext;

    fn expose(
        &self,
        contract: &ActionContract,
    ) -> Result<ModelSurface, ProfileError>;

    fn lower(
        &self,
        output: ModelOutput,
        contract: &ActionContract,
    ) -> Result<Action, ProfileError>;

    fn render_observation(
        &self,
        observation: &Observation,
    ) -> ModelMessage;
}
```

The concrete authored `ModelProfile` can implement this behavior through its
bindings; users should not need to implement the trait for ordinary profiles.

Static compatibility comes first: compile the same current schemas while
lowering them to typed actions. Dynamic domains are added only after the typed
path is complete.

## Custom capabilities

The existing `.function(...)` API is useful and should remain simple. Arbitrary
functions cannot automatically become semantic observations because the core
does not know what their output means.

Keep two explicit classes:

### Opaque function

```rust
pub trait Function: Send + Sync {
    fn contract(&self) -> ToolContract;
    fn start(&self, context: &SessionContext)
        -> Result<Box<dyn FunctionExecutor>, ToolSetupError>;
}
```

Opaque functions affect the model transcript but not `KnowledgeState`. Their
current API remains compatible during the refactor.

### Semantic extension

Do not add a generic fact graph. When a real use case appears, add an explicit
extension interface that owns all four operations:

- derive its action domain from knowledge;
- lower its model representation to a typed extension action;
- execute that action;
- reduce its typed observation.

Until that interface is justified, custom functions must not inject arbitrary
JSON into semantic knowledge.

## Implementation phases

### Phase 0 — Characterize the transitional runtime

- Preserve exact Pi, Claude Code, and shell-command model definitions.
- Add fixtures for every current presentation-to-canonical argument mapping.
- Preserve filesystem safety, timeout, output-bound, and conversation tests.
- Add an integration fixture containing ambient observation, read, edit,
  external mutation, Bash mutation, and the resulting knowledge transitions.

Exit criterion: reorganizing files or interfaces cannot silently change the
current CLI behavior.

### Phase 1 — Move modules without changing behavior

- Create `semantic`, `surface`, `runtime`, and `provider` modules.
- Move existing files and maintain temporary public re-exports from old paths.
- Split `model.rs` into provider-neutral model types and the OpenAI-compatible
  HTTP adapter.
- Split harness composition from runtime routing.

Exit criterion: no semantic changes and all tests pass through both canonical
and compatibility import paths.

### Phase 2 — Extract `FilesystemWorld`

- Move workspace root identity, file-reference registry, hashing, scanning,
  traversal, and read stamps out of `FilesystemCodingTools`.
- Split read, mutation, search, and process implementation into focused files.
- Give `HarnessSession` exactly one `Box<dyn World>`.
- Remove `ToolExecutor::observe()` and provider aggregation of workspace
  observations.

Exit criterion: only the world can emit `WorkspaceObserved`, and two custom
providers cannot invalidate each other's state.

### Phase 3 — Complete the canonical action DSL

- Add `Write` and `Glob` action variants.
- Add read ranges, edit batches, search options, and Bash deadlines.
- Separate create-file and overwrite-file preconditions.
- Update `ActionContract` validation for every new action field.
- Add serialization round-trip tests for all action and observation variants.

Exit criterion: every shipped built-in model call has a lossless canonical
`Action` representation.

### Phase 4 — Lower current profiles to typed actions

- Change presentation decoders from canonical JSON output to typed action
  builders.
- Supply a lowering context that resolves paths to current `FileRef`s and
  inserts current revisions that the model should not author.
- Keep provider-visible schemas and command syntax unchanged initially.
- Reject unknown paths, stale files, and malformed syntax before execution with
  recoverable correlated results.

Exit criterion: built-in execution no longer accepts
`ToolInvocation<serde_json::Value>`.

### Phase 5 — Execute actions through the world

- Replace built-in `ToolExecutor` routing with `World::execute(Action)`.
- Return typed observations directly from each operation.
- Remove `FilesystemCodingTools::pending_observations`.
- Convert stale revision and normal action failures into `ActionRejected`.
- Move model-facing formatting into profile observation renderers.

Exit criterion: no filesystem operation constructs `ToolOutcome` or
`ToolExecution`.

### Phase 6 — Make the agent loop semantic

- Observe once before each model turn.
- Apply ambient observation to knowledge.
- Build context and action contract independently.
- Compile/expose the selected profile surface.
- Lower each model emission to an action and validate against the exact
  contract used for generation.
- Execute, apply, record, and render its observation.
- Re-observe after actions that can cause arbitrary mutations.

Exit criterion: the production loop visibly matches the objective loop near
the top of this document.

### Phase 7 — Separate trajectory from knowledge

- Introduce semantic `Trajectory` and `TurnTrace`.
- Move complete search, glob, and command histories out of `KnowledgeState`.
- Retain only explicit reducer indexes required by contracts/context.
- Dump stable JSON for deterministic inspection and evaluation.

Exit criterion: knowledge size reflects current semantic state rather than the
length of the entire session.

### Phase 8 — Add the compiler seam

```rust
pub trait ActionCompiler {
    fn compile(
        &self,
        surface: &ModelSurface,
        contract: &ActionContract,
    ) -> Result<CompiledSurface, CompileError>;
}
```

- Implement `UnconstrainedCompiler` first as the compatibility baseline.
- Add `StaticSchemaCompiler` without knowledge-derived domains.
- Add `.txt` dynamic domains for file/test references, edit revisions, and
  exact edit search strings.
- Keep executor revalidation even under constrained generation.

Exit criterion: the same model/profile/world can run under unconstrained,
static, and dynamic compilation.

### Phase 9 — Remove compatibility scaffolding

- Remove old module re-exports after downstream examples migrate.
- Delete canonical JSON argument structs for built-ins.
- Remove built-in `ToolExecutor`, `ToolResult`, and rendering adapters once only
  opaque custom functions use that path.
- Rename remaining opaque-tool types so they cannot be confused with semantic
  actions and observations.
- Re-run the public API and dependency-direction audit.

Exit criterion: there is one semantic built-in path and one clearly separate
opaque extension path.

## Commit sequence

Keep changes reviewable and bisectable:

1. `Reorganize semantic and runtime modules`
2. `Extract the filesystem world`
3. `Complete canonical coding actions`
4. `Lower built-in profiles to typed actions`
5. `Execute canonical actions through the world`
6. `Run the agent from knowledge-derived contracts`
7. `Separate semantic trajectory from knowledge`
8. `Add static and dynamic compiler boundaries`
9. `Remove transitional tool execution scaffolding`

Each commit must pass formatting, strict Clippy, all targets, rustdoc warnings,
and the complete test suite before the next phase begins.

## V0 non-goals

- public `FakeWorld` API;
- generic knowledge/fact graph;
- profile inheritance or runtime profile language;
- dynamic plugins or shared libraries;
- multi-agent execution;
- persistent sessions, queues, or scheduling;
- general shell parsing;
- TUI work;
- provider generalization beyond what the compiler experiment needs.

A deterministic test-only world should be introduced when Phase 6 needs full
loop fixtures. It should remain private until its semantics prove useful as a
public testing API.

## Completion criteria

The reorganization is complete when:

- one authoritative world observes and executes the workspace;
- every built-in model emission lowers to a typed action;
- every built-in result is a typed observation;
- knowledge and trajectory have distinct responsibilities;
- profiles change syntax and rendering without changing semantics;
- the exact current action contract is available to a compiler;
- custom opaque functions remain usable without pretending to be semantic;
- Pi, Claude Code, and shell-command compatibility tests remain green;
- `coding_tools.rs`, `pending_observations`, and the built-in canonical JSON
  executor no longer exist.
