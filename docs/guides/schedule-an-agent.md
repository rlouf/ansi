# How do I run an agent on a schedule?

Add a cron expression to the agent’s `schedules` list and run `ansi runtime serve` in its workspace. Each occurrence starts a session you can inspect later.

## Try a weekly job

The [coach starter](../../examples/coach-and-mounts/) looks for recurring problems in another agent’s sessions. It can edit that agent’s instructions and helpers, so work in a copy. Start at the root of an ansi checkout with [a model configured](../models-and-environment.md#connecting-a-model) on the host.

```sh
project=$(mktemp -d)
cp -R examples/coach-and-mounts "$project/weekly"
cd "$project/weekly"
pwd
ansi agents
```

Look for `coach` with `1 schedule` and `implementer`. The starter runs at 18:00 UTC on Fridays. To keep it at six in the evening in Paris through daylight saving changes, edit the existing block in [agents/coach.md](../../examples/coach-and-mounts/agents/coach.md).

```yaml
schedules:
  - cron: "0 18 * * 5"
    timezone: Europe/Paris
```

The five fields are minute, hour, day of month, month and day of week. Omitting `timezone` selects UTC.

## Run it now

In that directory start the scheduler. This enables real model calls.

```sh
ansi runtime serve
```

Open another terminal in the directory printed by `pwd`. Test the agent immediately, even if today is Monday.

```sh
ansi --agent coach 'Summarize recent implementer sessions. Leave all files unchanged.'
ansi ls
```

Expect a summary and a `coach` session. In a fresh workspace there may be no evidence to summarize. The manual run tests the agent. Its weekly schedule stays in place.

To see a clock tick immediately, temporarily change the cron expression to `"* * * * *"` and run `ansi runtime reload`. This can start a paid turn every minute. Restore the weekly expression and reload as soon as the first event appears.

## Find a scheduled result

```sh
ansi runtime status
ansi events tail --type agent.coach.scheduled --json
ansi ls
```

Look for a timestamp and an event ID beginning with `scheduler_`. Once the corresponding `agent/coach/scheduler_…` session completes, copy its full ID from `ansi ls` into the following command.

```sh
ansi show SESSION_ID --turn 1
```

No event yet? Check the active workspace, timezone and runtime. An asleep or powered-off host cannot run a job. In ansi 0.10.1 the scheduler can pick up the latest missed occurrence on the same local date when it runs again. For a missed day, `catchup: latest` on the schedule can recover the latest occurrence since activation. It does not replay a whole backlog.

## Stop future runs

Remove the `schedules` block from `agents/coach.md` on the host, leaving the rest of the agent intact.

```sh
ansi runtime reload
ansi agents
```

The schedule count disappears. You can still call `coach` manually and read earlier results. Stop the foreground runtime with **Ctrl-C** when you finish.

See [Schedule a check](../book.md#schedule-a-check) and [the workspace runtime](../agents-and-automation.md#start-the-workspace-runtime).
