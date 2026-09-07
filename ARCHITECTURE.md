# Architecture

This is the map a contributor needs before reading code: the vocabulary, the
layers, the invariants each layer keeps, and the decisions that are expensive
to revisit. The README explains what ansi does for a user; this explains how
the repository is shaped and why.

## Layout

The repository is a workspace. The `ansi` package is the root; specification
crates live under `crates/` and their conformance vectors under `spec/`.

```text
Cargo.toml           ansi, the root package, plus the workspace
src/cli/             the binary: arguments, the REPL runner, output routing
src/ui/line/         the terminal: parsing, rendering, paging, the shell
src/interpreter/     the boundary a user interface talks to: SessionHost, events, inspections
src/transcript/      the vocabulary a transcript is made of: outputs, shells, errors
src/host/            the runtime host: actor, scheduler, interactive host, Codex login
crates/substrate/    ansi-substrate, implementing spec/substrate-v0.md
crates/journal/      ansi-journal, implementing spec/journal-v0.md
crates/ipc/          ansi-ipc, implementing spec/ipc-v0.md
crates/manifest/     ansi-manifest, agent declarations, skills, schedules, events
crates/dispatch/     ansi-dispatch, the SQLite journal store, queues, claims, waits
crates/executor/     ansi-executor, the Executor trait and the local filesystem executor
crates/plugin/       ansi-plugin, plugin manifests, curated commands, projection, permissions
crates/agent/        ansi-agent, the provider-neutral runner, model gateways, tool declarations
spec/                the specifications and their conformance vectors
```

## Vocabulary

| Word | Means | Never means |
|---|---|---|
| session | A conversation with one agent; the unit a person names, resumes, forks, and lists | A process |
| turn | One queue item on a session, numbered in queue order (`1 │ …`); a user message, a schedule firing, or a declared event | A model call |
| attempt | One execution of a queue item; dispatch retries background attempts under the agent's policy | A provider request |
| model call | One provider request within an attempt | A turn |
| tool call | One capability the model invoked, run by an executor | A shell the person typed |
| agent | A declaration: instructions, tools, skills, schedules, accepted events; the built-in `interactive` agent is what plain `ansi` runs | A process |
| event | One journal-v0 fact: ingress, a dispatch lifecycle fact, or an agent fact | A UI event |
| journal | The append-only sequence of events in the shared database | A transcript |
| transcript | The numbered turns a person sees, projected from the journal | Stored state |
| executor | Where a tool call's workspace effects happen: the local filesystem today, a sandbox later | The model |
| host | What runs sessions for a user interface: in this process, or behind `ansi serve` | The machine |

## Layers

### Foreground shell sessions

A shell binding is an `ansi.shell.bound` journal fact, independent of queued
model work. It lets an interactive zsh own a durable conversation before its
first prompt. Each foreground invocation supplies its current directory while
retaining the bound project revision and session identity. The local and IPC
backends use the same submission path.

The session owns conversation identity and project binding. A host-owned
`InvocationContext` selects `shell` or `standalone` mode and an execution cwd
for each requested turn. Mode selects tools, runtime controls, command recording,
and response presentation; cwd only selects the execution directory. Standalone
clients resolve the agent's declared base directory, while shell clients supply
their actual directory.

The context travels with the message through local submission or IPC
`session.start/send`. Dispatch stores the opaque object on
`session.message.requested` atomically with the queue binding. Execution,
retries, recovery, and replay read that turn's snapshot. The host rejects invalid
context before queueing. Events without context use ordinary agent behavior;
historical `ansi.shell.context` facts no longer select mode or cwd, and older
records are not migrated.

CLI arguments live in `cli/args.rs`. `cli/entry.rs` resolves launches, collects
stdin, opens hosts, wires cancellation, and submits one-shot prompts as literal
`InterpreterRequest::Text`. `cli/repl.rs` owns the terminal loop, slash-command
parsing path, and `ReplSession` state. Both use `SessionHost` and the shared
submission and activity presentation in `cli/output.rs`. Keeping launch code in
the existing entry module makes it larger, but gives the REPL a narrow ownership
boundary without adding another execution or presentation layer.

Shell turns expose Bash alone. Runtime publish/wait/cancel controls remain
available to other agent invocations but are explicitly disabled for this
surface. Files are read and edited through real shell commands; installed
plugins and enabled web access use leased CLI proxies through the existing
broker. Model subprocesses receive their session identity and an execution
marker, so recursive invocations can be rejected before queueing in v0.

