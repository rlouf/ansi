# `harness`: codebase map

## Short version

`harness` is a small Rust coding-agent runtime and, more specifically, a
reference harness for testing **knowledge-derived action constraints**.

It runs a model against a local workspace, but its central experiment is not
the chat loop itself. It is this question:

> Can the set of actions offered to a model be derived from facts the runtime
> has actually observed, rather than from prompt instructions alone?

```text
ordinary coding agent
  prompt + tool schemas -> model -> tool calls

this harness
  observed world -> typed knowledge -> legal-action contract
                                  -> compiled model surface -> model
  model output -> canonical action -> revalidation -> observed result
```

Today it is a working synchronous CLI with safe-ish filesystem primitives,
three model-facing profiles, an OpenAI-compatible Chat Completions adapter,
custom opaque functions, and detailed per-turn traces. It is an experimental
runtime, not a security sandbox or a full agent product.

## What it does

The packaged binary runs one coding task in the current directory:

```bash
cargo run -- run \
  --task "Fix the failing parser tests" \
  --base-url http://127.0.0.1:8080/v1 \
  --model your-model \
  --profile pi \
  --constraints unconstrained \
  --max-turns 20
```

For each turn it:

1. scans the workspace and hashes every visible file;
2. reduces that observation into authoritative `KnowledgeState`;
3. derives an `ActionContract` describing the legal next actions;
4. compiles the selected profile and contract into model-visible tools;
5. calls an OpenAI-compatible endpoint;
6. lowers the model's Pi, Claude, or shell syntax into canonical `Action`s;
7. validates and executes each action;
8. feeds typed `Observation`s back into knowledge and the conversation;
9. records the exact turn in a serializable `Trajectory`.

The CLI exits successfully when the model returns terminal prose without tool
calls. Progress is written to stderr; the final assistant message goes to
stdout.

## The core runtime loop

```mermaid
sequenceDiagram
    participant CLI
    participant Agent as CodingAgent
    participant World as FilesystemWorld
    participant K as KnowledgeState
    participant C as ActionCompiler
    participant Model

    CLI->>Agent: step()
    Agent->>World: observe()
    World-->>Agent: WorkspaceObserved
    Agent->>K: apply(observation)
    Agent->>K: build_contract()
    K-->>Agent: exact ActionContract
    Agent->>C: compile(profile surface, contract)
    C-->>Agent: CompiledSurface
    Agent->>Model: prompt + conversation + tools
    Model-->>Agent: assistant text and/or tool calls
    Agent->>Agent: decode -> lower -> validate
    Agent->>World: execute(canonical Action)
    World-->>Agent: typed Observation
    Agent->>K: apply(observation)
    Agent->>Agent: render result + record TurnTrace
```

The exact contract is pinned for the whole assistant response. If the model
emits several calls, every call is checked against the same generation-time
contract. The filesystem world still checks live revisions immediately before
a mutation, so constrained generation never replaces executor-side safety.

The implementation lives mainly in [`CodingAgent::step`](src/runtime/agent.rs),
with contract derivation in [`semantic/contract.rs`](src/semantic/contract.rs)
and execution in [`world/filesystem/mod.rs`](src/world/filesystem/mod.rs).

## The key idea: knowledge changes what is legal

Edits and overwrites are not authorized merely because the model supplied a
path. A fresh read unlocks a revision-bound mutation domain:

```text
workspace observation
  file F exists at revision R1
  legal: Read(F)
  illegal: Edit(F)

Read(F)
  stores the complete R1 snapshot
  legal: Edit(F, base_revision=R1, search=<substring of snapshot>)

external change or Bash mutation
  file F is now revision R2
  old snapshot remains historical knowledge
  Edit(F, R1, ...) is no longer legal

Read(F) again
  stores the R2 snapshot
  legal: Edit(F, base_revision=R2, ...)
```

`ActionContract` currently carries:

- selectable file references;
- model-facing labels for those opaque references;
- fresh edit targets, their one valid revision, and their complete source text;
- availability flags for search, glob, create, and Bash;

This is richer than an ordinary static JSON Schema. A future dynamic compiler
can constrain a model to the exact files, revisions, and edit strings that are
valid for that turn.

## Architecture

```text
src/
├── semantic/       # model-independent Actions, Observations, Knowledge, Contracts
├── world/          # authoritative environment boundary; filesystem implementation
├── surface/        # profiles, tool presentations, lowering, compiler seam
├── runtime/        # harness composition, agent loop, per-turn trajectories
├── provider/       # conversation protocol and OpenAI-compatible transport
├── capability/     # built-in capability IDs and opaque custom functions
├── lib.rs          # public API and CLI implementation
└── main.rs         # seven-line binary entry point
```

