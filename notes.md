# Tool abstraction and public API refactor

## Status

Implemented on `agent/package-composition`. The public composition API now
separates canonical capabilities from model-visible presentations, and the
agent executes only through the compiled surface pipeline described below.
The remaining text records the design and implementation phases used for the
refactor.

## Dynamic semantic machine foundation

The profile refactor answers how one stable capability can be presented to
different models. It does not, by itself, answer which invocations are legal
at a particular point in a trajectory. The next foundation now lives beside
the existing executable tool path:

```text
World -> Observation -> KnowledgeState -> ActionContract
                                      \-> later context projection

model output -> profile lowering -> Action -> contract validation -> World
```

The boundary has these invariants:

1. `KnowledgeState` is authoritative and is changed only by typed
   `Observation` values.
2. `Action` and `Observation` are model-independent typed Rust values.
3. `ActionContract` is rebuilt from current knowledge for every model step.
4. Historical snapshots and test evidence remain knowledge, but only fresh
   revisions and current-workspace evidence affect the next action space.
5. A profile will expose and lower the contract; it cannot redefine the
   meaning of an action.
6. A world must revalidate state-changing actions at execution time.

The initial dynamic domains are intentionally small:

- `Read.file` is any file in the latest workspace observation.
- `Edit.file` is a file with a complete read snapshot that is still current.
- `Edit.base_revision` is fixed to that snapshot's revision.
- `Edit.search` must be a nonempty exact substring of that snapshot.
- `RunTests.tests` contains only currently discovered test references.
- `Finish(Fixed)` requires nonempty passing evidence for currently discovered
  tests at the current workspace revision.

The contract retains domains such as all file references and fresh file
contents even when context projection does not put them in the prompt. That is
the experimental seam a future static or `.txt` compiler consumes.

`World` is defined now, but there is deliberately no public `FakeWorld` yet.
The reducer and contract semantics are deterministic and are tested directly
with typed observation fixtures. A fake environment should be added with the
first deterministic end-to-end loop, when its exact mutation and test behavior
is known, rather than making a provisional simulator part of the public API.

The running agent now refreshes ambient filesystem observations before every
model turn and applies typed built-in observations immediately after execution.
`Read`, `Write`, `Edit`, `Glob`, `Search`, and `Bash` therefore update
`KnowledgeState` without treating their rendered model text as state. Bash and
file mutations also produce a fresh workspace observation.

The execution result deliberately contains two channels: typed observations
for the reducer and a `ToolOutcome` used only for model-facing rendering.
Programmatically supplied custom functions remain opaque and knowledge-neutral
until a typed extension interface is designed. The remaining integration is to
lower model invocations into the canonical `Action` DSL and compile each
knowledge-derived `ActionContract` into a dynamic profile surface.

## Goals

1. Represent an executable capability independently of how any model invokes it.
2. Let profiles choose the names, schemas, text commands, prompts, and result
   rendering a model sees.
3. Execute Pi, Claude Code, and constrained shell presentations through the
   same canonical filesystem capabilities.
4. Let user crates compile functions and profiles into the standard CLI without
   modifying the harness crate.
5. Validate all tool IDs, model-visible names, codecs, profiles, and defaults
   before the first model request.
6. Keep workspace authority and mutable session state out of static harness
   composition.

## Non-goals

- Dynamic plugins or shared-library loading.
- Loading profiles from files at runtime.
- Provider-specific tool execution inside model adapters.
- Allowing model-authored names or JSON to select unexposed internal tools.
- Preserving the current `ActionKind`/`ActionSurface` API if it obstructs the
  new abstraction.

## Problem with the current representation

`ToolProvider::definitions()` currently returns `ModelToolDefinition`, and the
router dispatches the resulting provider-visible `ToolCall` directly. This
couples three different concepts:

1. the internal capability being authorized and executed;
2. the representation exposed to a particular model;
3. the provider protocol used to transport that representation.

The duplication between Pi and Claude Code demonstrates the problem. These are
three presentations of one read capability:

| Profile | Model representation | Canonical invocation |
| --- | --- | --- |
| Pi | `read({"path":"a.rs"})` | `fs.read({"path":"a.rs"})` |
| Claude Code | `Read({"file_path":"a.rs"})` | `fs.read({"path":"a.rs"})` |
| Shell command | `cat a.rs` | `fs.read({"path":"a.rs"})` |

The internal executor should implement `fs.read` once. Profiles should own the
adapters that produce the three model representations.

## Target ontology

### 1. Internal capability layer

An internal tool is identified by a stable, model-independent `ToolId` and
accepts canonical arguments:

```rust
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ToolId(/* opaque string */);

pub struct ToolContract {
    pub id: ToolId,
    pub canonical_parameters: serde_json::Value,
}

pub struct ToolInvocation {
    pub tool: ToolId,
    pub arguments: serde_json::Value,
}

pub struct ToolOutcome {
    pub content: String,
    pub is_error: bool,
    pub error_code: Option<ToolErrorCode>,
}

pub struct ToolResult {
    pub outcome: ToolOutcome,
    pub observations: Vec<Observation>,
}
```

`ToolId` is never accepted directly from model output. It is produced only by a
validated presentation binding.

Providers describe their internal contracts and create workspace-bound session
executors:

```rust
pub trait ToolProvider: Send + Sync {
    fn contracts(&self) -> Vec<ToolContract>;

    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Box<dyn ToolExecutor>, ToolSetupError>;
}

pub trait ToolExecutor {
    fn observe(&mut self) -> Result<Vec<Observation>, ToolOutcome>;
    fn execute(&mut self, invocation: ToolInvocation) -> ToolResult;
}
```

This lifecycle lets `Harness` remain a static, reusable definition. A session
executor owns mutable state such as filesystem read stamps. `SessionContext`
owns the canonical workspace root and other per-run authority.

Related functions may share one provider and one session executor. A single
function is wrapped in a provider automatically by the public `.function(...)`
API.

### 2. Model-presentation layer

A presentation binding maps one model-facing representation to one internal
`ToolId`:

```rust
pub trait ToolPresentation: Send + Sync {
    fn target(&self) -> &ToolId;

    fn model_definition(&self) -> Option<ModelToolDefinition>;

    fn decode_call(
        &self,
        call: &ToolCall,
    ) -> Result<Option<ToolInvocation>, PresentationError>;

    fn decode_text(
        &self,
        text: &str,
    ) -> Result<Option<ToolInvocation>, PresentationError>;

    fn encode_result(&self, outcome: ToolOutcome) -> ToolExecution;
}
```

The exact trait may be split into structured-call and text-presentation traits
if that produces a cleaner implementation. The required behavior is:

- advertise zero or one provider-visible function definition;
- decode a structured call or constrained text form into canonical arguments;
- retain the original model call ID and exposed name for correlation;
- optionally render an internal outcome differently for the model.

Initial implementations:

- `StructuredTool`: model-visible function name, description, JSON Schema, and
  argument decoder;
- `CommandTool`: declared text trigger plus a strict command codec;
- identity structured decoder for custom functions whose external arguments
  already use the canonical contract.

`StructuredCall` and `ShellCommand` become implementations of this layer. They
are not variants in a closed enum attached to a fixed `ActionKind`.

### 3. Compiled model surface

A profile's bindings compile into a `ModelSurface`:

```rust
pub struct ModelSurface {
    structured_definitions: Vec<ModelToolDefinition>,
    structured_bindings: /* exposed name -> binding */,
    text_bindings: /* declared trigger -> binding */,
}
```

The surface performs both directions of translation:

```text
assistant output
    -> profile-selected binding
    -> canonical ToolInvocation
    -> internal ToolExecutor
    -> ToolResult
       |-> typed Observation values -> KnowledgeState
       \-> ToolOutcome
    -> same binding's result encoder
    -> correlated model-visible ToolResult
```

An internal execution record should retain:

- the original or synthetic model call ID;
- the model-visible function/command name;
- the selected binding identity;
- the canonical `ToolInvocation`.

This prevents internal IDs from leaking into the provider transcript and keeps
results correlated with exactly what the model emitted.

### 4. Model profile layer

`ModelProfile` becomes the authored profile type. It contains:

- stable profile identity;
- system prompt;
- ordered presentation bindings;
- no resolved provider registry and no executor instances.

Sketch:

```rust
let pi = ModelProfile::new("pi", PI_SYSTEM_PROMPT)
    .bind(pi::read())
    .bind(pi::bash())
    .bind(pi::edit())
    .bind(pi::write());

let claude = ModelProfile::new("claude-code", CLAUDE_SYSTEM_PROMPT)
    .bind(claude::read())
    .bind(claude::write())
    .bind(claude::edit())
    .bind(claude::glob())
    .bind(claude::grep())
    .bind(claude::bash());

let shell = ModelProfile::new("shell-command", SHELL_SYSTEM_PROMPT)
    .bind(shell::cat_read())
    .bind(shell::rg_search())
    .bind(claude::edit())
    .bind(claude::write())
    .bind(claude::bash());
```

`ModelProfileConfig` disappears. Resolution produces a private or explicitly
internal `ResolvedModelProfile`/`ModelSurface` during `Harness::build()`.

## Canonical built-in capabilities

The first migration should define one canonical contract for each capability:

- `fs.read`
- `fs.search`
- `fs.glob`
- `fs.write`
- `fs.edit`
- `process.bash`