`ansi.shell.command` facts reference immutable `ansi.shell_command.v1` CAS
objects, captured independently of model requests or prompt selection. Both
human hooks and agent execution use `append_session_event` at the host boundary;
the general journal and CAS crates keep their existing interfaces. Objects carry
source, cwd, actor, execution/session identity, available run/call identity, and
lifecycle status. Human capture writes one completed object with both timestamps;
agent start and completion are separate objects sharing an execution ID.
Journal cursors order events; prompt observations retain the original object
references. Cursor and object address are projected fields, not object contents.

Object persistence precedes journal append. A failed append can leave an
unreferenced immutable object; a successful event never precedes its object.
Retries preserve event identity, and history reads reject missing or invalid
references. This keeps the storage change local to the host while making history
inspection depend on the CAS as well as the journal. Earlier inline command
records are not migrated.

Agent completion also stores `ansi.shell_output.v1` objects, linked from the
command record, with up to 12,000 characters of each stream and truncation flags.
Human commands have no output object unless output was actually captured.
`ansi history --object ADDRESS` dereferences either record type without a model.
A post-spawn callback distinguishes a running command from a spawn failure;
completion records status, cwd, actor, identity, and interruption.
Recovery marks abandoned executions as unknown without replaying them. The
latest lifecycle event supplies the import cursor, so a running record cannot
hide its later completion. The original Bash result remains attached to its
real model call.

The conversation's session ID is independent of a request's turn and run IDs.
The existing `runtime.attempt.completed` record retains the final model answer
and stop reason. Shell requests use that committed answer for live output and
replay; there is no model-authored completion envelope or separate derived job
result. Only a finished turn with an explicit final answer within the 1 MiB
limit succeeds. Empty text is valid. Failed or cancelled attempts, incomplete
transport, and exhausted step budgets remain unsuccessful for the client.
The runtime's attempt lifecycle and retry policy keep their existing semantics;
a completed attempt can report an early stop that the shell client treats as
an incomplete turn. Exit zero reports normal turn completion, without claiming
that the objective was achieved or verified.

Live rendering buffers terminal answer text until the runtime finishes. When
both streams are terminals, the final answer uses the indented stderr renderer;
otherwise its exact text reaches stdout. Intermediate commentary is transient
in a terminal and omitted from redirected stderr. Thinking, tools, and status
remain on stderr. Replay uses the same committed answer and retains command
activity and runtime diagnostics. Human and agent command records remain
structured independently of the final response format.

Human submitted-line observations are JSON data above the instruction in the
user message. They carry actor, cwd, timing, and the shell's submitted-line
status, without claiming output capture or per-pipeline-stage statuses. Recent
observations are bounded to 32 KiB, with omitted records still addressable in
the CAS through history inspection. Piped evidence is a separate field. These observations never
become synthetic model tool calls or results.

`preexec` stores submission metadata in shell variables without starting a
capture process. `precmd` reads the exit status first and writes the completed
human record in one CLI call. No pending buffer or capture retry loop remains;
a failed capture warns and drops that record, and exiting before `precmd` leaves
no durable human execution record.

History import runs only after an ANSI request, using one shell-owned flag and
the existing cursor/deduplication state. The CLI creates a per-binding notice
before submitting a configured foreground request, so administrative calls do
not need to be classified again by the shell function. The function sets the
flag when it returns; the notice also reaches the parent when an output pipeline
runs the function in a subshell. Successful import clears the flag and removes
the notice using a zsh builtin; failed imports retain the flag for retry. Normal
prompts only check the flag and notice, without opening the store for import.

Explicit `ansi --new` rotates the binding in the owning shell without a model
call; an optional prompt starts a turn in the new conversation. The internal
reset operation validates arguments through the existing CLI parser before
binding. Pending history import finishes first; a failed rebind leaves the old
session usable. An active human submission retains its starting session even
when it contains a reset. Earlier records and native history remain available.
ANSI does not replace `clear`, any ZLE widget, or any keybinding.

Execution still uses a fresh `/bin/sh -c` for each call, with null stdin and
the existing environment behavior. Agent shell state does not persist across
calls or alter the human's shell. Explicit spawn-environment control, durable
redaction, and forgetting/retention are v3 work.

Dependencies point down. Nothing below `host` imports it.

