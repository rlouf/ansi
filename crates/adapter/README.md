# ansi-adapter

`ansi-adapter` implements the `adapter-v0` protocol ([`spec/adapter-v0.md`](../../spec/adapter-v0.md)):
external adapters in any language (`pip`/`uvx`, `npm`/`npx`, compiled binaries,
or scripts) communicate with `ansi` over newline-delimited JSON on `stdin`/`stdout`.

It owns:

- `adapter-v0` wire framing and validation (`protocol`);
- `--describe` capability discovery into `ansi_manifest::ConnectorSpec` (`describe`);
- supervised child-process execution with exponential backoff restarts and
  graceful shutdown (`process`);
- an optional shared HTTP/1.1 ingress router (`webhooks`) that forwards
  `/adapters/{id}/*` as `http` / `http_response` NDJSON frames so webhook
  adapters need neither a web framework nor port configuration.

Nothing in this crate touches SQLite, 9P, models, or the VM.

## Test

```sh
cargo test -p ansi-adapter
```
