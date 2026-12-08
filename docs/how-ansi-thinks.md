# How ansi Works

Most AI coding tools start as a chat loop bolted onto your host shell, then layer on permission prompts, tool JSON schemas, MCP configs, and workarounds as they grow.

**ansi** starts from a simpler premise: give every agent a real, isolated Linux environment and a durable session, and expose everything else as ordinary files and commands.

Here is the high-level picture — without getting lost in implementation plumbing — and why each piece makes your day-to-day work better.

```text
  Your Machine (Host)                           Sandboxed Linux Micro-VM
  ───────────────────────────────────           ───────────────────────────────────
  • Your terminal / editor (CLI, ACP)           • Persistent Bash shell per session
  • Model providers & API keys                  • /workspace  ← your project (R/W)
  • MCP plugins & OAuth tokens                  • /cache      ← persistent build cache
  • Durable session journal (SQLite)            • /tools/     ← granted external tools
  • Scheduler & event router                    • /skills/    ← available skills
                                                • /context/   ← agent working memory
        No direct internet in VM                • /sessions/  ← child subagents
        Secrets never cross this boundary ────► • /events/    ← workflow events
```

## 1. Safety comes from isolation, not approval popups

In many coding harnesses, you choose between two bad options: click "Allow" dozens of times per task, or turn on a "YOLO / skip permissions" flag and hope the agent never runs a destructive command or leaks an environment variable.

**How ansi does it:** Every agent command runs inside a lightweight Linux micro-VM (using `vfkit` on Apple Silicon macOS and QEMU/KVM on Linux). Only your project directory is mounted at `/workspace`. Your home directory, SSH keys, browser cookies, and API credentials are never inside the VM, and the VM has **no direct internet access**.

