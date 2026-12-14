# How do I coordinate several agents from one event?

Have a manager start child sessions and end its turn with a wait. The runtime can then use the available slots for the children. Give the manager a mailbox watch for messages it should keep until the results arrive.

## Start with one local event

Use the [manager and reports workspace](../../examples/manager-and-reports/) from an ansi checkout. Its [model profile](../../examples/manager-and-reports/ansi.toml) expects `ANTHROPIC_API_KEY` on the host. You can also configure a different [model](../models-and-environment.md#connecting-a-model) under the profile name `claude`. The commands below use ansi 0.10.1 and `jq` on the host.

```sh
cd examples/manager-and-reports
ansi agents graph
ANSI_SUBAGENT_SLOTS=1 ansi runtime serve
```

The graph should show `release.candidate` going to `manager` and `manager` publishing `release.reviewed`. One delegated slot makes it easier to follow the children in sequence. If a runtime already owns the journal, check `ansi runtime status` before switching workspaces.

In a second terminal at the checkout root, submit a candidate.

```sh
cd examples/manager-and-reports
receipt=$(ansi events emit release.candidate \
  --payload '{"version":"1.4.0"}' --json)
echo "$receipt"
event=$(echo "$receipt" | jq -r .event_id)
manager="agent/manager/$event"
ansi ls
ansi events trace "$event"
```

Expect `route_count` to be **1**. The [manager](../../examples/manager-and-reports/agents/manager.md) asks three [reports](../../examples/manager-and-reports/agents/report.md) to check the changelog, tests and licences. The starter has no real release to certify. A missing test suite is a useful finding.

## Keep an objection while the children work

Run `ansi ls` until the manager shows `waiting on all of child …`. The first turn has staged a watch for objections about version 1.4.0 and a wait for all three children. Now send a second local event.

```sh
ansi events emit release.objection \
  --payload '{"version":"1.4.0","reason":"Docs are not built yet"}'
ansi show "$manager"
```

`routes=0` is expected for an objection. The watch keeps it as mail, and only the children satisfy this wait. Look for `mail (1 pending)`. On resumption the manager reads `/mailbox/pending` and acknowledges the message after considering it. Older images expose the mailbox at `/agent/mailbox`.

If the reports finish quickly, you may miss the pending state. Emit a fresh candidate and wait for its watch before sending another objection.

## Trace the outcome

After the reports finish, inspect the wait and the decision.

```sh
ansi events trace "$event"
ansi events tail --type ansi.job.joined
ansi events tail --type runtime.wait
ansi show "$manager" --turn 2
ansi events tail --type release.reviewed --json
```

The candidate trace shows `runtime.wait.created`. Match the manager session ID across the other records. Normally three `ansi.job.joined` records lead to one `runtime.wait.matched` and a second manager turn. The continuation can belong to a child’s event tree. Trace the decision back to that child.

```sh
ansi events tail --type release.reviewed --json |
  jq -r --arg id "$manager" 'select(.session_id == $id) | .id' |
  while read -r decision; do ansi events trace "$decision"; done
```

The manager sets a one-hour deadline. If it expires first, `runtime.wait.timed_out` carries the available results in `messages` and lists the missing children in `unsatisfied`. Check for missing results before accepting a decision.

If the output is missing, inspect `ansi show "$manager" --turn 1` and `ansi runtime queue`. The agent has to issue the commands in its instructions. In 0.10.1, `ansi ls` can show a failed extra turn after the decision was published. Check the `release.reviewed` payload and the manager’s second answer.

See [Wait for people and agents](../book.md#wait-for-people-and-agents) and [event-driven agent choreography](../agents-and-automation.md#event-driven-agent-choreography).
