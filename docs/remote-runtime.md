# Remote runtime and SDK

## Goal

An application connects to an already-running ansi workspace, submits a turn
to a configured agent, disconnects, and later resumes or observes that same
session. No API credentials, model configuration, agent loop or workspace need
to reside in the calling application.

## Architecture

9P remains the canonical interface. A runtime may opt into a TCP
listener with `[ninep].bind` in `ansi.toml` or
`ansi runtime serve --listen ADDRESS:PORT` (CLI override, then project
configuration, otherwise disabled). Both listeners use the same actor resolver and 9P codec.
No proxy or additional application protocol is required. The TCP listener is scoped to the owning foreground or detached runtime
and bounded to 128 simultaneous connections. The listener is disabled unless
requested; it is independent of the existing HTTP webhook bridge. Configuration
is read at startup; a one-off CLI override is not persisted.

An empty attach name selects the root; a session ID selects its namespace.
The client reads the namespace version before using its high-level interface.
Blocking readers own separate connections. There is no SDK-side state store.

An endpoint represents one already-provisioned workspace. The active project
status exposes enabled agents. The first trusted send may specify just the
agent slug, prompt and optional idempotency key. Missing revision and context
are resolved by the host from the active revision and agent base directory.
Later sends inherit the pinned configuration. Explicit revision/context
supplied by existing frontends continue to work. A repeated keyed send returns
the retained queue item, turn number and run ID.

## CLI and ACP

Run the server in a workspace that declares an agent named `researcher`.
Keep the listener on loopback or reach it through a trusted tunnel. Anyone
who can connect has full runtime access.

```sh
ansi runtime serve --listen 127.0.0.1:5640
```

On the client, put `--connect` first. The binaries can run without a local
runtime installation. The same commands accept `unix:///absolute/socket`.

```sh
endpoint=tcp://127.0.0.1:5640
ansi --connect "$endpoint" status
ansi --connect "$endpoint" --agent researcher 'Summarize recent changes'
ansi --connect "$endpoint" ls
ansi --connect "$endpoint" --resume SESSION 'What changed last week?'
ansi --connect "$endpoint" show SESSION
ansi-acp --connect "$endpoint" --agent researcher
```

Omit the prompt in a terminal to enter the remote REPL. It supports plain
prompts, `/show TURN` and `/fork TURN`. Local model selection, workspace
inspection and shell attachment stay local. Use `--jsonl` for interpreter
events, or `--no-wait` for a receipt containing the session, key, turn,
queue item and run. A retry needs the same session ID, key, text and
structured input. Pass `--input '{"number":42}'` for an agent that accepts
this object. Use `ansi --connect "$endpoint" cancel SESSION RUN` to cancel
one run.

Editors can also launch `ansi acp --connect ENDPOINT --agent NAME`.
The editor's working directory is metadata in remote mode. Agent selection
and workspace access stay under the runtime's control. An explicit agent is
required for a new remote ACP session. Loading an existing session uses the
retained agent. Remote ACP rejects local model, step-budget, database and
ephemeral overrides.

## SDK

See [Python SDK](../sdk/python/README.md). The minimal high-level types are
Runtime, Session and Turn; Namespace provides raw access to 9P files and
control records. The SDK accepts Unix socket paths via `unix:///...`, TCP URLs via `tcp://...`, and bare host:port endpoints. The native journal remains the source of truth. Cursor-based
streams can resume after disconnects; observations that were never committed
cannot be recovered. An accepted turn continues when the submitting client
disconnects.

## Trust boundary

The optional TCP endpoint is a trusted host interface, not the guest socket.
It exposes the full namespace and assumes every connected client is authorized
to administer the runtime. No authentication or TLS is included. Bind to
loopback and use an SSH tunnel by default in deployment. Explicit non-loopback
binding must be limited to a trusted isolated network.

## Follow-ups

Interactive PTY attachment requires a
separate terminal transport or a namespace-backed terminal stream. Workspace
and agent provisioning, TypeScript, browser transport, identity, per-client
authorization and multi-tenancy are outside this first implementation.

## Validation

Test local/remote semantic equivalence, keyed retries, cursor resumption,
concurrent blocking reads and controls, terminal failures, and server
shutdown. The SDK mock-wire tests do not replace integration tests against a
live Rust runtime.
