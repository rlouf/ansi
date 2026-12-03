# ansi namespace, version 1 (`ansi-namespace-v1`)

Status: normative.

This specification extends [`ansi-namespace-v0`](namespace-v0.md) by exposing
granted external tools under `tools/{group}/{name}` as direct executable
commands (`#!/run/ansi-invoke`) backed by a hidden 9P protocol tree under
`.actions/{group}/{name}`.

All other session directories (`context/`, `events/`, `sessions/`, `skills/`,
`agents/`) and the entire trusted root namespace remain unchanged from
`ansi-namespace-v0`.

## 1. Version

`version` at the root and at the top of every session's namespace reads
`ansi-namespace-v1\n`.

## 2. Executable tools (`tools/`) and internal protocol (`.actions/`)

Each granted external tool (`web/search`, installed MCP plugin tools) is
projected into two synchronized paths inside its session namespace:

| Path | Kind | Meaning |
|---|---|---|
| `tools/help` | file | Summary listing of mounted tools |
| `tools/{group}/{name}` | file (`0o555`) | Synthetic executable stub (`#!/run/ansi-invoke`) accepting schema-derived CLI flags, `--help`, `--ansi-describe`, `--ansi-key`, `--ansi-no-wait`, `--ansi-output`, and `--ansi-input` |
| `.actions/{group}/{name}/action.json` | file | `ActionSpec` JSON document (`id`, `description`, `input_schema`, optional `output_schema`, `effects`, `delivery`) |
| `.actions/{group}/{name}/call` | control | Accepts one JSON line `{"key"?:STRING,"input":VALUE}` (also accepting legacy `"id"` for `key`) and always replies with a structured JSON `ActionReply` envelope (`mode`: `sync`, `async`, or `refused`) |
| `.actions/{group}/{name}/{invocation}/input` | file | Admitted canonical JSON input |
| `.actions/{group}/{name}/{invocation}/status` | file | Lifecycle state (`running`, `succeeded`, `failed`, `cancelled`, `unknown`, `denied`) |
| `.actions/{group}/{name}/{invocation}/result` | stream | Terminal result JSON; a read blocks until terminal state |
| `.actions/{group}/{name}/{invocation}/ctl` | control | Accepts `cancel` or `{"op":"cancel"}` |

`.actions/` is mounted inside `/agent/.actions/` in the VM and is not symlinked
at `/`, keeping the guest root namespace uncluttered while remaining accessible
to `/run/ansi-invoke`, `call`, and 9P clients.

## 3. Conformance

`vectors/namespace/tree.json` lists every path a fresh runtime serves at both
attach points under `ansi-namespace-v1`, verified against a live runtime by
`tests/namespace.rs`.