The dependency boundaries are intentional:

```text
model/provider JSON
        |
        v
presentation surface ---- custom opaque invocation ----> custom executor
        |
        v
canonical Action -> ActionContract -> World -> Observation -> KnowledgeState
                                                        |
                                                        v
                                                    Trajectory
```

### `semantic/`: the model-independent state machine

[`semantic/action.rs`](src/semantic/action.rs) defines the canonical DSL:

```text
Action
├── Read / Write / Edit
├── Glob / Search
└── Bash
```

[`semantic/observation.rs`](src/semantic/observation.rs) defines authoritative
results such as `FileRead`, `EditApplied`, `CommandFinished`, and
`ActionRejected`. [`semantic/knowledge.rs`](src/semantic/knowledge.rs) is a
reducer: it changes state only by applying those observations.

This separation prevents rendered tool text from silently becoming a trusted
fact. Knowledge keeps current identities, revisions, and fresh read snapshots;
full historical turn payloads belong to the trajectory.

### `world/`: the authority boundary

The tiny [`World`](src/world/mod.rs) trait has only two operations:

```rust
trait World {
    fn observe(&mut self) -> Result<WorkspaceObserved, WorldError>;
    fn execute(&mut self, action: Action) -> Result<Observation, WorldError>;
}
```

`FilesystemWorld` owns the canonical workspace root, stable `FileRef`s,
content hashes, read stamps, traversal, file mutation, search, and subprocess
execution. Normal failures become typed `ActionRejected` observations; a
`WorldError` is reserved for a fatal inability to interact with the world.

Important protections include:

- rejecting absolute paths, parent traversal, and symlink components;
- checking that the workspace root itself has not been replaced;
- requiring a fresh read before overwriting or editing an existing file;
- rechecking the content revision before atomic replacement;
- bounding file sizes, search results, process output, and process duration;
- killing the process group after a Bash timeout;
- clearing read authority after Bash, because it may mutate anything.

This is still **not a sandbox**: Bash has the operating-system permissions of
the `harness` process.

### `surface/`: model dialects without semantic duplication

Profiles own the names, schemas, prompt, parsing, and rendering the model sees.
They do not own filesystem semantics.

| Profile | Model-visible form | Canonical meaning |
| --- | --- | --- |
| Pi | `read({"path":"a.rs"})` | `fs.read` -> `Action::Read` |
| Claude Code | `Read({"file_path":"a.rs"})` | `fs.read` -> `Action::Read` |
| shell-command | `cat a.rs` | `fs.read` -> `Action::Read` |

The packaged profiles are:

- `pi` (default): `read`, `bash`, `edit`, `write`;
- `claude-code`: `Read`, `Write`, `Edit`, `Glob`, `Grep`, `Bash`;
- `shell-command`: strict `cat PATH` and `rg QUERY` text, plus selected
  structured mutation/process tools.

[`surface/presentation.rs`](src/surface/presentation.rs) compiles profile
bindings and rejects unknown capability targets, duplicate visible names, and
ambiguous text triggers. [`surface/lowering.rs`](src/surface/lowering.rs)
converts canonical presentation arguments into typed actions using current
knowledge—for example, resolving a path to a `FileRef` and inserting the fresh
revision the model should not author itself.

### `runtime/`: composition, execution, and evidence

[`runtime/harness.rs`](src/runtime/harness.rs) builds an immutable `Harness`
from capability providers, custom functions, profiles, defaults, and aliases.
Workspace-bound state is created only when a session starts.

[`runtime/agent.rs`](src/runtime/agent.rs) owns the conversation, knowledge,
selected profile, compiler, retries, call limits, trace, and trajectory. Model
transport failures can retry the exact unchanged conversation prefix; malformed
tool calls become correlated error results so the next turn can recover.

[`runtime/trajectory.rs`](src/runtime/trajectory.rs) records, for every turn:

```text
conversation cursor + workspace revision + exact ActionContract
+ compiled tool definitions + constraint mode + assistant message index
+ canonical actions + typed observations + token usage + timing
```

That record is the measurement layer suggested by the crate's description: it
makes unconstrained, static, and eventually dynamic generation comparable on
the same model, task, profile, and world.

### `provider/`: deliberately narrow transport

[`provider/conversation.rs`](src/provider/conversation.rs) enforces an
append-only user/assistant/tool-result protocol, including correlation of
parallel tool calls. It also maintains a BLAKE3 chain digest so a lightweight
cursor identifies an exact conversation prefix.

