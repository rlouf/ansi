# How do I run an agent from my Python backend?

Connect your worker to an existing ansi workspace, send a task to a declared agent and track the returned turn. The host supplies the agent, model credentials and tools. The worker needs the Python client and a trusted connection.

## Choose a connection

The [example worker](../../examples/python-client/backend.py) reads `ANSI_ENDPOINT`. Choose who can reach the runtime before starting it.

- **On the same machine**, run `ansi runtime serve` and copy the socket path from `ansi runtime status`. Use `unix:///absolute/path/to/runtime.sock`. This works without a TCP listener.
- **On a trusted local machine**, start with `ansi runtime serve --listen 127.0.0.1:5640`. The example defaults to this address.
- **On another host**, bind the server to loopback as above. Keep an SSH tunnel open on the worker machine, replacing `server` with the host name.

```sh
ssh -N -L 127.0.0.1:15640:127.0.0.1:5640 server
```

For the tunnel, run `export ANSI_ENDPOINT=127.0.0.1:15640` in the worker terminal. The 9P TCP listener has **no authentication or TLS**. Anyone who can reach either listening port has full runtime access. Keep it private and enforce user permissions in your application.

## Run a worker

On a host with [ansi and a model](../quickstart.md) configured, start the [example workspace](../../examples/python-client/) from an ansi checkout. This local walkthrough uses ansi 0.10.1 and the loopback option.

```sh
cd examples/python-client
ansi agents
ansi runtime serve --listen 127.0.0.1:5640
```

Check that `builds` is listed. If a runtime already owns the workspace, use its existing socket or stop it once other work has finished before changing listener settings.

In another terminal at the checkout root, use Python 3.10+ to run the worker. For a remote deployment, only the script and the `ansi-runtime` package are needed on the client.

```sh
worker="$PWD/examples/python-client/backend.py"
cd "$(mktemp -d)"
python3 -m venv .venv
. .venv/bin/activate
python -m pip install ansi-runtime==0.1.0
python "$worker"
```

The worker calls `runtime.spawn(agent="builds")` and sends two build results with a question. Typical output looks like this.

```text
session 56bf9bde-4e16-40f3-b3f6-aee9ebcd21ab turn 1
running
completed
42
```

## Handle progress and failure

Here is the worker’s submission code. Its `observe` function checks `await turn.status()` twice a second and prints changes.

```python
async def run(endpoint, prompt, timeout=60):
    async with Runtime.connect(endpoint) as runtime:
        session = await runtime.spawn(agent="builds")
        turn = await session.send(prompt)
        print(f"session {session.id} turn {turn.id}", flush=True)
        try:
            return await asyncio.wait_for(observe(turn), timeout)
        except asyncio.TimeoutError:
            await turn.cancel()
            raise
```

Short jobs may skip straight to `completed` between checks. `await turn.result()` returns the answer or raises `TurnFailed` for a failed or cancelled turn.

After 60 seconds the worker requests cancellation of that turn and reports the timeout. Cancellation can race with completion. Check the turn before deciding to retry. Closing a connection by itself leaves accepted work running.

If the connection drops, [recover the submission by ID](python-reconnect.md). If `builds` is missing, verify the workspace on the host with `ansi runtime status`.

See [Move the desk to a server](../book.md#move-the-desk-to-a-server), [remote runtime access](../remote-runtime.md#trust-boundary) and the [Python SDK](../../sdk/python/README.md#connect).
