# Custom Agents, Skills & Automation

Once you've used `ansi` interactively, you can turn repeatable tasks into plain Markdown files checked into your repository — and run those exact same agents on demand, on a cron schedule, or in response to events.

## Custom agents (`agents/`)

An agent is a Markdown file with a small YAML header under `agents/<slug>.md` (or a directory at `agents/<slug>/AGENT.md` when it also ships helper scripts, hooks, or private skills).

### Create an agent with `ansi new`

```sh
# Basic project agent
ansi new agent reviewer

# Pre-populated with model, plugins, schedules, or event routing
ansi new agent nightly --schedule "0 9 * * 1" --plugin linear:read
ansi new agent triage --on github.issues --emits triage.done
ansi new agent worker --dir           # Directory-backed (adds bin/, hooks/, skills/)
ansi new agent default --global       # Customize your personal default interactive agent
```

In an interactive terminal, `ansi new` opens the file in `$VISUAL` or `$EDITOR` and validates the frontmatter as soon as you save and close (`--no-edit` skips opening the editor).

Agents cannot edit `agents/` themselves: it is read-only inside the sandbox, with `skills/`, `events/`, `plugins/` and `ansi.toml`. Edit agent files from your terminal, or set `[sandbox] read_only` in `ansi.toml` ([details](models-and-environment.md#what-a-session-cannot-write-sandbox)). An agent that may edit another agent's files is given them with `mounts:`, which goes through the runtime and is unaffected.

### Example agent (`agents/map.md`)

```markdown
---
name: Repo Map
description: Keeps MAP.md accurate as the repository evolves.
model: claude
schedules:
  - cron: "30 21 * * 0"
---
Inspect every top-level directory in /workspace and update MAP.md so each
directory has an accurate one-line description. Keep changes minimal.
```

Run any declared agent interactively or one-shot:

```sh
ansi --agent map 'Refresh MAP.md now'
ansi --agent reviewer
```

List declared agents in your workspace:

```sh
ansi agents
```

### Customizing your default interactive agent

If you want plain `ansi` (without `--agent`) to follow your personal style across every repository, create a global default agent:

```sh
ansi new agent default --global
```

This creates `~/.ansi/agents/default.md`. Whenever you want to bypass it and run the clean built-in agent, pass `ansi --raw`.

For one-off instruction overrides without creating a file in `agents/`, pass `--instructions path/to/prompt.md`.

### Useful agent frontmatter options

| Field | What it controls |
|---|---|
| `name`, `description` | Human-readable label and summary (`name` defaults to the filename slug) |
| `model` | Named model profile (e.g. `claude`), or an object with `profile`, `temperature`, `thinking`, `max_tokens` |
| `runner` | Execution harness: `native` *(default)*, `claude`, or `codex` |
| `extends` | Inherit settings, instructions, and directory assets from another agent slug (project or `~/.ansi/agents/`) |
| `plugins` | Per-plugin permission grants, e.g. `linear: [read]`, `gmail: [read, write]` |
| `skills` | Restrict to specific skill names (when omitted, the agent sees all discovered skills) |
| `schedules` | Cron expressions (`- cron: "0 9 * * 1"`, optional `timezone` and `catchup`) |
| `subscribes` | Event types, shell globs (`github.*`), or `{event, where}` payload filters |
| `publishes` | Event types this agent is allowed to publish via `/events/publish` |
| `input` | Optional JSON Schema for the first direct invocation and later explicit structured inputs |
| `output` | Enforce a JSON Schema on the final answer (and optionally auto-publish it as an `event`) |
| `session` | `per-event` *(default for event-triggered runs)*, `shared`, or a template |
| `limits` / `max_model_calls` | Cap steps, timeouts, or hook retries |
| `jobs` | Cap nested subagent depth and concurrency (`max_depth`, `max_outstanding`, `max_executing`) |
| `locks` | Named locks so overlapping runs don't race on the same resource |
| `mounts` | Mount another agent's `sessions`, `AGENT.md`, `bin`, `hooks`, or `skills` read-only/read-write under `/agents/<slug>/` |
| `enabled` | Set `false` to pause an agent without deleting it |

Unknown keys are rejected when the workspace loads, so typos are caught early by `ansi doctor`.

## Callable agents with structured inputs

Declare an input contract in an agent's frontmatter:

```yaml
input:
  schema:
    type: object
    properties:
      number: {type: integer, minimum: 1}
    required: [number]
    additionalProperties: false
```

A direct turn can supply an input object separately from its instruction.
For example, the [Python SDK](../sdk/python/README.md) accepts
`session.run("Review this PR", input={"number": 42})`. The runtime validates
the first turn and any explicit input on later turns. Ordinary text
follow-ups are still allowed. Input is retained in the turn's request event,
readable at `/events/trigger.json` under `payload.input` while the turn runs.
Child spawn and send actions accept the same object. Event-routed agents
continue to receive the original event payload.

## Reusable skills (`skills/`)

Skills are focused, reusable playbooks and checklists stored at `skills/<name>/SKILL.md` (in your repo) or `~/.ansi/skills/<name>/SKILL.md` (globally for you).

```sh
ansi new skill code-review
ansi new skill release --bin        # Also creates an executable starter in bin/
ansi new skill notes --global       # Personal skill across all projects
```

Inside the VM, agents see their granted skills under `/skills/` and read `/skills/<name>/SKILL.md` on demand when a task matches — keeping system prompts lean until a skill is actually needed. Any executables in a skill's `bin/` folder are mounted automatically on `PATH` inside the VM.

Check discovered skills in the REPL with `/skills` or from your terminal with `ansi doctor`.

## Directory-backed agents: helper scripts & hooks

When an agent needs deterministic guardrails or helper scripts, use a directory-backed agent (`ansi new agent worker --dir`):

```text
agents/worker/
├── AGENT.md
├── bin/               # Read-only helper scripts automatically added to PATH in the VM
├── hooks/
│   ├── pre-command    # Runs before each Bash command
│   ├── post-command   # Runs after each Bash command
│   └── pre-finish     # Runs before the agent delivers its final answer (e.g. verify tests pass)
├── skills/            # Private skills visible only to this agent
└── policy.rbr         # What this agent may do with its tools (see Policies)
```

Hooks are ordinary executable scripts (with a `#!` shebang) that run inside the session's VM shell — like Git hooks for your agent.

## Policies

Grants say which tools an agent has. A policy says what the agent may do with
them: which calls, with which arguments, after which other calls. Policies
live beside the agents they govern.

```text
agents/
├── policy.rbr         # Every agent, and your own sessions
├── lib/               # Libraries that policy imports
└── liaison/
    ├── AGENT.md
    ├── policy.rbr     # The agent `liaison`, on top of the first
    └── lib/
```

* **A call must pass every policy that governs its caller.** The project's
  policy is asked first, then the agent's own. An agent that `extends`
  another is also governed by the parent's policy. A policy nearer the agent
  can therefore take a call away and can never add one. No file is compared
  with another to check this. It holds because each policy is asked.
* **One policy covers all of an agent's plugins.** The policies are loaded
  once for a caller, with every tool mounted for it and the plugin each tool
  comes from. A rule can say that a write in one plugin needs a read in
  another first.
* **A policy is `policy.rbr`, the files named after it and `lib/`.** Files
  such as `policy.tools.json` and everything under `lib/` travel with it.
  Links are refused.
* **A policy changes when you reload.** Policies are part of the project
  revision. A runtime keeps the ones it loaded, and `ansi runtime reload`
  puts an edit in force. A session you start yourself with `ansi run` reads
  the workspace's `agents/policy.rbr` when it starts.
* **Agents cannot change their policy.** `agents/` is read-only inside the
  sandbox, and `mounts:` does not give another agent's policy. If you take
  `agents/` out of `[sandbox] read_only`, an agent can edit the file that
  the next reload reads.

ansi does not read the policy. A runtime built with a policy guard loads and
enforces it. A runtime without a guard, which includes the released binaries,
mounts no plugin tools for a caller that a policy governs and gives the
reason in the session's `/tools/help`. Tools never run unguarded.

With a guard:

* The guard loads a caller's policies each time the caller's tools are
  mounted, together with those tools and their schemas. Policies that do not
  load leave the caller without plugin tools.
* The guard decides each call after grants, schema checks and the
  [`before-call` hook](plugins.md#mcp-call-hooks). It sees the plugin, the
  tool, the arguments, the same caller fields as a server does, and the
  database that journals the caller's session. A call it stops never reaches
  the server. The agent receives the policy's message with one of three
  codes: `policy_denied`, `approval_required` when a person must approve
  first, or `policy_unavailable` when the policy could not decide.
* The guard is told how every call it permitted ended: the result, a tool
  error, or nothing known when the transport failed or the call was
  cancelled. An `after-call` hook can withhold a result from the agent, but
  not from the guard.
* The journal names each decision. The call's `ansi.action.finished` event
  carries `policy`, with the decision (`permitted` or one of the three codes)
  and the record the guard chose to publish, such as each policy's digest and
  the rule that spoke. The agent does not see the record.

The interface is `CallGuard` and `CallPolicy` in
[`ansi-host`](../crates/host/src/namespace/services/mcp/guard.rs).

### Building a runtime with a guard

ansi depends on no policy engine, so its own build needs nothing beyond this
repository. To enforce policies, build the runtime from a crate of your own
that links the engine. Name the binary `ansi-runtime`.

```toml
[dependencies]
ansi = { git = "https://github.com/rlouf/ansi", rev = "..." }

[[bin]]
name = "ansi-runtime"
path = "src/main.rs"
```

```rust
fn main() -> std::process::ExitCode {
    let guard = std::sync::Arc::new(my_engine::Guard::new());
    // The first guard named for a process stays. Stop if it is not this one.
    if let Err(error) = ansi::host::configure_call_guard(guard) {
        eprintln!("error: {error}");
        return std::process::ExitCode::FAILURE;
    }
    ansi::runtime_main()
}
```

Install the binary beside `ansi`, in place of the released `ansi-runtime`.
The `ansi` command starts its sibling for every command that needs the
workspace, so sessions, scheduled agents and `ansi runtime serve` all run
with the guard. The engine is compiled with the features ansi sets on
`serde_json`: `arbitrary_precision` and `preserve_order`. See the
[allow-list example](../crates/ansi/examples/guarded_runtime.rs) for a
complete binary.

## Scheduled & event-driven automation (`ansi runtime serve`)

Everything above works interactively, and scales straight into unattended background automation using the same runtime.

### Start the workspace runtime

```sh
ansi runtime serve
```

`ansi runtime serve` runs in the foreground for your workspace, firing cron `schedules:` and routing events to `subscribes:` agents. Stop it cleanly with `Ctrl-C` or `ansi runtime stop` from another terminal.

- **Interactive turns always get priority.** Even while `ansi runtime serve` is running scheduled or event-driven agents, running `ansi` in another terminal attaches to the same runtime on a dedicated interactive lane so you never wait behind background jobs.
- **Check or update runtime status anytime:** `ansi runtime status`, `ansi runtime reload`, `ansi runtime queue`, `ansi runtime restart`, `ansi runtime stop`.

### Event-driven agent choreography

Agents can coordinate cleanly through events instead of brittle glue scripts:

1. An agent subscribes to an event (or wildcard) in frontmatter:
   ```yaml
   subscribes:
     - event: pr.opened
       where:
         draft: false
   publishes:
     - pr.reviewed
   ```
2. Inside the VM, the agent inspects the triggering event at `/events/trigger.json` and stages downstream events with `/events/publish` (committed atomically when the turn completes).
3. An agent that needs something that has not happened yet ends its turn on a wait. `/events/wait` resumes the session when a matching event arrives or the deadline passes. `--where` takes the same payload filter as a subscription, so nested fields work:
   ```sh
   /events/wait --type linear.Comment \
     --where '{"data.issueId": "REM-78", "actor.type": {"not": "Bot"}}' \
     --deadline 2026-12-10T09:00:00Z
   ```
   `--fields` remains for exact equality on top-level payload keys. A wait listens from the moment its turn started, so a reply that arrives while the agent is still working resumes the session as soon as the turn ends; if several replies arrived, the next turn receives all of them.
   A session can wait on several things at once. `--any` resumes it on whichever comes first, and `--all` once every one has happened; either way one deadline covers the whole wait:
   ```sh
   /events/wait --any '[
     {"type": "linear.Comment", "where": {"data.issueId": "REM-78"}},
     {"type": "training.finished", "where": {"job": "run-7"}}
   ]' --deadline 2026-12-10T09:00:00Z
   ```
   The next turn receives the events under `messages`, each with the arms it satisfied. When an `--all` wait reaches its deadline first, the turn receives what did arrive and, under `unsatisfied`, the arms that got nothing. A turn stages one wait.

   An arm can also be a child session, so a manager does not have to hold its turn open while its reports work:
   ```sh
   /sessions/spawn --name trainer --objective "..."
   /sessions/spawn --name evaluator --objective "..."
   /events/wait --all '[{"children": "all"}]' --deadline 2026-12-09T18:00:00Z
   ```
   `{"children": "all"}` stands for every child that is still working or finished during this turn; `{"child": "<name>"}` names one. The next turn receives each child's result as a message. Reading `/sessions/<name>/turns/N/answer` still works and suits a child that answers within seconds.

   A child can park in the same way, on an event or on children of its own. Its parent is resumed when the child's session comes to rest, not when the child's first turn ends, and `/sessions/<name>/result` reads the answer the child finally gave. A child still cannot publish events; it returns its result to its parent. A child that blocks on a child of its own instead of parking can leave that child nothing to run with: the read then fails at once with `Resource deadlock avoided`, and parking is the way out.

   A wait hears one kind of thing until it is satisfied. To keep hearing something across turns, whether or not the session is waiting, add a standing watch. What it catches is the session's mail:
   ```sh
   /mailbox/watch --type linear.Comment --where '{"data.issueId": "REM-78"}'
   cat /mailbox/pending          # id, type, source, age; reading consumes nothing
   cat /mailbox/<id>             # one message
   /mailbox/ack --id <id>        # or --through <id> for it and every earlier one
   /events/wait --mail           # park until there is mail
   ```
   A reply that arrives while the session is parked on something else, or working, is kept and shows up in `/mailbox/pending`; the `[meter]` footer ends with `mail N` so the agent need not poll. `{"mail": true}` is also an arm of `--any` and `--all`, and the messages a wait hands over leave the mailbox. A watch lasts until `/mailbox/unwatch --id <handle>`. `ansi ls` shows a parked session with what it waits on, and `ansi show <session>` lists its pending mail. The [manager-and-reports example](../examples/manager-and-reports/) puts this together.
4. Inspect and test your event graph from the CLI:

```sh
ansi agents graph                       # View agent ↔ event wiring (--dot for Graphviz)
ansi events emit pr.opened --payload '{"number": 42, "draft": false}'
ansi events tail -f                     # Stream live events as they commit
ansi events trace <EVENT_ID>            # Show the full causal tree of an event
ansi events requeue <QUEUE_ITEM_ID>     # Retry a failed or dead-lettered item
```

### Optional HTTP & webhook ingress (`[http]`)

To accept webhooks or external HTTP events (or stream events over SSE) while `ansi runtime serve` is running, enable the optional `[http]` listener in `ansi.toml`:

```toml
[http]
bind = "127.0.0.1:8787"
token_env = "ANSI_HTTP_TOKEN"
```

This exposes `POST /events/<type>`, `GET /events/stream`, and verified plugin webhooks at `POST /hooks/<plugin>` — routed directly into the runtime journal without opening the VM to the internet.

---

**Next:** Keep every command handy with the [CLI Quick Reference](cli-reference.md).