[`provider/model.rs`](src/provider/model.rs) contains one synchronous adapter
for OpenAI-compatible Chat Completions. It supports bearer tokens, optional
reasoning effort, bounded responses, request IDs, usage, timing, multiple tool
calls, and retry classification.

### `capability/`: built-ins and custom extensions

The six built-in capability identities are `fs.read`, `fs.write`, `fs.edit`,
`fs.glob`, `fs.search`, and `process.bash`.

Applications can add programmatic `OpaqueFunction`s and bind them into custom
profiles. They can affect the transcript, but their arbitrary output cannot
modify semantic knowledge. That is a deliberate trust boundary, not a missing
JSON hook.

## What is complete

- The CLI, conversation loop, OpenAI-compatible adapter, retries, call limits,
  and result correlation work.
- Pi, Claude Code, and strict shell-shaped presentations lower to the same
  canonical built-ins.
- Workspace observations, reads, writes, edits, globbing, search, and Bash
  produce typed observations.
- Knowledge-derived contracts are rebuilt and pinned on every model turn.
- File mutations are read- and revision-gated, then revalidated by the world.
- Custom profiles and opaque custom functions can be compiled into a harness.
- Exact semantic trajectories are retained in memory and serializable.
- The test suite covers the semantic state machine, runtime, profiles,
  filesystem safety, conversation protocol, CLI, and composition API.

## What is not complete

These gaps matter when interpreting the architecture:

1. **Dynamic compilation is only a seam.** `DotTxtCompiler` intentionally
   returns `CompileError::Unsupported`; `--constraints dynamic` does not run.
2. **Static and unconstrained compilation currently emit the same profile
   definitions.** The mode is useful for tracing and for swapping compiler
   implementations, but the built-in static compiler is not a separate decoder.
3. **Completion is outside the semantic DSL.** It intentionally remains an
   ordinary assistant response without tool calls.
4. **Trajectories are in-memory API data.** They serialize, but the packaged CLI
   does not yet persist or export them as benchmark artifacts.
5. **There is one provider adapter.** No streaming, Responses API adapter,
   persistent sessions, scheduler, TUI, or multi-agent runtime is present.
6. **Bash is powerful.** The path protections around file tools do not confine
   arbitrary commands; untrusted execution still needs a container or OS sandbox.
7. **The filesystem implementation is monolithic.** Its boundary is clean, but
   read, mutation, search, scanning, and process code still share one large file.

## Where it is going

The repository history shows a completed architectural pivot:

```text
typed-policy prototype
  -> conversation-first coding agent
  -> configurable Pi / Claude / shell presentations
  -> static Harness composition
  -> capability vs presentation separation
  -> typed World / Observation / Knowledge / ActionContract pipeline
  -> compiler seam and semantic Trajectory
```

The clearest next milestone is a real dynamic `ActionCompiler`, especially the
documented `.txt` integration. It would convert each exact `ActionContract`
into generation-time domains such as:

```text
Read.path      ∈ currently observed files
Edit.path      ∈ files with a fresh read snapshot
Edit.revision  = the one current snapshot revision
Edit.old_text  ∈ exact substrings of that snapshot
```

That would make the project's three experimental conditions genuinely
different:

```text
unconstrained  authored tool schemas only
static         schema-constrained generation
dynamic        schema + knowledge-derived per-turn domains
```

After that, the existing seams suggest—but do not yet promise—three natural
extensions:

- export trajectories and run comparative agent evaluations;
- add a typed test capability later if evaluations require one;
- add explicitly typed semantic extension points for domains beyond the
  filesystem, without letting opaque tool output become trusted knowledge.

The code is intentionally **not** pointing toward a general plugin platform,
generic fact graph, multi-agent scheduler, or full interactive IDE. Its shape
is much narrower: a reliable experimental kernel for comparing how models act
when their action space is progressively constrained by verified state.

## Best reading order

```text
README.md
  -> src/lib.rs                    # CLI and public exports
  -> src/runtime/agent.rs          # full turn loop
  -> src/semantic/contract.rs      # the central experiment
  -> src/semantic/knowledge.rs     # authoritative reducer
  -> src/surface/profile.rs        # model dialects
  -> src/surface/lowering.rs       # dialect -> canonical action
  -> src/world/filesystem/mod.rs   # execution and safety
  -> src/runtime/trajectory.rs     # measurement record
  -> tests/semantic_machine.rs     # contract rules in executable form
  -> tests/coding_agent.rs         # end-to-end runtime behavior
```

If you only read three files, read `runtime/agent.rs`,
`semantic/contract.rs`, and `tests/semantic_machine.rs`. Together they explain
what makes this repository distinct from a conventional tool-calling loop.
