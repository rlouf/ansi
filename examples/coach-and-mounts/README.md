# Plan 9 Agent Mounts & Scheduled Coaching

Demonstrates ansi's declarative Plan 9 mounts (`/agents/<slug>/`), directory-backed
`bin/` helpers, private skills, and cron `schedules:`:

- **`agents/implementer/`** is the day-to-day coding agent, with:
  - `bin/test-summary` mounted read-only on `PATH` at `/agent/bin/test-summary`.
  - `skills/triage-failure/SKILL.md` visible only to `implementer`.
- **`agents/coach.md`** runs on a weekly cron schedule (`0 18 * * 5`, Fridays at
  18:00 UTC) and mounts `implementer` through `mounts:`:
  - `/agents/implementer/sessions: ro` — inspect past transcripts from the journal.
  - `/agents/implementer/AGENT.md: rw` — refine prompt instructions (ansi enforces
    a no-privilege-escalation check so `coach` cannot grant `implementer` new
    plugins or mounts).
  - `/agents/implementer/bin: rw`, `hooks: rw`, `skills: rw` — add or tighten
    helper scripts, hooks, and private skills based on recurring mistakes.

## Usage

Follow [How do I run an agent on a schedule?](../../docs/guides/schedule-an-agent.md)
to set a timezone, inspect the scheduled answer and disable the job.

```sh
cd examples/coach-and-mounts

# Validate both agents and their mount declarations:
ansi doctor
ansi agents

# Run the coach on demand after a few implementer sessions:
ansi --agent coach 'Review recent sessions in /agents/implementer/sessions and tighten instructions where needed'

# Or run the weekly schedule via:
ansi runtime serve
```