**How this benefits you:**
- **Zero approval fatigue.** The agent runs tests, edits files, and inspects git history without nagging you on every command.
- **No YOLO trade-off.** Even if a prompt injection or a confused model tries `cat ~/.ssh/id_rsa` or `curl evil.example.com`, those secrets and network paths simply aren't there.
- **An agent cannot rewrite its own definition.** `agents/`, `skills/`, `events/`, `plugins/` and `ansi.toml` are read-only inside the sandbox, so an agent cannot grant itself a plugin or point its model at another endpoint. You change them from your own terminal; see [`[sandbox]`](models-and-environment.md#what-a-session-cannot-write-sandbox).
- **Reproducible project toolchains.** You can drop an OCI image (`rust:1-slim`, `python:3.12-slim`, `node:22-slim`, or your team's image) and OS packages into `ansi.toml` so the agent has the exact build environment your project expects — while `/cache` keeps builds fast across runs.

## 2. An agent is a durable session

In many tools, closing a terminal tab ends the agent, losing its state or making it awkward to pick up from another window.

**How ansi does it:** Every conversation is a durable, addressable session managed by a lightweight local runtime. Every prompt, model call, shell command, and output is recorded in order.

**How this benefits you:**
- **Close your laptop and come back tomorrow.** Resume any session by name or ID (`ansi --continue`, `ansi --resume auth-refactor`).
- **Work in the background.** Spawn a session (`ansi spawn`), keep your terminal free, attach from any window to watch (`ansi attach`), or steer it mid-turn (`ansi send --steer`).
- **Branch without fear.** Use `/fork TURN` to split a conversation before a risky change and compare directions cleanly.
- **Complete auditability.** Run `ansi show --last`, `ansi show output --last`, or `ansi show request --last` to see the exact command outputs and the exact prompt sent to the model.
- **Crash recovery without duplicate side effects.** If a turn is interrupted mid-command, the session resumes knowing the command was interrupted rather than blindly re-running it.

## 3. One tool: Bash

Many harnesses register 15–50 separate tools (`read_file`, `write_file`, `edit_file`, `grep`, `glob`, `git_status`, plus dozens of MCP tools), each adding schema overhead to every model request.

**How ansi does it:** The built-in agent has **one action tool: Bash**, running in a persistent shell that remembers its working directory and variables between turns.

**How this benefits you:**
- **The agent works the way you do.** It uses `rg`, `git`, `jq`, `sed`, `pytest`, `cargo` — commands you already understand and can copy-paste yourself.
- **Cleaner, smaller prompts.** No sprawling catalog of overlapping tool schemas competing for attention on every step.
- **Seamless human handoff.** Because the agent lives in a real persistent Bash shell, you can jump straight into it (`ansi attach --shell`), debug interactively, and hand it back (`Ctrl-]`) with all shell state preserved.

## 4. Everything inside the sandbox is a file

Wait — if the VM has no internet and the agent only has Bash, how does it search the web, call Linear or Gmail, delegate to subagents, or manage its own context?

**How ansi does it:** Inspired by Plan 9, the host mounts live capabilities right into the VM's root directory (`/`). Inside the sandbox, the agent sees:

| Path | What it gives the agent |
|---|---|
| `/workspace` | Your project files (read/write — edits show up directly in your repo) |
| `/cache` | Persistent build caches (`CARGO_TARGET_DIR`, `GOCACHE`, `PIP_CACHE_DIR`, etc.) |
| `/tools/<plugin>/<tool>` | Granted external tools (MCP servers, web search) as normal executable commands |
| `/skills/<name>/SKILL.md` | Reusable instructions and checklists the agent can read on demand |
| `/context/` | The agent's own working memory (inspect usage, compact old steps, pin key facts) |
| `/sessions/` | Subagents — spawn child sessions, check progress, and wait for answers |
| `/events/` | Triggering event data and publishing downstream events in automated workflows |
| `/help` | A concise map of the environment the agent can read anytime |

**How this benefits you:**
- **Zero-bloat MCP integrations.** Instead of stuffing 80 MCP JSON schemas into every prompt, the agent simply reads `/tools/<plugin>/help` when it needs a service and runs `/tools/linear/list_issues --team ENG`.
- **Filter huge outputs locally.** Because tools are regular commands, the agent can pipe results through `jq`, `head`, or save them to `/tmp` so a 50 KB API response never floods the context window.
- **Least-privilege security.** Credentials live exclusively on the host. Each custom agent only gets mounted the specific plugins and `read`/`write` permissions you grant it. If you didn't grant `gmail`, `/tools/gmail` doesn't even exist inside its sandbox.

## 5. Smarter context management

Long coding sessions get slower, pricier, and blurrier as old command outputs pile up.

**How ansi does it:** The agent can inspect its own context usage under `/context/` and compact finished steps into concise summaries, pin critical contracts so they aren't trimmed, and page original outputs back in on demand — without ever altering the underlying durable history. You can also trigger compaction yourself anytime in the REPL with `/compact [FOCUS]`.

**How this benefits you:**
- **Long sessions stay fast and focused.** No need to abandon a session and re-explain your codebase just because a big test run filled the window.
- **Nothing is ever truly lost.** Compaction only changes what goes into the next model call; the full history remains intact in the session journal.

## 6. One runtime — interactive, background, or unattended

In many setups, your local interactive coding agent is completely separate from whatever runs automated PR reviews, nightly maintenance, or webhook-triggered workflows.

**How ansi does it:** You can author custom agents as plain Markdown files under `agents/` (with a small YAML header for schedules, event triggers, model profile, and plugin grants). The **same** agent you test interactively with `ansi --agent reviewer 'Check this PR'` can run unattended on a cron schedule or react to events when you run `ansi runtime serve`.

**How this benefits you:**
- **Share agents with your team in git.** Agents (`agents/*.md`), skills (`skills/*/SKILL.md`), and VM presets (`ansi.toml`) are plain text files versioned alongside your code.
- **Interactive work always comes first.** The runtime reserves priority execution lanes for human prompts, so your interactive session never waits behind scheduled background jobs.
- **Bring your preferred harness or editor.** Prefer Claude Code or Codex's UX? Run `ansi run claude` or `ansi run codex` inside ansi's sandboxed VM. Prefer an editor UI? Connect Zed, Toad, JetBrains, or Neovim over `ansi acp`.

---

**Next:** Coming from Claude Code, Codex CLI, or Cursor? Read [Coming from Other Harnesses](coming-from-other-harnesses.md).

**Want to look under the hood?** Read [ARCHITECTURE.md](../ARCHITECTURE.md) for a walkthrough of the crates, runtime actor, 9P filesystem, and journal, or browse [spec/](../spec/README.md) for the formal contracts.
