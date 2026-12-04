# ansi namespace, version 1 (`ansi-namespace-v1`)

Status: normative.

This specification extends [`ansi-namespace-v0`](namespace-v0.md) by projecting
both granted external tools and built-in runtime actions as direct executable
commands (`#!/run/ansi-invoke`) backed by a hidden 9P protocol tree under
`.actions/{group}/{name}`.

Standalone helper scripts (`call`, `context`) are removed; every read is a file
and every action is an executable command inside its owning namespace directory.

## 1. Version

`version` at the root and at the top of every session's namespace reads
`ansi-namespace-v1\n`.

## 2. Internal action protocol (`.actions/`)

Every executable command in the session namespace is backed by a protocol
directory under `.actions/{group}/{name}` (mounted inside `/agent/.actions/` in
the VM and not symlinked at `/`):

| Path | Kind | Meaning |
|---|---|---|
| `.actions/{group}/{name}/action.json` | file | `ActionSpec` JSON document (`id`, `description`, `input_schema`, optional `command_path`, optional `permission`) |
| `.actions/{group}/{name}/call` | control | Accepts one JSON line `{"key"?:STRING,"input":VALUE}` (also accepting legacy `"id"`) and replies with a structured JSON `ActionReply` (`mode`: `sync`, `async`, or `refused`) |
| `.actions/{group}/{name}/{invocation}/input` | file | Admitted canonical JSON input (async actions) |
| `.actions/{group}/{name}/{invocation}/status` | file | Lifecycle state (`running`, `succeeded`, `failed`, `cancelled`, `unknown`) |
| `.actions/{group}/{name}/{invocation}/result` | stream | Terminal result JSON; a read blocks until terminal state |
| `.actions/{group}/{name}/{invocation}/ctl` | control | Accepts `cancel` or `{"op":"cancel"}` |

## 3. Executable commands

All executable stubs have mode `0o555` (`#!/run/ansi-invoke`) and accept
schema-derived CLI flags plus `-h`/`--help`, `--describe`, `--input FILE|-`,
`-o`/`--output FILE`, `--force`, and (on async external tools) `--key KEY` and
`--no-wait`. If a tool's own schema defines a colliding parameter name, that
parameter keeps the bare flag and the runtime option automatically falls back to
`--ansi-<name>`.

| Path | Backing action | Purpose |
|---|---|---|
| `tools/help` | — | Shared invocation guide and summary listing of mounted external tool groups |
| `tools/{group}/help` | — | Group/plugin description, granted tool summaries, and optional `HELP.md` text beside `plugin.yaml` |
| `tools/{group}/{name}` | `.actions/{group}/{name}` | Granted external tools (`web/search`, MCP plugins; async via `ActionBroker`; `help` is reserved) |
| `context/status`, `context/pins` | — | Read-only tab-separated summaries of prepared context and active pins |
| `context/{compact,restore,pin,unpin}` | `.actions/context/{op}` | Working-memory mutations (synchronous; unmounted when `context_vm` is disabled) |
| `events/{publish,wait,cancel}` | `.actions/events/{op}` | Stage downstream events, waits, and cancellations (synchronous) |
| `sessions/{spawn,send,cancel,answer}` | `.actions/sessions/{op}` | Create and steer child sessions (synchronous; raw `sessions/new` and `sessions/{id}/ctl` remain for frontends) |

The entire trusted root namespace remains unchanged from `ansi-namespace-v0`.

## 4. Conformance

`vectors/namespace/tree.json` lists every path a fresh runtime serves at both
attach points under `ansi-namespace-v1`, verified against a live runtime by
`tests/namespace.rs`.