Pi and Claude argument differences are handled by presentation decoders:

- `path` versus `file_path`;
- batched Pi edits versus one Claude edit;
- Bash timeout seconds versus milliseconds;
- search defaults and output modes.

Canonical contracts should favor the executor's actual semantics rather than
copying either existing model surface. Presentation decoders must be total,
strict, and covered by round-trip or fixture tests.

## Validation invariants

Build-time validation, profile compilation, and session construction must reject
the following at the earliest applicable boundary:

1. duplicate internal `ToolId` registrations;
2. a binding targeting an unregistered `ToolId`;
3. duplicate model-visible structured function names within a profile;
4. duplicate declared text triggers within a profile;
5. multiple bindings accepting the same emission at runtime;
6. an invalid or empty model-visible structured definition;
7. duplicate profile identities or aliases;
8. a default profile that was not registered;
9. a provider that fails to create its session executor during session setup.

Runtime behavior must preserve these safety properties:

- guessing an internal `ToolId` or an unexposed model name cannot execute it;
- malformed presentation input becomes a correlated recoverable tool error;
- decoded canonical arguments are validated before internal execution;
- every accepted model call receives exactly one result;
- a text presentation never invokes a system shell merely to decode syntax;
- workspace authority is supplied only through `SessionContext`.

## Refactor plan

### Phase 0: Freeze behavior with characterization tests

- Capture the exact Pi and Claude provider definitions currently sent.
- Capture Pi/Claude argument conversion for read, write, edit, search, glob, and
  Bash.
- Capture shell-command recognition, lowering, malformed input, and result
  correlation.
- Retain tests proving guessed or presentation-mismatched names do not execute.

Exit criterion: existing model-visible behavior is described by tests without
depending on the proposed implementation.

### Phase 1: Introduce internal capability primitives

- Add `ToolId`, `ToolContract`, `ToolInvocation`, `ToolOutcome`, and `ToolResult`.
- Add provider/session lifecycle traits.
- Implement canonical filesystem/process contracts.
- Route existing executors through canonical invocations while temporarily
  retaining the old model definitions at the edge.

Exit criterion: Pi and Claude calls reach the same canonical executors, with all
existing tests passing.

### Phase 2: Introduce presentation bindings and `ModelSurface`

- Add structured and text presentation interfaces.
- Implement identity JSON, Pi, Claude, `cat`, and `rg` decoders.
- Compile ordered profile bindings into name/trigger lookup tables.
- Add binding-specific result encoding and correlation metadata.
- Add validation for exposed-name and trigger conflicts.

Exit criterion: `ModelSurface` can advertise and decode every existing built-in
surface without agent-specific branching.

### Phase 3: Move the agent onto the surface pipeline

- Replace direct `ToolCall` execution with presentation decoding followed by
  canonical invocation execution.
- Replace `recognizes_shell_command` and synthetic shell special cases with
  generic text-binding recognition.
- Preserve original/synthetic call IDs and model-visible names in results.
- Keep provider-protocol mapping limited to `model.rs`.

Exit criterion: the agent has no Pi-, Claude-, `cat`-, or `rg`-specific dispatch
logic.

### Phase 4: Make `ModelProfile` authored and presentation-first

- Move identity, prompt, and bindings onto `ModelProfile`.
- Make resolved definitions/surfaces internal.
- Remove `ModelProfileConfig`, `ActionKind`, `ActionSurface`, and
  `ToolPresentation` after all callers migrate.
- Rebuild the Pi, Claude Code, and shell-command profiles from bindings.

Exit criterion: adding a presentation does not require editing a closed action
enum or the coding agent.

### Phase 5: Rebuild static `Harness` composition

- Make `Harness::builder()` independent of a workspace path.
- Store provider factories/configuration and authored profiles.
- Create workspace-bound executors only when a CLI/programmatic session starts.
- Add uniform `.provider(...)` and single-function `.function(...)` support.
- Resolve and validate profiles against internal contracts at build time.

Exit criterion: a user crate can compile a custom function/profile into the
standard CLI without using a special built-in registration path.

### Phase 6: Finalize CLI/default semantics and examples

- One registered profile becomes the default automatically.
- With multiple profiles and no explicit default, require `--profile`.
- Allow `.default_profile(profile)` to register an explicit default profile
  object without repeating its identity as a string.
- Generate CLI possible values from compiled profiles and aliases.
- Keep `--reasoning-effort`, token environment lookup, exit codes, and current
  directory workspace behavior unchanged.
- Replace the custom example and README with the final API.

Exit criterion: stock and custom binaries expose only their compiled profiles,
and help text accurately describes whether `--profile` is optional or required.