```text
cli ─────┐
ui ──────┼──▶ interpreter ──▶ transcript
         │         ▲
         └──▶ host ┘ (implements SessionHost)
               │
   ┌───────────┼──────────┬──────────┬──────────┐
   ▼           ▼          ▼          ▼          ▼
 agent      dispatch   manifest     ipc      plugin
   │           │                               │
 executor   journal                            │
   │           │                               │
   └───▶ substrate ◀───┴───────────────────────┘
```

- `substrate`: canonical JSON, domain-separated BLAKE3 addresses, objects,
  derivations. Every identity in the system is minted here.
- `journal`: the journal-v0 event, its payload identity, and the chain.
- `dispatch`: the SQLite store. Journal appends, queue items, attempts,
  claims, waits, effects, and the substrate object tables, under one
  transaction owner. Queue and attempt tables are read models of the journal.
- `manifest`: agent Markdown with YAML frontmatter, skills, schedules, event
  schemas, and whole-project validation.
- `executor`: the `Executor` trait (read, write, list, edit, patch, grep,
  ast_grep, bash) and `LocalExecutor`. A sandbox is a second implementation.
- `plugin`: the plugin manifest, its curated command line, the projection
  onto a server's tool catalogue, renderers, and permission classes. Pure:
  the host performs the call it plans.
- `agent`: the runner. It builds prompts from a session's timeline, calls the
  model, validates tool calls, runs them through an executor, and appends one
  journal event per model call and tool call as it goes.
- `ipc`: the ipc-v0 JSON-RPC framing and session rules a provider process or
  a remote client speaks.
- `host`: the runtime actor over dispatch (lanes, scheduler, leases), the
  interactive host that runs REPL sessions on it, project revisions, and the
  Codex login store.
- `interpreter`: `SessionHost`, the requests a UI submits, the events it
  renders, and the inspection payloads it shows. Host-neutral data only.
- `transcript`: recorded outputs, shell inputs, and session errors.
- `ui`, `cli`: the terminal REPL and the binary. A second UI depends on
  `interpreter` alone.

## Invariants

- A session's history is its journal. A later turn receives every prior
  event on the session, and on a fork's parent up to the fork point, as the
  prompt builder's timeline. Nothing about a conversation lives only in memory.
- The runner appends a model call's event and a tool call's event before the
  next step begins. A crash leaves an accepted call without a result and
  nothing else; recovery marks it interrupted and re-runs nothing.
- `runtime.*`, `zeta.*`, and `ansi.*` events are facts, never ingress: dispatch
  indexes them but creates no work item for them. External ingress cannot
  use those namespaces.
- Interactive sessions run with no retry policy. Background runs keep
  dispatch's policy, and a bash call whose effect started but never finished
  dead-letters the item rather than running twice.
- The in-process host serves interactive sessions only. It never fires
  schedules, so a REPL beside a server never claims the server's work.
- Every workspace shares one database under `~/.ansi`; a session reaches its
  workspace through its queue items' project revision.

## Format decisions

- Journal event types, capability ids, object schemas, and scheduler event
  types keep their `zeta.` names: they are vocabulary recorded in stored
  journals and conformance vectors, not package names.
- Spec contexts (`zeta-os 2026-08 cas object`, …) and spec names
  (`substrate-v0`, `journal-v0`, `ipc-v0`) are format identities and never
  change with package names. ansi-owned additions live in spec appendices.
- Event payloads carry addresses of stored objects, never a copy of an object
  the store already holds. The prompt a model call used is a stored object the
  event names.
- Identities are canonical JSON under a substrate domain, never
  serializer-order dependent.
- A schema epoch change rebuilds dispatch's projections from the journal;
  nothing migrates rows.

## Where to add things

- A workspace tool: declare it in `crates/executor/src/declarations.rs`,
  implement it on the `Executor` trait, and route it in the agent's tool
  executor. A tool that reaches the network instead of the workspace, like
  web search, is declared and implemented in `crates/agent/src/tools/`.
- An executor: implement `Executor` in its own module of `crates/executor`.
- A model API: add a gateway in `crates/agent/src/model/`.
- An agent: a Markdown file in the workspace's `agents/` directory; no code.
- A connector: a process speaking ipc-v0, launched by the host's process
  executor.
- A plugin: a manifest and a skill under `plugins/<name>/`; no code. The
  manifest maps subcommands onto an MCP server's tools.
- A UI: consume `interpreter` only and hand it a `SessionHost`.
