# Coming from Other Harnesses

You can keep using **Claude Code** or **Codex CLI** inside ansi’s Linux VM.
For a comparison of runtimes, coding harnesses and SDKs, see
[How does ansi differ from other tools?](compare.md).

## You don't have to switch overnight

### Run Claude Code or Codex *inside* ansi

```sh
ansi run claude
ansi run codex
```

You can also pass flags straight through to the underlying harness:

```sh
ansi run claude -- --model claude-sonnet-4-6
```

With `ansi run`, the VM provides the execution boundary. ansi starts the
CLI with its usual approval prompts disabled. The host proxies model
requests. Inside the VM the harness sees the mounted project, tools and
skills. Edits under `/workspace` affect your checkout, so keep credentials
out of the project directory.

To include both CLIs in your [project image](models-and-environment.md#example-ansitoml),
set `runners = ["codex", "claude"]` under `[vm]` in `ansi.toml`.
To choose the harness for [a declared agent](agents-and-automation.md#useful-agent-frontmatter-options),
set `runner: codex` or `runner: claude` in its Markdown frontmatter.
Your [Python client](../sdk/python/README.md#run-an-agent) can then call that agent by name.

### Keep your editor (Zed, Toad, JetBrains, Neovim)

If you prefer an editor UI over a terminal REPL, `ansi acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) (ACP v1). Sessions started from your editor share the same durable runtime and VM as the CLI, so you can list them with `ansi ls` or jump into their VM shell with `ansi attach --shell SESSION`. See [Editor and TUI clients (ACP)](sessions-and-workflows.md#editor-and-tui-clients-acp).

## How concepts map over

| What you know from other harnesses | In ansi | Why it's designed this way |
|---|---|---|
| Shell permissions and approval prompts | **Linux VM** and [workspace write rules](models-and-environment.md#what-a-session-cannot-write-sandbox) | The shell can edit the mounted project except for paths configured as read-only. |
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