### Phase 7: Remove compatibility scaffolding

- Delete duplicated Pi/Claude parsing from executors.
- Delete old profile allowlist resolution and surface presets.
- Keep the `hybrid-typed-shell` CLI alias only if compatibility is still wanted.
- Audit public exports and remove internal routing types from the public API.

Exit criterion: there is one execution path from model emission to canonical
invocation and no obsolete abstraction remains.

## Target public interfaces

### Single custom function

The common case should not require implementing a multi-function provider:

```rust
pub trait Function: Send + Sync {
    fn contract(&self) -> ToolContract;

    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Box<dyn FunctionExecutor>, ToolSetupError>;
}

pub trait FunctionExecutor {
    fn execute(&mut self, arguments: serde_json::Value) -> ToolOutcome;
}
```

An identity structured presentation can be constructed from a canonical
contract plus model-facing description/schema when no argument transformation
is necessary.

### Grouped provider

Use a provider when several capabilities share configuration or mutable session
state:

```rust
pub trait ToolProvider: Send + Sync {
    fn contracts(&self) -> Vec<ToolContract>;

    fn start(
        &self,
        context: &SessionContext,
    ) -> Result<Box<dyn ToolExecutor>, ToolSetupError>;
}
```

The built-in filesystem/process implementation is an ordinary provider:

```rust
.provider(FilesystemTools)
```

There is no `.with_builtin_tools()` branch in the core abstraction.

### Structured presentation

```rust
let lookup_ticket = StructuredTool::new(
    ToolId::new("project.lookup_ticket"),
    ModelToolDefinition::new(
        "lookup_ticket",
        "Look up one project ticket.",
        lookup_ticket_schema(),
    ),
)
.decode_with(identity_arguments);
```

Pi and Claude helpers use non-identity decoders to translate their public JSON
into canonical arguments.

### Text presentation

```rust
let cat_read = CommandTool::new(
    ToolId::new("fs.read"),
    CommandTrigger::new("cat"),
    "shell_command",
    CatCodec,
);
```

Triggers are declared for build-time conflict detection. Codecs parse syntax
but never execute commands.

### Profile

```rust
let project_profile = ModelProfile::new("project-agent", PROJECT_SYSTEM_PROMPT)
    .bind(lookup_ticket)
    .bind(pi::read())
    .bind(pi::bash());
```

Profiles contain model bindings, not internal executor definitions or a bare
allowlist of provider-visible strings. The method is named `.bind(...)` rather
than `.tool(...)` to make the internal-capability-to-model-presentation mapping
explicit at the call site.

### Harness

One-profile custom binary:

```rust
let harness = Harness::builder()
    .provider(FilesystemTools)
    .function(LookupTicket::new(client))
    .profile(project_profile)
    .build()?;

harness.run_cli()
```

The sole profile is the default automatically.

Multiple-profile binary with an explicit default:

```rust
let harness = Harness::builder()
    .provider(FilesystemTools)
    .function(LookupTicket::new(client))
    .default_profile(project_profile)
    .profile(review_profile)
    .build()?;
```

Multiple `.profile(...)` calls without `.default_profile(...)` are valid, but
the resulting CLI requires `--profile`.

### Programmatic session

Static composition does not capture the current directory:

```rust
let session = harness.session("/workspace", Some("project-agent"))?;
let mut agent = session.into_agent(model, "Complete the task")?;
let outcome = agent.step()?;
```

`run_cli()` uses the process current directory as the workspace and applies the
same validated session construction path.

## Testing matrix

- Every built-in structured decoder: valid, malformed, unknown fields, and
  canonical output fixtures.
- Every text codec: recognition boundaries, quoting, canonical spelling,
  malformed syntax, and ambiguity.
- Each profile: exact advertised definitions and exact internal targets.
- Surface validation: duplicate names, duplicate triggers, missing targets, and
  ambiguous runtime matches.
- Router validation: duplicate internal IDs and provider setup failures.
- Agent integration: structured calls, text calls, multiple calls, call limits,
  recoverable errors, and terminal prose.
- Security: guessed internal IDs and names from other profiles never execute.
- CLI: stock defaults, custom sole-profile default, multi-profile required
  selection, explicit default, aliases, reasoning effort, and exit codes.
- Example binary: compiles as an independent statically composed harness.

## Implementation discipline

- Land phases in small commits with green tests after every phase.
- Prefer adapters around existing executors before deleting old paths.
- Do not expose resolved registries, routers, or provider protocol structs as
  stable public API.
- Keep model/provider protocol types (`ToolCall`, `ModelToolDefinition`) at the
  presentation boundary.
- Keep filesystem authority and read stamps inside session executors.
- Do not introduce a new public convenience API until the underlying phase it
  depends on is complete.
