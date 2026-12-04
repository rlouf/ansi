# Everyday Workflows

ansi adapts to how you like to work — interactive terminal chat, Unix pipelines, background sessions you check in on later, shared VM shells, or an editor UI. Every mode uses the same durable runtime, so sessions created in one place can be resumed, steered, or inspected from any other.

## Interactive REPL

Run `ansi` with no prompt in any workspace:

```sh
ansi
```

Start with a custom name, model profile, or project agent:

```sh
ansi --name parser-fix
ansi --model claude
ansi --agent reviewer
```

Continue your most recent session in this workspace, pick one interactively in a terminal, or select by name, full ID, or short ID prefix:

```sh
ansi --continue
ansi --resume                 # opens an interactive filterable session picker
ansi --resume parser-fix
```

### Slash commands & shortcuts

| Command / Key | What it does |
|---|---|
| `/show [N \| output [N] \| request [N]]` | Inspect a recorded turn, its captured shell output, or its dispatched model request |
| `/diff` | Print the workspace's `git diff` (with unified diff color highlighting) |
| `/cost` | Show token usage for this session |
| `/model [PROFILE]` | Show the active model profile, or switch to another profile |
| `/compact [FOCUS]` | Compact earlier turns into a summary (optionally telling the agent what to preserve) |
| `/fork TURN` | Fork the conversation from a completed turn number to explore an alternate path |
| `/skills` | List available skills (and any diagnostics) |
| `/help` | Display REPL commands and shortcuts |
| `/quit` | Exit the REPL |
| `Tab` | Autocomplete `/commands`, `$skills`, and `@file` workspace paths at the prompt; expand a running command (or toggle reasoning peek while thinking) |
| `Ctrl-T` | Toggle live peek for streaming reasoning and recent command excerpts |
| `Ctrl-O` | Open the current draft in `$VISUAL` or `$EDITOR` |
| `Ctrl-C` | Cancel an active turn (or clear the current input draft) |
| `Ctrl-D` | Exit the REPL |

When the agent spawns child subagents during a turn, the live progress bar automatically summarizes how many children are running, queued, completed, failed, or cancelled.

## One-shot prompts & Unix pipelines

Passing a prompt runs a single turn and exits back to your shell:

```sh
ansi 'Explain how authentication works in this repo'
```

Because **the final answer goes to stdout** and **live progress goes to stderr**, ansi composes naturally with shell redirection and pipelines:

```sh
# Pipe test output as evidence while giving an instruction
cargo test 2>&1 | ansi 'Fix the failing parser tests'

# Pipe a diff and capture only the review markdown
git diff | ansi 'Review this change for regressions' > review.md

# Read the prompt itself from stdin using `-`
cat prompt.txt | ansi -

# Emit structured newline-delimited JSON events for scripts
ansi --jsonl 'Run the test suite and summarize any failures'

# Cap model calls for a bounded task
ansi --max-steps 5 'Check whether the build is green'

# Run in a disposable database that is deleted on exit
ansi --ephemeral 'Quickly summarize this directory'
```

Need a follow-up after a one-shot turn? Pass `--continue`:

```sh
ansi --continue 'Now add a regression test for the bug you fixed'
```

> **Tip:** If your prompt happens to look like a typo of a subcommand (for example `ansi sho`), ansi protects you and asks whether you meant the subcommand. Pass `--` to force a literal prompt: `ansi -- sho`.

### Exit codes

One-shot commands return standard Unix exit codes so scripts and CI jobs can react reliably:

- `0` — Turn completed normally.
- `1` — Runtime error, model transport failure, or exhausted step budget.
- `2` — Invalid CLI usage.
- `130` — Interrupted with `Ctrl-C`.

