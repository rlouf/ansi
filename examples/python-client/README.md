# Give a Python application an ansi workspace

The [builds agent](agents/builds.md) answers questions about two build results
supplied in a prompt. It needs a model on the host. The scripts need Python
3.10+ and the PyPI package `ansi-runtime`.

From this directory on a trusted host with [ansi configured](../../docs/quickstart.md),
run `ansi runtime serve --listen 127.0.0.1:5640`. Anyone who can reach the
port has full access to the runtime. In another terminal in this directory,
run the client from a fresh directory to keep its files outside the workspace.

```sh
example=$PWD
cd "$(mktemp -d)"
python3 -m venv .venv
. .venv/bin/activate
python -m pip install ansi-runtime==0.1.0
python "$example/receipt.py" submit
python "$example/receipt.py" retry
python "$example/receipt.py" follow-up
python "$example/receipt.py" collect
python "$example/backend.py"
```

- [Recover a specific turn](../../docs/guides/python-reconnect.md). The first
  two receipts match. Expect `41` for the follow-up and `42` for the original.
- [Connect a backend](../../docs/guides/python-backend.md). Expect the status
  `completed` and `42`. Set `ANSI_ENDPOINT` to point these scripts at a Unix
  socket or a different trusted endpoint.

Stop the foreground runtime with **Ctrl-C** when finished.
