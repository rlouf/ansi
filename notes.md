# ansi: codebase map

## Short version

**ansi** is an interactive interpreter for coding agents. Its kernel keeps five
concerns separate:

```text
numbered session events
  -> provider-neutral conversation
  -> authoritative KnowledgeState
  -> exact model-turn Trajectory
  -> terminal rendering

ModelProfile + ActionContract -> model-visible surface
model output -> canonical Action -> World -> authoritative Observation
```

The interface is intentionally simple, but the runtime underneath it is not a
chat loop disguised as a REPL. Pi `read`, Claude Code `Read`, and shell-shaped
`cat` all lower to the same semantic operation and pass through the same live
execution checks.

Knowledge-derived action contracts are the distinguishing experiment: the
runtime derives the legal next-action domain from verified state instead of
relying on prompt instructions alone.

## What it does

Run the interpreter from the workspace it should operate on:

```bash
codex login
cargo run -- repl \
  --profile pi \
  --constraints unconstrained \
  --max-turns 20
```

The terminal accepts:

- natural-language prompts;
- `!command` inherited human shell processes and `!` interactive subshells;
- `!!command` captured, model-visible semantic Bash actions;
- `%history` and `%show N` history inspection;
- `%context` next-request inspection;
- `%diff` transient worktree inspection;
- `%fork N`, `%sessions`, and `%switch NAME` context branching;
- `%quit`, Ctrl-D, and cooperative Ctrl-C cancellation.

Human `!` processes use `$SHELL` with inherited terminal streams and refresh
the semantic world afterward. They are session events, not model actions, and
their terminal output is not captured. `!!` uses the canonical `Action::Bash`
path; its bounded command result enters the provider-neutral conversation, so
a later prompt such as “fix that failure” has the necessary context.

The default provider reuses Codex CLI OAuth credentials for ChatGPT-subscription
access and streams the Codex Responses protocol. Its opaque response items are
stored with the semantic assistant turn so encrypted reasoning and function
calls can be replayed after persistence or branching. The OpenAI-compatible
Chat Completions adapter remains available with `--provider openai` or by
supplying `--base-url`. Action-start events render before execution. Subprocess
stdout and stderr for model and `!!` actions are bounded and collected
concurrently, but are displayed after completion. Human `!` subprocess output
is live because it inherits the terminal.

## Session monitoring

The default transcript is a compact projection of authoritative session state,
not a dump of every captured byte. It should answer whether the agent is still
working, what it is doing, whether an action succeeded, and whether the user
needs to intervene:

```text
12 | Fix the parser tests

   ◌ thinking · 7s

   $ cargo test
     failed · exit 101 · 14s · 186 lines captured
     error: 2 tests failed

   > edited src/parser.rs

   I fixed the boundary condition.
```

Model and action lifecycle updates are transient terminal state. They are
replaced as execution advances instead of accumulating as transcript lines.
The runtime emits an activity event when work starts, updates its elapsed time
once per second while the provider or subprocess is blocked, and emits a final
activity event before the next durable event. `--json` exposes the same
`Activity`, `ActivityFinished`, and `CommandResult` channel without terminal
cursor control.
Completed command results are durable but compact: small output is shown in
full, successful large output keeps its final meaningful line, and failed
large output keeps a bounded stderr tail with stdout as a fallback. The
summarizer is deterministic and never invokes a model.
Long command headers use terminal-width previews that preserve the command's
beginning and tail, or its first line and line count for multiline commands.
This is presentation-only: execution, semantic history, `%output N`, and
`--json` retain the exact command.

Complete bounded stdout and stderr remain in `CommandFinished`, the semantic
trajectory, model context, and persisted session deltas. `%output N` retrieves
that evidence for turn `N`; `%show N` retains the compact monitoring view.
Redirected stdout remains final-answer-only, while `--json` exposes structured
model activity and command outcomes for external monitors.

Redirected stdin is consumed in full as one payload. A positional prompt and
stdin are combined as instruction plus context. Non-TTY stdout contains only
the final answer, diagnostics go to stderr, and `--json` emits structured
events. The direct `ansi "prompt"` form and the explicit `ansi repl "prompt"`
form use the same runtime.

Interactive history is persistent. Ctrl-O delegates multiline composition to
`$VISUAL` or `$EDITOR`; `%history` and `%context` delegate to `$PAGER`; `%diff`
delegates to Git in a terminal; `ansi completions SHELL` generates completion
scripts.

The one-shot `ansi run` command uses the same kernel without the terminal
frontend.

## The canonical session model

The numbered session event graph is the REPL's organizing abstraction. Each
event stores:

```text
event id + parent id + optional branch-local turn number
+ submitted prompt or manual shell command
+ rendered output
+ append-only CodingAgentDelta
+ occasional CodingAgentSnapshot checkpoint
```

Named branches are pointers to event heads. History and `%show` are derived by
walking the active head's lineage and selecting numbered events. Inspections
such as `%diff` remain canonical events without consuming a prompt number.
Restoring or switching finds the nearest checkpoint and replays later deltas.
Checkpoints occur at power-of-two turn
numbers, avoiding the old design in which every turn copied the entire
cumulative conversation, knowledge, trace, and trajectory.

The CBOR store is rewritten atomically when its logical append-only event graph
changes. Payloads are delta encoded but are not yet split into a separate
content-addressed object store.

Forking branches the conversation, knowledge, trace, and trajectory. It does
not fork the directory: all contexts share the live workspace. The command
output states `workspace shared` to make this boundary visible. True isolated
forks will require explicit Git-worktree support.

