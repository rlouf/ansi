# Architecture

Job cancellation records intent before signalling workers and their private
executor process groups. Cancelling a foreground turn addresses children of
that run, while `ansi cancel JOB` addresses the job subtree. Client suspension,
terminal loss, and unexpected disconnect detach; SIGINT and SIGTERM cancel.
Runtime shutdown services executor cleanup until the workers have stopped.
Recovery expands durable subtree/run cancellation intents before new work can
start, including when a crash interrupted propagation to descendants.
Clarification from a strict filter ends the turn with status 3 and no stdout
artifact. It cannot become a successful answer after a failed question tool.

Each terminal child turn stores one compact result and one parent join, keyed
by its queue identity. Results retain the branch, input snapshot, worktree,
bounded summary, and changes relative to the snapshot. The parent timeline
exposes joins between turns as source-labelled observations. It never inserts
a synthetic tool result or changes an in-flight model request. Descendant
commands retain their own session and execution IDs when projected into the
root shell's history. Completion recreates its import notice; the shell clears
the notice before reading so concurrent completions cannot lose their wakeup.

Waiting parents yield execution capacity and authored locks without releasing
their invocation claims. Resumption reacquires both, including before an
answered `ansi ask` or synchronous child command returns to its Bash script.
The root agent's `jobs` frontmatter pins depth, outstanding-job, execution, and
token-accounting limits for the tree. Each provider call reserves serialized
input bytes plus output allowance and protocol overhead before sending; known
usage reconciles the charge. Missing usage and interrupted requests retain the
reservation across restart. This is a local accounting allowance, not a promise
that every provider's tokenizer or output cap gives an exact spend bound.

Executor startup has a durable barrier: the helper's process identity is
recorded before its command source is released. Recovery stops retained private
executor sessions, fences abandoned job attempts, and records an interrupted
result instead of repeating an unknown mutation. Fully queued jobs can start;
interrupted jobs require an explicit follow-up after inspection. New clients
verify the runtime instance over IPC, so a stale socket or metadata file cannot
masquerade as a ready daemon. Notification queues are bounded hints; clients
read progress from durable journal cursors.
Lease release explicitly unlocks before closing its descriptor, so a copy
inherited during concurrent process spawning cannot retain stale ownership.

Delegated-job admission belongs to the existing runtime actor. A job's
lineage and execution snapshot live in its queued invocation context, distinct
from REPL transcript forks. Git snapshots use an alternate index, include dirty
tracked and non-ignored untracked files, and preserve the parent's index and
checkout. Background clients use the existing turn follower and renderer,
reading durable journal cursors so attachment can replay missed output.
Terminal writes are suppressed while the client is in the background; explicitly
redirected output keeps its normal shell destination.

The CLI registers its executable once for the native launcher. Embedded hosts
keep the ordinary system runner, so an embedding application is never executed
as though it implemented ANSI's internal commands. This packaging boundary is
independent of per-turn shell/REPL context. The plugin broker parses `web` argv
without the terminal UI, so Clap is a core dependency; the terminal feature
still controls the interactive frontend.

The model's Bash executor owns a private controlling terminal and a native Bash
session; it does not wrap the human's terminal. Source completion and process
lifetime are separate: a completed asynchronous source returns its status while
a supervisor retains its terminal, capture files, shims, and executor lease.
Child admission validates that lease and uses its pinned parent brief. Waiting
parents yield their model execution slot and reacquire it before the next call.

Clarification uses `ansi ask` inside Bash. The daemon journals the question and
answer; the human client owns the terminal read. Input ownership is retained
with a client identity and process start stamp, so stopped clients retain their
question and a dead client's question can be reclaimed. A background read stops
the actual native job; after `fg`, its client displays the question and resumes
the existing read. Model supervisors receive an explicit needs-input result and
can answer their direct children or escalate with their own `ansi ask`.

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
model work. Zsh keeps a provisional identity locally and materializes the binding
when capture or an ANSI request first needs the store. Each foreground invocation supplies its current directory while
retaining the bound project revision and session identity. The local and IPC
backends use the same submission path.

The session owns conversation identity and project binding. A host-owned
`InvocationContext` selects `shell`, `job`, or `standalone` mode and an execution cwd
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

Integrated shell turns start or attach to the runtime through its existing
lease and lifecycle sockets. Automatically started hosts claim explicit session
turns only. Each client retains its immutable revision before submission and
addresses that revision over IPC, so a shared daemon does not replace per-turn
agent instructions or project ownership with its active workspace.

Shell turns expose Bash alone. Runtime publish/wait/cancel controls remain
available to other agent invocations but are explicitly disabled for this
surface. Files are read and edited through real shell commands; installed
plugins and enabled web access use leased CLI proxies through the existing
broker. The `web` command uses the same executable shim and argv-forwarding
protocol as installed plugins; the broker parses its arguments and retains
provider credentials. An enabled built-in `web` command and a granted plugin
named `web` cannot share that PATH entry, so broker startup rejects the conflict.
Model subprocesses receive their session identity, an execution marker, and a
runtime-owned executor lease. Child admission validates that lease, pins the
parent's selected agent and completed brief, and enforces the root's limits.
The CLI rejects attempts to silently override the inherited agent, instructions,
or step budget. Worktree cwd is separate from the retained revision's project
root, which continues to resolve authored instructions, skills, and model setup.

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
replay; there is no model-authored completion envelope. Delegated turns derive
a separate compact result for inspection and parent joining. Only a finished
turn with an explicit final answer within the 1 MiB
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

History import runs after an ANSI request or descendant completion, using one shell-owned flag and
the existing cursor/deduplication state. The CLI creates a per-binding notice
before submitting a configured foreground request, so administrative calls do
not need to be classified again by the shell function. The function sets the
flag when it returns; the notice also reaches the parent when an output pipeline
runs the function in a subshell. Import removes the notice before reading and
sets the retry flag; success clears the flag, while failure retains it. A notice
created during import survives for the next prompt. Normal
prompts only check the flag and notice, without opening the store for import.

Explicit `ansi --new` rotates the binding in the owning shell without a model
call; an optional prompt starts a turn in the new conversation. The internal
reset operation validates arguments through the existing CLI parser before
binding. Pending history import finishes first; a failed rebind leaves the old
session usable. An active human submission retains its starting session even
when it contains a reset. Earlier records and native history remain available.
ANSI does not replace `clear`, any ZLE widget, or any keybinding.

CLI shell/job execution uses a fresh native Bash per call; the standalone REPL
and embedding library retain the ordinary system runner. Neither persists shell
variables or cwd changes across calls or alters the human's shell. Native child
processes remain owned by their original Bash, while delegated jobs have durable
IDs. The returned capture ends at source completion; later asynchronous output
requires an explicit destination or child trace inspection. Explicit Bash
deadlines terminate that private shell and detach its daemon clients; explicit
job cancellation controls the admitted work. Spawn-environment control, durable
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
