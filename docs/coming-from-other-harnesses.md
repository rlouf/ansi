# Coming from Other Harnesses

If you already use **Claude Code**, **Codex CLI**, **Cursor**, **Aider**, **OpenCode**, or another coding agent, this guide shows how your existing habits map to **ansi** — and why you don't even have to give up your current harness to get ansi's benefits.

## You don't have to switch overnight

ansi is both a standalone coding agent **and** a sandboxed runtime that can host other CLI harnesses inside its Linux micro-VM.

### Run Claude Code or Codex *inside* ansi

```sh
ansi run claude
ansi run codex
```

You can also pass flags straight through to the underlying harness:

```sh
ansi run claude -- --model claude-sonnet-4-6
```

**What you gain immediately — without changing how you prompt:**
- **Real VM isolation with zero permission prompts.** Both harnesses launch safely without nagging you to approve every command, because they run inside the Linux micro-VM with only `/workspace` mounted and zero general internet access.
- **API keys stay on your host.** ansi proxies model API requests from the host; your `ANTHROPIC_API_KEY` or OpenAI/Codex credentials never enter the VM.
- **Unified `/tools` and `/skills`.** Any MCP plugin you install with `ansi plugins add` and any skill under `skills/` or `~/.ansi/skills/` is automatically available inside the VM to Claude Code, Codex, and ansi's native agent alike.
- **Reproducible project VMs.** Define your team's OCI image, packages, and runners once in `ansi.toml` (`ansi init --project`) so every teammate and every harness runs in the same environment.

You can even pin an authored project agent in `agents/*.md` to use `runner: claude` or `runner: codex` so scheduled or event-driven jobs run on that harness too. See [Custom Agents, Skills & Automation](agents-and-automation.md).

### Keep your editor (Zed, Toad, JetBrains, Neovim)

