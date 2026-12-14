# Examples

Self-contained starter workspaces you can copy into a repository or run directly
with `ansi`. Every `ansi.toml`, agent manifest, skill, and plugin manifest in
this directory is validated in CI against ansi's own parsers.

| Example | What it demonstrates |
|---|---|
| **[rust-project](rust-project/)** | Project VM toolchain (`ansi.toml`), directory-backed agent (`agents/coder/AGENT.md`), `pre-command` and `pre-finish` hooks, a reusable skill (`skills/safe-refactor/SKILL.md`), and hosting external runners (`claude`, `codex`) |
| **[pr-triage-automation](pr-triage-automation/)** | Event-driven multi-agent choreography (`subscribes:` + `where:` filters), schema-validated structured `output:` auto-publishing, named `locks:`, optional `[http]` ingress, and a declarative HMAC-SHA256 webhook plugin |
| **[coach-and-mounts](coach-and-mounts/)** | Plan 9 declarative agent mounts (`/agents/<slug>/`), weekly cron `schedules:`, directory-backed `bin/` helpers, and private agent skills |
| **[manager-and-reports](manager-and-reports/)** | A manager that fans out to three child sessions and parks on `/events/wait --all '[{"children": "all"}]'`, a standing watch (`/mailbox/watch`) that keeps what arrives in the meantime, and `jobs:` limits |
| **[python-client](python-client/)** | [Recover a turn in a second process](../docs/guides/python-reconnect.md) or [connect an application backend](../docs/guides/python-backend.md) using the Python SDK. |

## Trying an example

Follow a guide to [schedule the coach](../docs/guides/schedule-an-agent.md)
or [trace a manager and its children](../docs/guides/coordinate-agents.md)
using local events.

Run `ansi doctor` inside any example directory to inspect its configuration,
agents, skills, and hooks without starting a turn:

```sh
cd examples/rust-project
ansi doctor
ansi agents
```

For event-driven workflows, visualize the agent ↔ event wiring with:

```sh
cd examples/pr-triage-automation
ansi agents graph
```
