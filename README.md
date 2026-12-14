<h1>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/logo/ansi-wordmark-white.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/logo/ansi-wordmark-black.svg">
    <img alt="ansi" src="docs/logo/ansi-wordmark-black.svg" width="230">
  </picture>
</h1>

**A place for agents to live.**

[Documentation](https://rlouf.github.io/ansi/) · [The ansi Book](https://rlouf.github.io/ansi/book/) · [Task guides](https://rlouf.github.io/ansi/guides/) · [Searchable reference](https://rlouf.github.io/ansi/reference/)

ansi is an open-source agent runtime. It provides the environment in which
agents execute: an isolated Linux
workspace, authenticated access to external services, durable sessions,
scheduling, and communication between agents. Applications connect to the
runtime instead of implementing this infrastructure themselves.

An agent can run in the background, survive its client disconnecting, and be
resumed, inspected, steered, or forked from another client. Run ansi on your
laptop or on a server and interact with it through the terminal, an editor,
the Python SDK, or its native protocol.

ansi includes a terminal coding agent, but the runtime is not tied to coding,
a particular model, or a particular harness. You can run Claude Code and
Codex inside it too, with host-managed credentials and access to granted tools.

Inspired by Plan 9, ansi exposes its resources and capabilities through a
versioned 9P filesystem. Tools are executable commands, session state is
readable as files, and events are streams. The CLI, SDK, editor integration
and HTTP bridge are clients or adapters to the same runtime, not independent
agent implementations.

## See it work

### As an application backend

Run a configured workspace's agents on a server:

```sh
ansi runtime serve --listen 127.0.0.1:5640
```

In your application's Python 3.10+ environment, install the
[Python client](https://pypi.org/project/ansi-runtime/) with
`python -m pip install ansi-runtime`. Import it as `ansi`.

```python
import asyncio
from ansi import Runtime

async def main():
    async with Runtime.connect("tcp://127.0.0.1:5640") as runtime:
        session = await runtime.spawn(agent="researcher")
        print(await session.run("Summarize this week's customer feedback."))

asyncio.run(main())
```

Here, `researcher` is a declared agent in the server's workspace. The
application does not need its own model API keys, plugin credentials,
sandbox or agent loop. The same SDK works locally over a Unix socket.
See the [Python SDK](sdk/python/README.md) for background execution,
reconnection and streaming. The experimental TCP listener is unauthenticated;
use loopback with an SSH tunnel, not a public endpoint.

### As an interactive coding agent

```console
$ cd my-project
$ cargo test 2>&1 | ansi 'Fix the failing parser tests'
Fixed escaped delimiters and added a regression test.

$ ansi --continue 'Does the fix preserve escaped delimiters?'
Yes. The added regression test exercises them.

$ git diff
```

Work interactively, run in the background, or take over the agent's live shell:

```sh
ansi spawn --name tests 'Fix the failing integration tests'
ansi attach tests                  # watch conversation & progress live
ansi send --steer tests 'Skip snapshot tests for now'
ansi attach --shell tests          # take over the live VM shell
ansi show request --last           # inspect the exact model request
```

Prefer an existing coding harness? Run `ansi run claude` or `ansi run codex`.

### As an automation runtime

Define agents, their skills, capability grants and schedules in versioned
workspace files. The same agent can run interactively, on a schedule,
or in response to a webhook or another agent's event.

```yaml
# agents/reviewer.md
---
name: Reviewer
model: claude
plugins:
  github: [read]
subscribes:
  - pr.opened
---

Review the pull request that triggered this session.
```

Start the workspace runtime with `ansi runtime serve`. See
[Agents and automation](docs/agents-and-automation.md) for event routing and
the optional HTTP webhook bridge.

## What the runtime provides

- **Isolated execution.** Commands run inside a Linux micro-VM, with a persistent shell per session, a mounted workspace and no direct internet access. Host credentials stay outside the VM.
- **Durable, addressable sessions.** Turns, commands, outputs and model requests are journaled. Disconnect, reconnect, inspect history, or fork a conversation without tying the agent's lifecycle to its client.
- **Authenticated capabilities.** Connect HTTP or stdio MCP services once on the host. Granted tools appear as executable commands under `/tools/<plugin>/<tool>`. Agents can discover them on demand and compose them with ordinary Unix utilities.
- **Scheduling and composition.** Agents can spawn child sessions, publish and wait for events, run on schedules, and coordinate through the same namespace. Define reusable agents, skills, hooks and toolchains in git.
- **Model and harness independence.** Use Anthropic, ChatGPT/Codex, OpenAI, Gemini, OpenRouter, Ollama, LM Studio or vLLM; use the built-in harness or run Claude Code and Codex inside the runtime.
- **One interface, many clients.** Use the CLI, ACP-compatible editors, Python SDK or 9P directly; integrate external systems through the HTTP bridge. No separate execution semantics for each interface.

For the high-level mental model, see **[How ansi Works](docs/how-ansi-thinks.md)**.
For the protocol and design invariants, see **[ARCHITECTURE.md](ARCHITECTURE.md)** and **[spec/](spec/README.md)**.

## Quick start

### 1. Install

On **macOS with Apple Silicon**, install ansi from the [Homebrew tap](https://github.com/rlouf/homebrew-tap). Homebrew also installs `vfkit` and shell completions.

```sh
brew install rlouf/tap/ansi
```

On **Linux** (`x86_64` or `aarch64`), set up [QEMU and KVM](crates/shell/LINUX.md), then run the release installer.

```sh
curl -fsSL https://raw.githubusercontent.com/rlouf/ansi/main/install.sh | sh
```

The installer also works on Apple Silicon Macs. Check the installed version with `ansi --version`. Both methods use prebuilt binaries. To build from a checkout, run `./install.sh --source` with Rust 1.91+.

#### Windows via WSL2 (experimental)

Download `ansi-<version>-windows-wsl2.zip` from [Releases](https://github.com/rlouf/ansi/releases)
and extract the entire archive. It installs the matching Linux release inside
WSL2 and adds an `ansi.cmd` launcher to your Windows user PATH.

1. Run `wsl --list --verbose` in PowerShell. Use a version 2 distribution with
   a regular default user. For a fresh install, run `wsl --install -d Ubuntu`
   and complete Ubuntu's first-run setup.
2. In Ubuntu on x86-64, run `sudo apt update && sudo apt install curl qemu-system-x86`.
   On ARM64 the package is `qemu-system-arm`. Both require KVM inside WSL2.
3. In PowerShell, from the extracted directory, run:

   ```powershell
   .\install.ps1 -Distribution Ubuntu -CheckOnly
   .\install.ps1 -Distribution Ubuntu
   ansi --version
   ```

Omit `-Distribution Ubuntu` to use your default distribution. Both commands
test nested virtualization by having QEMU create a paused VM with KVM before
any download. If PowerShell blocks the downloaded script, review the extracted
files and run `Unblock-File .\install.ps1` if you trust the release.

If `/dev/kvm` is missing, check firmware virtualization, run `wsl --update`,
and check that `nestedVirtualization=true` under `[wsl2]` in
`%UserProfile%\.wslconfig`. Save work in all distributions before running
`wsl --shutdown` to apply changes. If the device belongs to group `kvm` and
access is denied, run `sudo usermod -aG kvm "$USER"` in Ubuntu and restart
WSL. Some Windows hosts cannot expose nested virtualization. If the probe
still fails, the local runtime cannot run there.

Run `ansi` from your project directory in PowerShell or Command Prompt.
Configuration, credentials and tools live in the selected Linux distribution.
Use Linux paths for file arguments. To upgrade, extract the new ZIP and
rerun its installer.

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

**Using Codex or Claude Code?** The [ansi skill](skills/README.md) helps you
set up a project from scratch, build a plugin or run a background review.
Install it from your project directory, or add `-g` to use it across projects.

```sh
npx skills add rlouf/ansi --skill ansi
```

**Coming from Claude Code, Codex CLI, or Cursor?** Read **[Coming from Other Harnesses](docs/coming-from-other-harnesses.md)** to see how concepts map over and how to use your existing harness inside ansi.

## Documentation

Follow a release bug from the terminal to an automated code review in
[The ansi Book](docs/book.md), or [search the reference](https://rlouf.github.io/ansi/reference/)
for a command, configuration field or filesystem path.

| Guide | What you'll learn |
|---|---|
| **[Remote runtime & Python SDK](docs/remote-runtime.md)** | Connect applications to a local or remote runtime; run, observe and resume sessions from Python |
| **[Quickstart Tour](docs/quickstart.md)** | Guided 10-minute walkthrough from install to interactive chat, pipes, background work, shell handoff, and replay |
| **[How ansi Works](docs/how-ansi-thinks.md)** | High-level overview of VM isolation, durable sessions, Bash + `/tools`, context management, and why each benefits you |
| **[How does ansi differ from other tools?](docs/compare.md)** | See what the runtime adds to Claude Code, Codex CLI and agent SDKs |
| **[Coming from Other Harnesses](docs/coming-from-other-harnesses.md)** | Concept mapping from Claude Code, Codex CLI, and Cursor — plus running `ansi run claude` / `ansi run codex` inside the VM |
| **[Everyday Workflows](docs/sessions-and-workflows.md)** | REPL slash commands, Unix pipes, background sessions, steering, shell attach, history replay, and editor clients (`ansi acp`) |
| **[Models & Workspace Environment](docs/models-and-environment.md)** | Model profiles (`ansi init`, `ansi models`), OCI VM images, packages, and compute tuning (`ansi.toml`) |
| **[Plugins & External Tools (MCP)](docs/plugins.md)** | Zero-YAML setup for HTTP & stdio MCP servers, local plugin manifests, host-side credentials, and per-agent permissions |
| **[Custom Agents, Skills & Automation](docs/agents-and-automation.md)** | Authoring `agents/*.md`, `skills/*/SKILL.md`, hooks, cron schedules, event routing, and `ansi runtime serve` |
| **[Worked Examples](examples/README.md)** | Copy-ready starter workspaces for Rust projects with hooks, event-driven PR triage + webhooks, and Plan 9 agent mounts |
| **[CLI Quick Reference](docs/cli-reference.md)** | Compact cheat sheet of all commands, REPL shortcuts, and environment variables |

### Under the hood

Want to dive into the implementation, protocol contracts, or internals?

- **[ARCHITECTURE.md](ARCHITECTURE.md)** — How a prompt flows through every crate, socket, actor, and VM boundary.
- **[spec/](spec/README.md)** — Formal specifications and conformance vectors (`journal-v0`, `substrate-v0`, `ansi-namespace-v1`).
- **[VM Backend Notes](crates/host/src/namespace/shell_backend/README.md)** & **[Frontend Ownership Design](crates/host/src/namespace/shell_backend/FRONTENDS.md)**.

## Development

Start with the [contributor map and local test](docs/development/README.md).

`cargo build --locked` builds the CLI, the standalone ACP server, and the
runtime together. Keep the default `ansi-runtime` beside the frontends for
local sessions, workspace commands, VM setup and offline administration.
For a provisioned runtime, use [remote mode](docs/remote-runtime.md#cli-and-acp)
with only the client binary. TCP has no authentication or TLS.
The installed CLI also provides the plugin invocation shim. Editors can
launch `ansi-acp` directly or use `ansi acp`.

Build each frontend independently with the following commands.

```sh
cargo build --locked -p ansi-cli --bin ansi
cargo build --locked -p ansi-acp --bin ansi-acp
```

For a headless server without the local CLI command handlers, use `cargo build --locked -p ansi --no-default-features --bin ansi-runtime`.
Run the integration suite from the workspace so Cargo builds all companions.
Set `ANSI_TEST_PYTHON_SDK=1` to include the live Python transport comparison.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
```

## License

Apache-2.0