## Context transparency

`%context` shows the provider request prefix that would be used if generation
started next:

- complete system prompt;
- provider-neutral selected messages;
- compiled model tool definitions;
- exact knowledge-derived `ActionContract`;
- constraint mode;
- approximate input-token count.

The next natural-language user message is necessarily absent until it is
submitted. A fresh workspace observation is used for the preview without
mutating the running agent.

## Runtime loop

```text
submit user input
  -> observe workspace
  -> reduce Observation into KnowledgeState
  -> derive exact ActionContract
  -> compile ModelProfile + contract into a model surface
  -> invoke the model, streaming assistant text when available
  -> decode profile syntax
  -> lower to canonical Action or CapabilityInvocation
  -> validate against the pinned contract
  -> execute in the World
  -> reduce and render authoritative Observation
  -> append the session event delta
```

The exact contract is pinned for the whole assistant response. The world still
checks live revisions immediately before mutation, so generation constraints
never replace executor-side validation.

## Architecture

```text
src/repl/          parser, terminal frontend, renderer, canonical event backend
src/semantic/      Actions, Observations, KnowledgeState, ActionContract
src/world/         authority boundary and filesystem implementation
src/surface/       profiles, presentations, lowering, compiler seam
src/runtime/       harness composition, agent lifecycle, traces, trajectories
src/provider/      conversation protocol and OpenAI-compatible transport
src/capability/    custom capability contracts and execution
```

### Semantic state

`semantic/action.rs` defines `Read`, `Write`, `Edit`, `Glob`, `Search`, and
`Bash`. `semantic/observation.rs` defines authoritative results.
`KnowledgeState` changes only by applying those observations.

Edits and overwrites are read- and revision-gated:

```text
observe file F at R1 -> Read(F) is legal, Edit(F) is not
Read(F at R1)        -> Edit(F, base=R1) becomes legal
ambient change       -> stale R1 edit authority is revoked
Read(F at R2)        -> Edit(F, base=R2) becomes legal
```

### Model profiles and canonical actions

Profiles own the names, schemas, prompts, parsing, and result rendering the
model sees. They do not own filesystem behavior. The packaged profiles are:

- `pi`: `read`, `bash`, `edit`, `write`;
- `claude-code`: `Read`, `Write`, `Edit`, `Glob`, `Grep`, `Bash`;
- `shell-command`: strict `cat PATH` and `rg QUERY` text plus structured
  mutation and process tools.

Custom `Capability` implementations remain separate from semantic actions.
Their output can affect the transcript but cannot inject trusted facts into
`KnowledgeState`.

### Provider transport

`provider/conversation.rs` implements the append-only user, assistant, and
correlated tool-result protocol. A BLAKE3 chain digest identifies exact
conversation prefixes without copying message payloads into trace cursors.

`provider/model.rs` implements synchronous OpenAI-compatible Chat Completions
requests and streaming SSE responses. It supports bearer tokens, optional
reasoning effort, bounded responses, usage and timing metadata, fragmented tool
calls, cancellation, and retry classification. `provider/codex.rs` reuses
Codex CLI OAuth credentials and implements the ChatGPT Codex Responses stream,
including durable replay of opaque response items.

## What is complete

- Model-backed numbered REPL, direct one-shot CLI, and Unix pipeline modes.
- Multi-turn provider conversation and manual-shell context integration.
- Genuine assistant-text streaming and cooperative cancellation.
- Immediate model-action and capability-start rendering.
- Inherited `$SHELL` escapes with live terminal I/O and captured `!!` actions.
- `$EDITOR`, `$PAGER`, Git pager/diff, persistent history, and completion hooks.
- Canonical branched session event log with delta persistence and checkpoints.
- `%context` request-prefix inspection and non-numbered `%diff`.
- Pi, Claude Code, and shell-command model profiles.
- Stable file identities, typed observations, read authority, and revision
  checks.
- Knowledge-derived contracts pinned per model turn.
- Serializable semantic trajectories, retries, limits, usage, and timing.
- Custom capabilities that cannot directly mutate semantic knowledge.

## What is not complete

1. `DotTxtCompiler` is an explicit unsupported integration seam; dynamic
   constrained generation is not implemented in this crate.
2. Static and unconstrained compilation currently emit the same profile-authored
   schemas.
3. Forked contexts share one workspace; isolated Git-worktree forks do not yet
   exist.
4. Assistant text and human shell output stream, but model-authored and `!!`
   subprocess output does not stream incrementally.
5. Session payloads are delta encoded, but there is no content-addressed object
   store or garbage collection.
6. There is no scheduler, TUI, or multi-agent runtime.
7. Bash is not sandboxed and has the operating-system authority of `ansi`.
8. One-line `!cd` and `!export` affect only their child process. Use the `!`
   subshell for a sequence that needs persistent shell-local state.

## Best reading order

```text
README.md
  -> src/repl/backend.rs           # canonical numbered event graph
  -> src/runtime/agent.rs          # model lifecycle and deltas
  -> src/semantic/contract.rs      # legal next-action domain
  -> src/semantic/knowledge.rs     # authoritative reducer
  -> src/surface/profile.rs        # model dialects
  -> src/surface/lowering.rs       # dialect -> Action / Capability
  -> src/world/filesystem/mod.rs   # execution and safety
  -> src/provider/model.rs         # buffered and streaming transport
  -> tests/repl_backend.rs         # interpreter behavior
```
