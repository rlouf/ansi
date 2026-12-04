# ansi

**An agent is a session.**

ansi is a sandboxed terminal coding agent and durable session runtime. Work with an agent interactively or in Unix pipelines, let it run in the background while you keep your terminal, step directly into its Linux shell when you want to take over, and inspect or fork any conversation later.

You can use ansi as your primary coding agent **or** run Claude Code and Codex inside ansi's sandboxed micro-VM (`ansi run claude`, `ansi run codex`) with host-managed credentials and shared tools.

## See it work

```console
$ cd my-project
$ cargo test 2>&1 | ansi 'Fix the failing parser tests'
Fixed escaped delimiters and added a regression test.

$ ansi --continue 'Does the fix preserve escaped delimiters?'
Yes. The added regression test exercises them.

$ git diff
```

Or open an interactive session with `ansi`, or hand off longer work in the background:

```sh
ansi spawn --name tests 'Fix the failing integration tests'
ansi attach tests                  # watch conversation & progress live
ansi send --steer tests 'Skip snapshot tests for now'
ansi attach --shell tests          # step into the agent's live VM shell (Ctrl-] returns control)
ansi show request --last           # inspect the exact prompt sent to the model
```

## Why ansi?

- **Safe without approval prompts.** Every command runs inside a lightweight Linux micro-VM with only your project mounted at `/workspace` and no direct internet access. Your home directory, SSH keys, and API keys stay on the host — so there are no constant "Allow?" popups and no need for YOLO flags.
- **Durable sessions you own.** Every turn, command, output, and model request is recorded locally. Close your terminal and resume tomorrow (`ansi --continue`), fork before trying a risky change (`/fork`), run work in the background (`ansi spawn`), or audit any past step (`ansi show`).
- **One tool: Bash.** The agent works with ordinary Unix commands (`rg`, `git`, `jq`, `cargo`, `pytest`) in a persistent shell rather than a bloated catalog of custom tool schemas. Because it's a real shell, you can take over live with `ansi attach --shell` and hand control right back with `Ctrl-]`.
- **Zero-bloat plugins (MCP).** Connect any HTTP or local stdio MCP server interactively (`ansi plugins add`) with credentials kept on the host. Granted tools appear inside the VM as executable commands under `/tools/<plugin>/<tool>`, so they don't bloat prompts and large outputs can be filtered with `jq` before entering context.
- **Bring your own model, harness, or editor.** Works with Anthropic, ChatGPT/Codex, OpenAI, Google Gemini, OpenRouter, Ollama, LM Studio, and vLLM. Already love Claude Code or Codex? Run `ansi run claude` or `ansi run codex` inside ansi's VM. Prefer an editor UI? Connect Zed, Toad, JetBrains, or Neovim via `ansi acp`.
- **Agents as files that scale to automation.** Define reusable agents (`agents/*.md`), skills (`skills/*/SKILL.md`), hooks, and VM toolchains (`ansi.toml`) right in git. The same agents you run interactively can run on a cron schedule or react to events via `ansi runtime serve`.

For the full high-level mental model, see **[How ansi Works](docs/how-ansi-thinks.md)**.

## Quick start

### 1. Install

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh | sh
```

Release binaries support **Apple Silicon macOS** (uses `vfkit`) and **Linux `x86_64` and `aarch64`** (uses QEMU/KVM; see [Linux VM setup](crates/shell/LINUX.md)). No Rust toolchain is required. To build from a checkout instead (Rust 1.91+), run `./install.sh --source`.

### 2. Connect a model

If you already have `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, or a Codex login (`~/.codex/auth.json`), ansi detects it automatically. Otherwise, run:

```sh
ansi init
```

You can verify everything is ready anytime with `ansi doctor` and `ansi models doctor`.

### 3. Run your first session

```sh
cd your-project
ansi                              # interactive REPL
ansi 'Explain this repository'    # one-shot turn
ansi run claude                   # or run Claude Code inside ansi's sandboxed VM
```

**New to ansi?** Follow the 10-minute **[Quickstart Tour](docs/quickstart.md)**.

**Coming from Claude Code, Codex CLI, or Cursor?** Read **[Coming from Other Harnesses](docs/coming-from-other-harnesses.md)** to see how concepts map over and how to use your existing harness inside ansi.

## Documentation

| Guide | What you'll learn |
|---|---|
| **[Quickstart Tour](docs/quickstart.md)** | Guided 10-minute walkthrough from install to interactive chat, pipes, background work, shell handoff, and replay |
| **[How ansi Works](docs/how-ansi-thinks.md)** | High-level overview of VM isolation, durable sessions, Bash + `/tools`, context management, and why each benefits you |
| **[Coming from Other Harnesses](docs/coming-from-other-harnesses.md)** | Concept mapping from Claude Code, Codex CLI, and Cursor — plus running `ansi run claude` / `ansi run codex` inside the VM |
| **[Everyday Workflows](docs/sessions-and-workflows.md)** | REPL slash commands, Unix pipes, background sessions, steering, shell attach, history replay, and editor clients (`ansi acp`) |
| **[Models & Workspace Environment](docs/models-and-environment.md)** | Model profiles (`ansi init`, `ansi models`), OCI VM images, packages, and compute tuning (`ansi.toml`) |
| **[Plugins & External Tools (MCP)](docs/plugins.md)** | Zero-YAML setup for HTTP & stdio MCP servers, bundled plugins, host-side credentials, and per-agent permissions |
| **[Custom Agents, Skills & Automation](docs/agents-and-automation.md)** | Authoring `agents/*.md`, `skills/*/SKILL.md`, hooks, cron schedules, event routing, and `ansi runtime serve` |
| **[Worked Examples](examples/README.md)** | Copy-ready starter workspaces for Rust projects with hooks, event-driven PR triage + webhooks, and Plan 9 agent mounts |
| **[CLI Quick Reference](docs/cli-reference.md)** | Compact cheat sheet of all commands, REPL shortcuts, and environment variables |

### Under the hood

Want to dive into the implementation, protocol contracts, or internals?

- **[ARCHITECTURE.md](ARCHITECTURE.md)** — How a prompt flows through every crate, socket, actor, and VM boundary.
- **[spec/](spec/README.md)** — Formal specifications and conformance vectors (`journal-v0`, `substrate-v0`, `ansi-namespace-v1`).
- **[VM Backend Notes](crates/host/src/namespace/shell_backend/README.md)** & **[Frontend Ownership Design](crates/host/src/namespace/shell_backend/FRONTENDS.md)**.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
```

## License

Apache-2.0
