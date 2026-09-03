# Architecture

This is the map a contributor needs before reading code: the vocabulary, the
layers, the invariants each layer keeps, and the decisions that are expensive
to revisit. The README explains what ansi does for a user; this explains how
the crate is shaped and why.

## Layout

The repository is a workspace. The `ansi` package is the root; specification
crates live under `crates/` and their conformance vectors under `spec/`.

```text
Cargo.toml           ansi, the root package, plus the workspace
src/                 the runtime, store, interpreter, UI, and CLI
src/host/            the runtime host copied from zeta: sockets, scheduler, ingress
crates/substrate/    ansi-substrate, implementing spec/substrate-v0.md
crates/journal/      ansi-journal, implementing spec/journal-v0.md
crates/ipc/          ansi-ipc, implementing spec/ipc-v0.md
crates/manifest/     ansi-manifest, agent declarations and project manifests
crates/dispatch/     ansi-dispatch, the SQLite journal-v0 store, queues, claims, and waits
crates/executor/     ansi-executor, the Executor trait and the local filesystem executor
crates/agent/        ansi-agent, the provider-neutral agent runner and its tool declarations
spec/                the specifications and their conformance vectors
```

## Vocabulary

| Word | Means | Never means |
|---|---|---|
| turn | One numbered user submission in the transcript (`1 │ …`) | A model call |
| step | One model generation plus the calls it produced | A user submission |
| attempt | One provider request within a step; retries add attempts | |
| action | A canonical, typed operation (`Read`, `Edit`, `Bash`, …) | A model-visible tool name |
| observation | What the world reported after an action or an ambient scan | Model output |
| knowledge | The files, revisions, and snapshots derived from observations | The conversation |
| action domain | The actions legal right now, derived from knowledge | Stored state |
| tool | A model-visible name bound to an action or a capability | |
| capability | An extension tool that runs outside the world and never touches knowledge | A world action |
| effect | An external side effect with a durable planned/started/terminal lifecycle | |
| journal | The append-only stream of `SessionEvent` facts for one session | The transcript |
| transcript | The numbered entries a person sees, each wrapping journal events | The journal |
| session | The user-facing thing that is named, resumed, forked, and listed | |

## Layers

Dependencies point down. Nothing below `runtime` imports it.

```text
cli ─────┐
ui ──────┼──▶ interpreter ──▶ transcript
         │         │
         └─────────┴──────▶ runtime ──▶ store
                              │
             ┌──────┬─────────┼──────────┬────────┐
             ▼      ▼         ▼          ▼        ▼
          provider  surface   world    effect   skill
             │        │        │         │
             └────────┴────┬───┴─────────┘
                           ▼
                 semantic  capability  environment  substrate
```

- `semantic`: `Action`, `Observation`, `KnowledgeState`, `ActionDomain`,
  `FileRef`, `Revision`, `WorkspacePath`. Closed vocabulary; no I/O.
- `capability`: `ToolId`, `ToolContract`, the `Capability` extension trait,
  `SessionContext`, `CancellationToken`.
- `crates/substrate`: the `substrate-v0` specification shared with zeta:
  canonical JSON, domain-separated BLAKE3 addresses, objects, derivations,
  refs, and a blob store. Every ansi identity is minted through it under an
  ansi-specific `Domain`; the appendix of `spec/substrate-v0.md` lists them.
- `world`: the `World` trait and the filesystem implementation, split into the
  cap-std sandbox (`dir`), revision cache (`revision`), search, edit, and
  process supervision. The world owns tool contracts and retry policy.
- `surface`: profiles, presentations, lowering from model-visible calls to
  actions, and schema compilers. Knows syntax and knowledge, never execution.
- `provider`: the conversation protocol, `Prompt`, `ModelRequest`, the
  synchronous `ConversationModel` trait, one HTTP/SSE transport, and the
  Codex and OpenAI adapters.
- `effect`: effect identities and lifecycle events.
- `runtime`: the agent loop (`CodingAgent`), the journal and its projection,
  context transforms, trajectories, and the `Harness` composition root.
- `store`: the SQLite content-addressed store and the session journal on top
  of it: leases, checkpoints, lineage, provenance, `schema.rs` for every
  persisted kind.
- `transcript`: numbered entries and `RecordedOutput`.
- `interpreter`: UI-independent requests, events, and session coordination.
- `ui`, `cli`: the terminal REPL and the binary. A second UI depends on
  `interpreter` alone.

## Invariants

- Knowledge changes only through observations; the action domain is derived,
  never stored.
- Every mutation names the revision it was generated against; the world
  rehashes before it replaces and rejects stale actions. The domain check and
  the world check are deliberate defense in depth.
- Every model attempt is journaled before dispatch with the exact request,
  action domain, and schema mode. Every external effect is journaled as
  planned and started before it runs and as completed, failed, or ambiguous
  after. A crash leaves an ambiguous effect that is never re-run automatically.
- The projection replays from one `ProjectionFact` input, whether it comes
  from a live event or a compact persisted fact, so validation has one path.
- Capabilities never inject knowledge. Their output reaches the conversation,
  never `KnowledgeState`.
- `ConversationModel::generate` blocks. The interpreter runs each step on a
  worker thread and cancels through the shared token.

## Format decisions

- Workspace identity is the canonical root's OS bytes. Symlink aliases collapse;
  moving a workspace hides its sessions.
- The transcript event counter is part of the event manifest and is reserved
  through the store's high-water setting. It is load-bearing for recovery and
  is not portable between stores.
- Provider state stays in the conversation digest because it shapes the next
  wire request.
- Identities are canonical JSON under a substrate domain, never CBOR and never
  serializer-order dependent. Stored objects are substrate objects; object payloads
  are the data itself and scalar payloads sit under `$value`. Their addresses
  are what `zeta traces` expects.
- A format bump is a new store. The version check names the file and the way
  out; nothing migrates.

## Where to add things

- A provider: implement `ConversationModel` in `provider`, reuse `transport`,
  keep provider-specific state in `ProviderState`.
- A profile: bind presentations in `surface::profile`; unknown targets and
  duplicate names fail at `HarnessBuilder::build`.
- A capability: implement `Capability`, register it on the builder, bind it in
  a profile.
- A world: implement `World` and `WorldProvider`; the runtime asks the world
  for retry policy and tool contracts.
- A UI: consume `interpreter` only.
