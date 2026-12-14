# A Manager That Parks While Its Reports Work

Demonstrates waiting without holding a turn: a manager fans out to three child
sessions, ends its turn on a wait for all of them, and is resumed once with
every result. A standing watch keeps what arrives in the meantime as mail.

```text
  release.candidate
       │
       ▼
  agents/manager.md   turn 1: /mailbox/watch release.objection
       │                      /sessions/spawn × 3
       │                      /events/wait --all '[{"children": "all"}]'
       │              (parked: no turn, no slot)
       ├──► report "changelog" ─┐
       ├──► report "tests"     ─┼─ each answers; the runtime records the joins
       ├──► report "licences"  ─┘
       │         release.objection ──► kept as mail by the watch
       ▼
  agents/manager.md   turn 2: results under messages, objections in /mailbox/pending
       │                      /events/publish release.reviewed
       ▼
  release.reviewed
```

## Usage

Follow [How do I coordinate several agents from one event?](../../docs/guides/coordinate-agents.md)
to trace the manager and its three children in the journal.

```sh
cd examples/manager-and-reports
ansi agents graph
ansi runtime serve
```

In another terminal:

```sh
ansi events emit release.candidate --payload '{"version": "1.4.0"}'
ansi ls                      # the manager shows as: waiting on all of child ..., child ..., child ...
ansi events emit release.objection --payload '{"version": "1.4.0", "reason": "docs are not built yet"}'
ansi show <manager session>  # lists the objection under: mail (1 pending)
ansi events tail -f          # release.reviewed arrives once the reports are done
```

## What to look at

- **The manager holds nothing while it waits.** Its first turn ends as soon as
  it has staged the wait. The reports then run in the delegated lane. Because
  the manager is parked and not blocked in a turn, the example also completes
  with a single delegated slot:

  ```sh
  ANSI_SUBAGENT_SLOTS=1 ansi runtime serve
  ```

  The reports then run one after the other.
- **One continuation, not three.** `--all` resumes the manager once every
  report has come to rest. `/events/trigger.json` of that turn lists each
  result under `messages`. With `--deadline`, a report that is late shows up
  under `unsatisfied` instead of stalling the review.
- **Nothing is missed between waits.** The wait names only the children, so an
  objection does not wake the manager. The watch keeps it, the `[meter]`
  footer of the next turn ends with `mail 1`, and `/mailbox/pending` lists it.
  To be woken by an objection as well, the manager would add `{"mail": true}`
  to the arms and use `--any`.
- **A report could park too.** A child may end its own turn on a wait; the
  manager is told the child is done when the child's session comes to rest.
