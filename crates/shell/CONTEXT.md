# context

`context` is a thin Bash + `jq` helper installed at `/bin/context` inside the VM
at startup. It carries no hidden state or policy: every subcommand reads
`/context/current.json`, `/context/pins.json`, or `/context/objects/<object_id>`,
or writes one JSONL command to `/context/ctl` over a single open handle
(`exec 3<> /context/ctl`) and prints the JSON reply. Raw `jq` and direct writes
to `/context/ctl` remain first-class.

```sh
context status
context pins
context show b3:0123...
context compact b3:aaa... b3:bbb... --summary "Inspected repo layout and ran tests."
printf 'Detailed summary\n' | context compact b3:aaa... --summary -
context pin b3:ccc... --reason "Keep API contract"
context unpin b3:ccc...
context restore b3:sum...
```

## Subcommands

- `context status`: prints the last prepared prompt ID, estimated input tokens,
  active compaction count, and a tab-separated table of every prompt component
  (`object_id`, `kind`, estimated tokens, pin creator, and preview).
- `context pins`: lists all active harness pins (`created_by: "harness"`) and
  agent-authored pins (`created_by: "agent"`).
- `context show <object_id>`: reads `/context/objects/<object_id>` unchanged to
  stdout (only objects belonging to this session's own trace are accessible).
- `context compact <id>... --summary TEXT|-`: compacts one or more completed,
  non-pinned components into a derived `compacted_context` summary object
  (max 16 KiB). Pass `--summary -` to read summary text from stdin. Prints the
  JSON reply containing the derived `object_id` (`b3:...`) and `replaced` IDs.
- `context restore <object_id>`: removes an active compaction identified by its
  derived `b3:...` `object_id` so the replaced components re-enter the next
  projected prompt. Chained compactions must be restored tip-first.
- `context pin <object_id> [--reason TEXT]`: pins a component so automatic
  transforms (`StructuralTrim`, `DropOldest`) never trim or evict it (`--reason`
  is optional, max 512 chars).
- `context unpin <object_id>`: removes an agent-authored pin. Harness pins
  cannot be unpinned.
- `context --help`: prints usage and examples.

Set `ANSI_CONTEXT_DIR` to point the helper at an alternate mounted context
directory (defaults to `/context`).

## Exit codes

- `0`: command succeeded (JSON reply or formatted output written to stdout).
- `2`: invalid arguments, missing required flags, or frame exceeding 64 KiB.
- `3`: I/O failure, missing object, or `/context/ctl` refusal (the runtime's
  exact refusal reason is printed to stderr).
