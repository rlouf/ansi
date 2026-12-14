# How do I get the original answer after my Python process exits?

Save the session ID and turn number when you send a prompt. Another process can open that exact turn and await its result, even after someone has asked a follow-up.

## Start the example

Use a checkout of [ansi](https://github.com/rlouf/ansi) and a [configured model](../models-and-environment.md#connecting-a-model) on the host. The [builds agent](../../examples/python-client/agents/builds.md) answers questions about build numbers. This example uses ansi 0.10.1 and Python 3.10+.

In one terminal, start the runtime from the checkout root. Keep it running. Only use this TCP listener on a trusted machine. Every local client that can reach it has full runtime access.

```sh
cd examples/python-client
ansi runtime serve --listen 127.0.0.1:5640
```

In a second terminal at the checkout root, install the Python client in a fresh directory. The PyPI distribution is `ansi-runtime`. Import it as `ansi`.

```sh
client="$PWD/examples/python-client/receipt.py"
cd "$(mktemp -d)"
python3 -m venv .venv
. .venv/bin/activate
python -m pip install ansi-runtime==0.1.0
```

## Submit once and collect later

Run each command as a separate process in that second terminal.

```sh
python "$client" submit
cat receipt.json
python "$client" follow-up
python "$client" collect
```

Process A asks which build passed, writes a receipt like `{"session": "…", "turn": 1}` and exits without waiting. The follow-up asks which build failed. Expect **41** for that question and **42** when process B collects the first answer. Model wording can vary. Repeat `collect` to read it again without sending another prompt.

Here is the lookup in [receipt.py](../../examples/python-client/receipt.py), inside a connected client.

```python
session = await runtime.session(saved["session"])
turn = await session.turn(saved["turn"])
print(await turn.result())
```

## Recover a lost send reply

What if the connection drops before you receive the turn number? Before sending, the example saves the agent, session ID, exact text and a fresh idempotency key in `request.json`. `spawn` creates a local handle. The first accepted `send` admits the work.

```python
async def submit(runtime, job):
    session = await runtime.spawn(agent=job["agent"], session_id=job["session"])
    turn = await session.send(job["text"], key=job["key"])
    return {"session": session.id, "turn": turn.id}
```

Try the recovery path even with the follow-up already on record.

```sh
python "$client" retry
python "$client" collect
```

Expect the same session and turn **1**. The runtime recognizes the retained request. A new session ID or key can submit new work. Preserve structured input too if your agent accepts it.

If `submit` reports that `request.json` exists, use `retry` for that job or a fresh directory for a new job. If the turn cannot be found, check the endpoint and workspace journal. Keep the saved request private. In an application, store it durably before sending.

See [The missing receipt](../book.md#the-missing-receipt), [Python SDK](../../sdk/python/README.md#run-an-agent) and [connecting a backend](python-backend.md).
