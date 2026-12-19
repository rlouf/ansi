# ansi Python SDK (experimental)

### A place for agents to live.

**ansi is an open-source runtime for AI agents. Run agents locally or on a server, automate tasks and coordinate multiple agents from your terminal, editor or Python application.**

Use the [`ansi-runtime` Python client](https://pypi.org/project/ansi-runtime/)
to start agents and reconnect to sessions on an existing
[ansi runtime](https://rlouf.github.io/ansi/). Install the
[CLI and runtime](https://rlouf.github.io/ansi/reference/quickstart/) separately
on the machine that hosts the workspace. Model and plugin credentials stay there.

## Install

Use Python 3.10 or later. Install `ansi-runtime` in a fresh environment
and check that you can import `Runtime` from `ansi`.

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install ansi-runtime
python -c "from ansi import Runtime"
```

The client has no runtime dependencies. Its version is independent of the
server's. The client checks for `ansi-namespace-v1` when you connect.
The package tests use ansi 0.10.1.

### If Python cannot import Runtime

The SDK and the unrelated [ansi terminal library](https://pypi.org/project/ansi/)
both install `ansi/__init__.py`. Check which distributions are installed and
where Python finds `ansi`.

```sh
python -m pip show ansi-runtime ansi
python -c "import ansi; print(ansi.__file__)"
```

Expect `pip show` to find only `ansi-runtime`. A warning that the package
`ansi` is missing is normal. If you see the terminal library, install the
SDK in a fresh environment.
Uninstalling either package from a shared environment can remove the other's
files. A local `ansi.py` or `ansi/` directory can also hide the SDK.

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

The optional TCP listener serves the same trusted host namespace directly. There is no new RPC layer. **Every reachable TCP client is
fully trusted and can access runtime data and use its configured capabilities.
There is no authentication or encryption.** Do not expose it to untrusted
clients. Binding a non-loopback address explicitly is only for isolated
trusted networks.

## Connect

```python
from ansi import Runtime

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

## Delegate a task

A session that has run a turn can admit a child. `delegate` returns the
child's session and does not wait for its answer.

```python
manager = await runtime.spawn(agent="manager")
await manager.run("Plan the release.")
reviewer = await manager.delegate(
    "Review the attached patch for unsafe SQL.",
    input={"patch": patch},
    key="review-patch-42",
)
print(await (await reviewer.turn(1)).result())
```

The child is told the objective, `stdin` and `input`. It is told nothing
else about the manager: no earlier turns, no commands and no pointer to the
manager's history. Pass `parent_context="brief"` to also send the manager's
last three completed turns and the commands a person ran in it. The runtime
refuses `"brief"` under a session that was itself admitted with explicit
context, so a delegated worker cannot widen what its own children receive.

The child runs the manager's agent unless you pass `agent=`. Retry an
ambiguous failure with the same key, objective, `stdin`, `input` and
`parent_context`. The runtime returns the same child for an identical retry
and refuses a changed one. The choice is recorded in the journal and appears
as `parent_context` in `await reviewer.status()`.

Explicit context limits what the runtime hands over. It does not sandbox the
child. Every TCP client is trusted, and a child whose shell can run the
host's `ansi` command can read other sessions.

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

The [remote CLI and ACP clients](https://rlouf.github.io/ansi/reference/remote/#remote-cli-and-acp)
use the same 9P namespace. PTY attachment remains local. The runtime
operator provisions the workspace and agents. TCP has no built-in
authentication, browser transport or multi-tenant access control.

Run the SDK's wire tests from `sdk/python` in the repository.

```sh
python -m unittest discover -s tests
```