If you prefer an editor UI over a terminal REPL, `ansi acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) (ACP v1). Sessions started from your editor share the same durable runtime and VM as the CLI, so you can list them with `ansi ls` or jump into their VM shell with `ansi attach --shell SESSION`. See [Editor and TUI clients (ACP)](sessions-and-workflows.md#editor-and-tui-clients-acp).

## How concepts map over

| What you know from other harnesses | In ansi | Why it's designed this way |
|---|---|---|
| Approval prompts / `--dangerously-skip-permissions` / `--full-auto` | **VM sandbox boundary** (automatic, no flag) | Safety comes from where commands run (no home dir, no SSH keys, no general internet), not from clicking "Allow" 40 times. |
| `CLAUDE.md` / `.cursorrules` / `AGENTS.md` | **`/workspace/AGENTS.md`**, project `agents/*.md`, or global **`~/.ansi/agents/default.md`** | Agents check `/workspace/AGENTS.md` when present. For deeper customization, `ansi new agent default --global` replaces the default interactive agent (bypass anytime with `ansi --raw`). |
| Built-in `Read`, `Edit`, `Write`, `Grep`, `Glob`, `Bash` tools | **One tool: persistent Bash** | Fewer tool schemas in every prompt, standard Unix commands you can read and reproduce, and shared shell state you can attach to directly. |
| MCP JSON config files (`mcp.json`, `.mcp.json`) | **`ansi plugins add <url>`** or **`ansi plugins add <name> -- <cmd>`** | Interactive zero-YAML setup. Tools mount as executables under `/tools/<plugin>/<tool>` instead of stuffing schemas into every prompt, and OAuth/API tokens stay on the host. |
| Skills (`SKILL.md`) | **`skills/<name>/SKILL.md`** and **`~/.ansi/skills/`** | Scaffolded with `ansi new skill <name>` (with optional `--bin` scripts). Mounted read-only at `/skills/`. |
| Hooks (`PreToolUse`, `PostToolUse`, `Stop`) | **Agent `hooks/` scripts**: `pre-command`, `post-command`, `pre-finish` | Plain executable scripts inside a directory-backed agent (`ansi new agent <slug> --dir`), committed right next to `AGENT.md`. |
| Slash commands (`/compact`, `/model`, `/cost`, `/diff`) | **`/show`, `/compact`, `/model`, `/cost`, `/diff`, `/fork`, `/skills`, `/help`, `/quit`** (plus `@file` completion and `Ctrl-T` live peek) | Familiar REPL commands, in-REPL turn inspection, workspace `@file` completion, and `/fork TURN` to branch any conversation cleanly. |
| Resume / continue last chat (`--continue`, `--resume`) | **`ansi --continue`**, **`ansi --resume [NAME_OR_ID]`** | Works across terminals and restarts; omitting the name opens an interactive session picker. Sessions can also be named (`--name`, `ansi rename`). |
| Subagents / background tasks | **`ansi spawn`** (from your terminal) and **`/sessions/spawn`** (from inside an agent) | Background tasks are first-class durable sessions — watch them live (`ansi attach`), steer them (`ansi send --steer`), or inspect them afterward (`ansi show`). |
| Scheduled / CI / webhook agents | **`agents/*.md`** with `schedules:` / `subscribes:` + **`ansi runtime serve`** | The exact same Markdown agent you run interactively can run on a cron schedule or react to events. |
| Checking what went wrong | **`ansi show --last`**, **`ansi show output --last`**, **`ansi show request --last`** | Full replay of every turn, captured command output, and the exact model request — no digging through opaque log folders. |

## What will feel different (and what to expect)

A few small mental-model shifts make your first hour with ansi much smoother:

### 1. `ansi` vs `ansi 'prompt'`
- Running **`ansi`** with no prompt opens the interactive REPL (like running `claude` or `codex`).
- Running **`ansi 'Fix the failing tests'`** runs a single one-shot turn and exits back to your shell — with the final answer on **stdout** and live progress on **stderr**. That makes it effortless to combine with Unix pipes (`git diff | ansi 'Review this' > review.md`).
- To follow up after a one-shot turn, run `ansi --continue 'Now add a test'` (or bare `ansi --continue` to drop into the REPL on that same session).

### 2. First run prepares the micro-VM once
The very first time you run a session, ansi downloads a ~15 MB Linux micro-VM boot bundle and builds a cached development rootfs (with `git`, `ripgrep`, `fd-find`, `jq`, `python3`, `build-essential`, etc.). That one-time setup takes a short moment; after that, sessions reuse the cached VM.

If your project needs Rust, Node.js, Go, Python 3.12, or custom system packages inside the VM, run:

```sh
ansi init --project
```

It detects your project stack and writes a commit-safe `ansi.toml` so the VM includes the right toolchain.

### 3. No general internet inside the VM
Because the VM has no direct network interface, commands like `curl https://...` or `npm install` from the internet won't reach external hosts during a live session. That's intentional — it prevents accidental data exfiltration and keeps sessions reproducible.

- **Need packages or toolchains?** Bake them into the VM image once via `[vm]` in `ansi.toml` (`image`, `packages`, `setup`).
- **Need web search or external APIs (Linear, Gmail, Drive, GitHub, Jira, Postgres)?** Connect them as [Plugins](plugins.md). Credentials stay on your host, and the agent invokes only the tools you allow under `/tools/<plugin>/<tool>`. (Codex profiles also expose `/tools/web/search` automatically.)

### 4. You can grab the wheel anytime
In most harnesses, if the agent gets stuck on an environment quirk or you want to inspect its shell state, you're stuck opening a separate terminal that doesn't share its state. In ansi, `ansi attach --shell SESSION` puts you directly inside the agent's live VM Bash shell, and `Ctrl-]` hands it right back.

### 5. Multi-provider from day one
ansi isn't tied to one model vendor. Configure as many profiles as you want with `ansi init` (ChatGPT/Codex OAuth, Anthropic, OpenAI, Google Gemini, OpenRouter, Ollama, LM Studio, vLLM) and switch freely with `--model PROFILE` on the CLI or `/model PROFILE` inside the REPL.

---

**Next:** Explore daily workflows in [Everyday Workflows](sessions-and-workflows.md), or configure your models and VM in [Models & Workspace Environment](models-and-environment.md).
