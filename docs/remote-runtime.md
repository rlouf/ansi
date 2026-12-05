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
configuration, otherwise disabled). The first
implementation relays each TCP stream into a separate connection to the
trusted Unix namespace socket. This makes local and remote attachment
semantically identical without introducing a second server or changing 9P
framing. The relay is scoped to the owning foreground or detached runtime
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

Remote CLI and ACP should eventually consume a transport-neutral endpoint
instead of assuming Unix socket paths. Interactive PTY attachment requires a
separate terminal transport or a namespace-backed terminal stream. Workspace
and agent provisioning, TypeScript, browser transport, identity, per-client
authorization and multi-tenancy are outside this first implementation.

## Validation

Test local/remote semantic equivalence, keyed retries, cursor resumption,
concurrent blocking reads and controls, terminal failures, and server
shutdown. The SDK mock-wire tests do not replace integration tests against a
live Rust runtime.
