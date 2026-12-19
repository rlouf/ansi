# ansi Documentation

Read [The ansi Book](book.md) from start to finish, or visit the
[documentation site](https://rlouf.github.io/ansi/) to
[search the reference](https://rlouf.github.io/ansi/reference/).

## Start here

- **[How does ansi differ from other tools?](compare.md)** — See what the runtime adds to Claude Code, Codex CLI and agent SDKs.
- **[Quickstart Tour](quickstart.md)** — Go from install to your first interactive session, Unix pipeline, background task, and live shell handoff in 10 minutes.
- **[How ansi Works](how-ansi-thinks.md)** — A high-level overview of the core ideas (VM isolation, durable sessions, one tool, files as interfaces) and how each one benefits you.
- **[Coming from Other Harnesses](coming-from-other-harnesses.md)** — Moving from Claude Code, Codex CLI, Cursor, or another agent? See how concepts map over — or run Claude Code and Codex *inside* ansi's sandbox right away.

## Task guides

- [Run an agent in the background](guides/background-sessions.md)
- [Run Codex CLI in a Linux microVM](guides/sandbox-codex.md)
- [Grant read-only access to MCP tools](guides/read-only-mcp.md)
- [Recover a specific turn from Python](guides/python-reconnect.md)
- [Call an agent from a Python backend](guides/python-backend.md)
- [Run an agent on a schedule](guides/schedule-an-agent.md)
- [Coordinate agents with a local event](guides/coordinate-agents.md)
- [Change a runtime that has live sessions](guides/change-a-live-runtime.md)

## Reference

- **[Python SDK](../sdk/python/README.md)** — Submit work from an application and reconnect to a particular turn.
- **[Remote runtime](remote-runtime.md)** — Connect a CLI or editor to a provisioned workspace.
- **[Everyday Workflows](sessions-and-workflows.md)** — Interactive REPL, Unix pipelines, background sessions, live steering, shell handoff, session inspection, and editor integration (Zed, Toad, JetBrains, Neovim).
- **[Models & Workspace Environment](models-and-environment.md)** — Connecting model providers (`ansi init`), managing profiles, and customizing the project VM (`ansi.toml`).
- **[Plugins & External Tools (MCP)](plugins.md)** — Connecting HTTP and local stdio MCP servers with host-side credentials and per-agent permissions.
- **[Custom Agents, Skills & Automation](agents-and-automation.md)** — Creating project agents (`agents/*.md`), reusable skills (`skills/`), hooks, schedules, and event-driven workflows (`ansi runtime serve`).
- **[CLI Quick Reference](cli-reference.md)** — Commands, REPL slash commands, keyboard shortcuts, and common environment variables at a glance.

## Going deeper

If you want to understand how ansi is built under the hood or contribute to the codebase:

- **[Architecture](../ARCHITECTURE.md)** — Follows a single prompt through every crate, socket, and thread.
- **[Specifications](../spec/README.md)** — Normative contracts for the journal, content addressing, and session namespace.
- **[Linux VM Setup](../crates/shell/LINUX.md)** — QEMU/KVM prerequisites on Linux.
- **[Documentation site](site/README.md)** — Build, preview and test the GitHub Pages site.