*(Note: `0` means the turn completed cleanly and produced an answer; the exit status of the agent's last Bash command inside the VM does not fail the turn by itself.)*

## Background sessions & live steering

Use `ansi spawn` when you want an agent working in the background while you keep using your terminal:

```sh
session=$(ansi spawn --name tests 'Fix the failing integration tests')
```

`spawn` prints only the new session ID and returns immediately. It also accepts `--name`, `--agent`, and `--model`.

### Manage running sessions from any terminal

```sh
# Attach to watch progress and chat live (omit the name to pick interactively)
ansi attach
ansi attach tests

# Steer an active turn before its next model step (queues normally if idle)
ansi send --steer tests 'Skip the slow end-to-end test for now'

# Queue a follow-up turn to run once the current one finishes
ansi send tests 'Open a summary of the root cause'

# Wait for the latest turn to finish and print its final answer
ansi wait tests

# Stop an active turn (add --cascade to stop any child subagents too)
ansi cancel tests
ansi cancel --cascade tests
```

Detaching from `ansi attach` (`Ctrl-D` or `/quit`) leaves the session running in the background. Cancelling a turn stops the active work without deleting the session — you can always follow up with `ansi send` or `ansi --resume`.

## Stepping into the agent's VM shell

Each session keeps its own persistent Bash process inside the Linux VM — its working directory, environment variables, and functions stay intact across turns.

To take over that exact shell interactively:

```sh
ansi attach --shell tests
```

How the handoff works:
1. Control transfers to you cleanly as soon as the agent's current command completes.
2. While you hold the shell, agent execution pauses (other sessions keep running normally).
3. You have the same working directory, variables, `/workspace`, and `/tools`.
4. Press **`Ctrl-]`** to return control to the agent at the next prompt boundary.

**Good to know:**
- **`Ctrl-]`** hands control back to the agent; **`Ctrl-C`** interrupts the command you're running.
- Avoid typing `exit` unless you want to terminate that Bash process (the next agent turn will start a fresh Bash at `/`).
- If your terminal disconnects unexpectedly, the agent stays paused until you reattach with `ansi attach --shell SESSION` and press `Ctrl-]` to hand control back.
- A session must have executed at least one Bash command before you can attach to its shell.

## Running Claude Code, Codex, or Bash directly in the VM

You can also launch interactive tools straight inside the sandboxed VM PTY — with `/workspace` mounted read/write, `/tools` and `/skills` ready, and host-proxied API keys:

```sh
ansi run claude
ansi run codex
ansi run bash
```

Pass extra flags to the underlying tool after `--`:

```sh
ansi run claude -- --model claude-sonnet-4-6
```

Press **`Ctrl-]`** to detach. To bake `claude` or `codex` into your project's cached VM image ahead of time, add `runners = ["claude", "codex"]` under `[vm]` in `ansi.toml` (see [Models & Workspace Environment](models-and-environment.md)).

## Inspecting, naming & backing up sessions

Every session in a workspace is stored in a single local database (`~/.ansi/ansi.sqlite`, overridable with `--session-store PATH` or `ANSI_SESSION_STORE`).

```sh
# List sessions in this workspace (most recent first)
ansi ls
ansi ls --all                     # Across all workspaces
ansi ls --children SESSION        # Direct child sessions spawned by SESSION

# Name a session so it's easy to find later
ansi rename SESSION auth-fix

# Replay a session or specific turn
ansi show                         # Full transcript of the most recent session
ansi show auth-fix --turn 2       # One specific turn
ansi show --last                  # Most recent turn

# Inspect what the agent ran and what the model saw
ansi show output --last           # Captured shell output from the last turn
ansi show request --last          # Exact prompt and tools sent to the model
ansi show request auth-fix --turn 2

# Inspect recorded command history
ansi history
```

All inspection commands also accept `--json` for scripting and read the database safely even when no runtime is active.

### Backing up or moving your journal

Export or import the full, integrity-verified journal as JSONL:

```sh
ansi runtime journal export --output backup.jsonl
ansi --session-store ./restored.sqlite runtime journal import backup.jsonl
```

## Editor and TUI clients (ACP)

`ansi acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) (ACP v1 over stdio), so editors and standalone ACP clients can drive ansi sessions directly.

Sessions created through ACP use the exact same durable runtime and VM as the CLI — they show up in `ansi ls`, can be replayed with `ansi show`, and can be shell-attached with `ansi attach --shell SESSION`.

### Zed

Add to your Zed `settings.json`:

```json
{
  "agent_servers": {
    "ansi": {
      "command": "ansi",
      "args": ["acp"]
    }
  }
}
```

### Toad (standalone terminal ACP UI)

```sh
toad acp "ansi acp"
```

You can pass `--agent`, `--model`, `--max-steps`, or `--ephemeral` to `ansi acp` to configure sessions created by your editor.

---

**Next:** Configure model profiles and project VM toolchains in [Models & Workspace Environment](models-and-environment.md).
