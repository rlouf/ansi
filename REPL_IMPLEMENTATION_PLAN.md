# Agent Interpreter Implementation Plan

## North star

`ansi` is an interactive interpreter for coding agents. The numbered session
history is the organizing abstraction; provider conversation, semantic
trajectory, knowledge, rendered history, and branch state are projections or
payloads of that history.

The kernel keeps verified world state, canonical actions, model-specific
profiles, agent execution, and terminal presentation separate.

## Implemented foundation

### Interactive agent lifecycle

- `CodingAgent` accepts follow-up user messages after terminal responses.
- Conversation, knowledge, trace, trajectory, and workspace authority survive
  across prompts.
- Model output supports genuine assistant-text streaming and cooperative
  cancellation.
- Action and capability start events are emitted before execution.

### Terminal frontend

- `ReplBackend` is independent of reedline and rendering.
- Natural-language prompts and `!` shell commands share the same semantic
  world.
- Multiline rails, wrapping, numbered prompts, activity rendering, piped input,
  and a credential-free demo are implemented.
- The frontend always refreshes its prompt number from `backend.next_turn()`;
  it does not predict backend state.
- Redirected stdin is one payload, while non-TTY stdout is a raw final-answer
  channel and `--json` is a structured event channel.
- The direct `ansi "prompt"` form shares the explicit REPL runtime.

### Unix process integration

- `!command` and `!` run through `$SHELL` with inherited terminal streams.
- `!!command` retains captured semantic Bash execution and model-visible output.
- Inherited human processes refresh verified workspace state and append a
  typed session delta without becoming model-authored actions.
- Ctrl-O uses `$VISUAL` or `$EDITOR`; large history and context output can use
  `$PAGER`; interactive `%diff` delegates to Git.
- Reedline history persists under the standard user state directory.
- `ansi completions SHELL` generates command-line completion scripts.

### Canonical session history

- Each numbered event points to its parent and stores input, rendered output,
  and one append-only `CodingAgentDelta`.
- Named sessions are branch-head pointers into the event graph.
- `%history` and `%show` walk the active branch lineage.
- Restoration starts at the nearest sparse snapshot checkpoint and replays
  later deltas.
- Manual shell actions append a model-visible user-context message containing
  the canonical command and authoritative result.
- `%diff` appends an unnumbered inspection event and never consumes a prompt
  number or mutates agent state.

### Context and branch transparency

- `%context` prints the next request prefix: system prompt, selected messages,
  tool definitions, exact action contract, constraint mode, and approximate
  token count.
- `%fork` and `%switch` explicitly report `workspace shared`.
- CBOR persistence is opt-in and replaced atomically.

## Remaining work

### Incremental subprocess output

Human shell output is live through inherited streams. Action-start events
already prevent captured model commands from appearing idle. The next step is
extending the semantic world/event boundary with bounded stdout and stderr
chunks while retaining the final authoritative `CommandFinished` observation.

Acceptance criteria:

- output chunks render while the child is running;
- stdout and stderr limits remain enforced;
- cancellation and timeout still kill the process group;
- the final observation reconstructs the complete bounded result;
- replay uses recorded output without rerunning the command.

### Isolated workspace forks

Context branches intentionally share the current directory. Add isolation only
as an explicit operation backed by a Git worktree.

Acceptance criteria:

- ordinary `%fork` remains fast and context-only;
- isolated forks report their worktree path and branch;
- switching contexts switches the associated workspace authority safely;
- deletion is explicit and refuses dirty worktrees unless forced.

### Content-addressed session payloads

The current event log removes cumulative snapshot-per-turn duplication and
uses sparse checkpoints. A later store version can move large repeated values
such as file snapshots, contracts, and rendered output into digest-addressed
objects.

Acceptance criteria:

- events refer to immutable payload digests;
- repeated file contents and contracts are stored once;
- branch creation writes only a head pointer;
- checkpoints remain optional acceleration data;
- reachability-based garbage collection is explicit and recoverable;
- store migrations are versioned and tested.

### Editable context assembly

`%context` is read-only. A future context policy should make message selection
and exclusions inspectable and editable without mutating the canonical event
history.

Acceptance criteria:

- the exact selected event/message set is visible;
- exclusions are separate policy events rather than destructive deletion;
- token estimates distinguish system, conversation, and tool-schema costs;
- the sent provider request can be exported for debugging.

## Delivery order

1. Dogfood the current interpreter and collect real failure cases.
2. Add incremental subprocess output.
3. Add context selection/editing only when concrete context pressure appears.
4. Add isolated Git-worktree forks when branch sharing becomes limiting.
5. Introduce a content-addressed store if durable-session measurements justify
   the added storage complexity.

Do not add more magic commands or a full-screen TUI before the numbered event
model proves stable under sustained use.
