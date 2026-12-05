# ansi Python SDK (experimental)

Run a workspace's existing agent definitions using the same 9P namespace as
the native frontend. The runtime owns the workspace, model configuration,
plugin credentials, execution and journal. The SDK has no dependencies at
runtime and requires Python 3.10+.

## Start a server

On the machine hosting the workspace, configure the models and plugins as
usual, and start a foreground runtime:

```sh
cd /path/to/workspace
ansi runtime serve --listen 127.0.0.1:5640
```

For a persistent deployment, put the address in the workspace's `ansi.toml`:

```toml
[ninep]
bind = "127.0.0.1:5640"
```

Then run `ansi runtime serve` (or let the usual detached runtime start).
The explicit `--listen` flag overrides `[ninep].bind` for that process;
without either, TCP listening is disabled. The existing `[http]` listener
remains independent. A configuration change takes effect at the next
runtime start. If a runtime is already running, stop it before using an
explicit override. To connect
from another machine without opening an unauthenticated service to a network:

```sh
ssh -N -L 5640:127.0.0.1:5640 server
```

The optional listener is a byte-for-byte TCP relay into the existing trusted
host namespace. There is no new RPC layer. **Every reachable TCP client is
fully trusted and can access runtime data and use its configured capabilities.
There is no authentication or encryption.** Do not expose it to untrusted
clients. Binding a non-loopback address explicitly is only for isolated
trusted networks.

## Install

From the repository root:

```sh
python -m pip install ./sdk/python
```

## Connect

```python
Runtime.connect("localhost:5640")
Runtime.connect("tcp://server:5640")
Runtime.connect("unix:///absolute/path/to/runtime.sock")
```

The Unix socket is available even when TCP is disabled. Get its path from
`ansi runtime status` in the workspace. It uses the same protocol and
session semantics, with no network listener required.

## Run an agent

```python
import asyncio
from ansi import Runtime

async def main():
    async with Runtime.connect("127.0.0.1:5640") as runtime:
        print(await runtime.agents())
        session = await runtime.spawn(agent="researcher")
        print(await session.run("Summarize recent customer feedback."))

asyncio.run(main())
```

The agent slug must identify an enabled agent defined on the server.
One runtime serves one workspace; no local checkout or model credentials are
needed by the client.

```python
session = await runtime.spawn(agent="researcher")
# Save both the session ID and key before sending if recovery matters.
key = "customer-feedback-2026-12-05"
turn = await session.send("Analyze feedback.", key=key)
print(session.id, turn.id)

# Elsewhere, including after process exit:
session = await runtime.session(session.id)
turn = await session.turn(turn.id)
print(await turn.result())
```

If the first send's reply is lost, reconstruct the handle with
`runtime.spawn(agent="researcher", session_id=saved_id)` and retry using the
same key. Never reuse a key for a different logical submission. The client
does not automatically resubmit failed requests. `spawn` allocates an ID,
not server resources: admission happens on the first accepted send.

Follow the session's raw JSON records, using the last observed durable cursor
to reconnect:

```python
async for record in session.events(after=0):
    print(record)
```

This is a live stream, not a finite list. Durable records have a cursor;
transient observations and gap records need not. Closing the stream or client
does not cancel accepted work. Use `turn.cancel()` for an explicitly
submitted turn. The session can also be forked with `session.fork(turn=2)`.
`turn.result()` raises `TurnFailed` on a failed or cancelled turn.

## Structured inputs

For an event-driven agent, pass its inputs as an event payload rather than
interpolating them into a prompt. For example, an agent subscribing to
`pr.opened` can receive:

```python
receipt = await runtime.publish(
    "pr.opened",
    {"repository": "org/project", "number": 42, "draft": False},
    idempotency_key="pr-opened-org-project-42",
)
```

The runtime routes the event using the authored subscriptions. The agent
reads the original JSON payload from `/events/trigger.json`. Declare an
optional JSON Schema in the workspace's `events/` directory where an
event contract is needed. The receipt is an ingress result, not a
particular turn: multiple agents can subscribe to the event.

For a direct invocation, an authored agent can declare an input contract:

```yaml
# agents/reviewer.md
---
name: Reviewer
input:
  schema:
    type: object
    properties:
      repository: {type: string}
      number: {type: integer, minimum: 1}
    required: [repository, number]
    additionalProperties: false
---
Review the requested pull request.
```

```python
session = await runtime.spawn(agent="reviewer")
turn = await session.send(
    "Review this pull request.",
    input={"repository": "org/project", "number": 42},
)
print(await turn.result())
print(await turn.input())
```

The runtime validates the first direct invocation against the pinned agent
schema (omission is validated as an empty object), and validates any later
explicit input. Text-only follow-ups remain possible. Input is per-turn
data, never inherited execution context; it is retained as
`payload.input` on the request event and exposed in `/events/trigger.json`.
Both native and external runners receive the structured data in their
model-facing objective. Event-driven invocations continue to use their
event payload and event schema. `runtime.agents()` exposes declared
input contracts. For CLI access the same record can be submitted through
`ansi 9p --session SESSION ctl sessions/self/ctl`; agents can pass
structured input through the session action's schema-derived flags.
Authored model, capability and instruction settings remain server-side.

## Raw namespace

```python
fs = runtime.namespace
print(await fs.read("status"))
print(await fs.list("sessions"))
async for record in fs.records("journal/stream", after=0):
    print(record)
```

`read`, `write`, `list`, `call` and `stream` expose the existing protocol.
`call` writes one JSON record and reads its response on the same open handle.
Each operation opens a separate connection; a blocked read does not block a
control call.

## Scope of this draft

Native TCP listening and the Python SDK are the first slice. Remote CLI/ACP
and PTY attachment, agent/workspace provisioning, authentication, browser
transport and multi-tenancy are follow-up work. The native CLI's local
behavior and the 9P namespace remain canonical.

Run the SDK's mock-wire tests from this directory:

```sh
python -m unittest discover -s tests
```
