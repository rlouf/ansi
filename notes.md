# Rewriting ansi from scratch

Short version: I’d keep `ansi`’s semantic thesis and replace most of the orchestration around it.

The strongest idea is still:

```text
model syntax → canonical action → authorization → execution → observation
                                                    ↓
                                                knowledge
```

The read-before-write checks, model-independent actions, profile-specific tool surfaces, typed observations, Unix-friendly CLI, streaming REPL, and branchable sessions are all worth preserving.

The storage invariant should be:

> Anything that can affect the exact bytes sent to a model must be content-addressed.

## 1. Make one event log the source of truth

Currently a turn is represented simultaneously as:

- `Conversation`
- `CodingTraceEvent`
- `Trajectory`
- `UserActionTrace`
- `SessionEvent`
- stored manifests
- rendered `ReplOutput`

That duplication was visible in `src/runtime/agent.rs`, `src/runtime/trajectory.rs`, and the old persistence layer.

One immutable `SessionEvent` stream is now the source of truth for orchestration: what happened, in what order, and how the session state changed. Conversation, knowledge, trajectory, history, context preview, JSON output, and UI rendering are projections derived from it.

The content-addressed store would remain authoritative for the exact material that crosses the model boundary. Events would refer to those objects by ID. The journal owns sequencing; the object store owns context bytes.

## 2. Replace the giant agent with a reducer and effect runner

`CodingAgent` currently owns the model, tools, profile, conversation, knowledge, several journals, temporary turn buffers, retries, and lifecycle state.

I’d split it into:

```text
Command → pure Session reducer → Effects → durable Events
                              ↘ model / tools / shell
```

The state machine would have explicit states such as `Idle`, `Generating`, `ExecutingTools`, `AwaitingUser`, and `Failed`. This would make cancellation, retries, crash recovery, and replay much easier to reason about and test.

## 3. Have one typed tool pipeline

The current built-in path effectively goes through:

```text
JSON
→ CapabilityInvocation
→ string-ID dispatch
→ private argument structs
→ Action
→ another set of private argument structs
→ filesystem operation
```

I’d use one pipeline:

```text
provider call
→ profile decoder
→ CanonicalCommand
→ authorize(state) → Permit
→ execute(Permit)
→ Effect/Observation
→ profile renderer
```

A `Permit` would contain the pinned file revision and relevant limits. Tool schemas, Rust input types, validation, and execution arguments would originate from one definition rather than being manually repeated.

## 4. Make contracts lightweight

Before the rewrite, `EditTargetContract` embedded complete file contents. Those values were cloned into compiled surfaces and turn trajectories, which was expensive and complicated persistence.

The rewrite stores file contents once in knowledge and lets action domains refer to file revisions. Authorization inspects the snapshot when necessary, while persisted turn metadata remains small.

Dynamic constraints now specialize known paths and legal actions into the tool schema. The baseline mode retains the authored surface, while executor authorization remains authoritative in every schema mode.

## 5. Stop hashing the entire workspace before every model turn

Workspace observation currently walks the repository and reads every file to compute a global revision. That will eventually dominate latency on large repositories.

I’d use:

- Stable workspace-relative path identities.
- Lazy content hashes for files actually read or modified.
- Exact compare-and-swap validation immediately before writes.
- A workspace epoch that invalidates cached knowledge after Bash or human shell execution.
- Optional filesystem notifications as an optimization, never as the safety mechanism.

This keeps the important safety property without repeatedly hashing unrelated files.

## 6. Make the runtime asynchronous internally

Model streaming, cancellation, subprocess output, timeouts, and signals are naturally asynchronous. The current model API has separate complete and streaming methods with a cooperative sink, while the REPL backend owns threads and cancellation state.

I’d use one streaming model interface and a cancellation token. OpenAI, Codex, tool execution, and terminal rendering would consume the same event stream. A synchronous facade could remain for library callers.

## 7. Separate context addressing from orchestration

I would keep the content-addressed model-context graph, append-only history, branching, provenance, deduplication, and transactional branch heads. The simplification is not to address only large values; it is to stop representing session control flow through several overlapping manifest hierarchies.

Everything eligible to influence a provider request should have a stable content address:

- system prompts;
- ordered conversation messages;
- exact rendered tool results and observations;
- provider continuation and reasoning state;
- tool definitions and JSON Schemas;
- model, reasoning, and provider request options;
- the ordered model-request manifest itself.

Addressing each component is insufficient because ordering affects what the model sees. The complete request manifest should therefore also be addressed:

```text
ModelRequest
├── provider + model
├── system_prompt: b3:...
├── messages: [b3:..., b3:..., b3:...]
├── tools: [b3:..., b3:...]
└── options: b3:...
```

Semantic observations and their exact model-visible rendering should be separate linked objects. This preserves replay across renderer changes:

```text
CommandFinished b3:semantic...
    + tool-result-renderer-v2
    → ToolResultMessage b3:context...
```

The append-only journal should contain the orchestration that links these objects:

```text
UserSubmitted       { message: b3:... }
ModelRequested      { request: b3:... }
AssistantCompleted  { request: b3:..., response: b3:... }
ToolAuthorized      { call_id, action, pinned_revision }
ToolCompleted       { call_id, observation: b3:..., model_result: b3:... }
TurnCompleted       { turn, next_state }
```

Transient UI and lifecycle details that cannot affect future context remain journal events or ephemeral frontend events rather than independent context objects: spinner updates, terminal width, pager activity, cancellation requests, and branch selection.

A sufficient SQLite design would be roughly:

```text
objects(id, kind, schema, bytes)
derivations(id, producer, output_id, input_ids, parameters)
events(id, parent_id, kind, payload, event_hash, created_at)
branches(name, head_event_id)
```

Branch movement and all newly referenced objects should commit atomically. Events can form a hash chain for tamper-evident sequencing, while context objects retain independent content identity and deduplication.

This still allows the CBOR → base64 → JSON representation and the session-specific manifest graph to be simplified. The goal is not less addressing at the model boundary; it is a clearer division:

> Content-address the context; journal the orchestration.

## 8. Make frontends boring

The library should expose something close to:

```rust
RuntimeBuilder
Session::dispatch(Command)
Session::events()
Session::projection()
```

The terminal REPL, one-shot mode, JSONL output, and custom harness would be thin clients. CLI parsing and provider selection would move out of the library root; that composition now lives in `src/frontends/`.

The resulting source layout is:

```text
semantic/   canonical actions, observations, knowledge, and authorization domains
surface/    model-visible schemas, profiles, lowering, and presentation
runtime/    agent execution, session projections, and orchestration
provider/   provider-neutral model protocol and provider adapters
store/      content-addressed objects and the current session journal
repl/       session log, activity bridge, rendering, input, and terminal shell
frontends/  one-shot, human, JSONL, and interactive CLI composition
world/      verified filesystem observation and execution
```

Most importantly, I would not weaken the semantic boundary to simplify the code. The rewrite should still ensure that model-facing syntax never directly determines filesystem authority. I’d simplify how that invariant is represented—not remove it.

## Implementation checklist

- [x] Record the target architecture and the model-context addressing invariant.
- [x] Add characterization tests for replay, provider-state identity, branching, provenance, corruption, and executor safety.
- [x] Introduce one durable session-event vocabulary and pure state projections.
- [x] Make conversation, knowledge, trajectory, and history projections of session events.
- [x] Address exact system prompts, messages, rendered results, tool definitions, provider state, and request options.
- [x] Address the ordered model-request manifest and record request/response derivations.
- [x] Replace overlapping snapshot, delta, trace, and trajectory persistence manifests with journal events.
- [x] Unify built-in and custom execution behind decode → canonical command → authorize → permit → execute → observation → render.
- [x] Generate canonical schemas and executor argument types from one tool definition.
- [x] Specialize dynamic tool schemas from the exact-turn legal action and path domains.
- [x] Replace content-bearing action contracts with lightweight action domains and authorize snapshot text through `KnowledgeState`.
- [x] Rename ambiguous contracts, constraint modes, compilers, and session events around their actual responsibilities.
- [x] Replace full-workspace content hashing with stable paths, lazy file revisions, workspace epochs, and execution-time compare-and-swap checks.
- [x] Replace the dual synchronous model interface with one asynchronous event stream and cancellation token.
- [x] Move CLI composition out of the library root and make REPL, one-shot, human, and JSONL frontends thin event consumers.
- [x] Remove superseded CLI aliases, snapshot/delta persistence, and whole-session CBOR import paths.
- [x] Move content-addressed objects and session-journal persistence into `src/store/`.
- [x] Split provider transport, agent execution, and REPL history/activity/rendering by responsibility.
- [x] Persist named sessions by default in `$HOME/.ansi/sessions.sqlite` with an explicit ephemeral mode.
- [x] Collapse interactive and one-shot operation into one CLI surface without `run` or `repl` subcommands.
- [x] Remove the arbitrary default model-turn ceiling and provide an optional `--max-steps` budget.
- [x] Project live agent activity into one redrawable line and retain a compact completed-turn summary.
- [x] Start fresh sessions lazily by default, persist only nonempty sessions, and reconstruct history only on explicit resume.
- [x] Add workspace-scoped session naming, discovery, interactive resume, and most-recent continuation.
- [x] Preserve exact context replay, branch restoration, and Unix CLI behavior.
- [x] Complete formatting, unit, integration, documentation, clippy, and replay-equivalence checks.
