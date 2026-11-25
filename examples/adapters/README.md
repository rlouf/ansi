# Example `adapter-v0` Adapters

These three minimal, zero-dependency adapters demonstrate the full
[`adapter-v0`](../../spec/adapter-v0.md) wire protocol across Python,
TypeScript, and POSIX shell. They are tested directly against `ansi-adapter` in
CI (`crates/adapter/tests/examples.rs`).

| Example | Language | Demonstrates |
|---|---|---|
| [`inbox-py/`](inbox-py/inbox_adapter.py) | Python 3 (stdlib) | Polling ingress (`inbox.message.received`) + idempotent file egress (`inbox.reply.write`) + `pyproject.toml` packaging |
| [`webhook-ts/`](webhook-ts/index.ts) | TypeScript / Node ≥ 22.6 (stdlib) | Host-forwarded HTTP webhooks (`http: true`), HMAC-SHA256 verification over raw `body_b64`, egress (`webhook.notify`), + `package.json` packaging |
| [`echo-sh/`](echo-sh/echo.sh) | POSIX `sh` | Minimal egress-only adapter (`echo.deliver`) with zero external tools beyond `sed` |

## Wiring in `ansi.toml`

Point `[[adapters]]` at any executable command. Secrets listed in `env` stay on
the host and never enter the VM.

```toml
[webhooks]
bind = "127.0.0.1:8787"
route_prefix = "/adapters"

[[adapters]]
id = "inbox"
command = ["python3", "examples/adapters/inbox-py/inbox_adapter.py"]
env = ["ANSI_INBOX_DIR", "ANSI_INBOX_OUTBOX_DIR"]

[[adapters]]
id = "webhook"
command = ["node", "examples/adapters/webhook-ts/index.ts"]
env = ["WEBHOOK_SECRET"]

[[adapters]]
id = "echo"
command = ["sh", "examples/adapters/echo-sh/echo.sh"]
```

Verify your workspace configuration and `--describe` handshake at any time with:

```sh
ansi doctor
ansi agents graph
```

## Packaging Out-of-Tree Adapters

Real SaaS adapters (GitHub, Slack, Linear, Stripe, etc.) live in their own
packages rather than in the `ansi` tree, so users can install or invoke them
with standard language package managers.

### Python (`pip` / `uvx`)

Expose a console script in `pyproject.toml` (see [`inbox-py/pyproject.toml`](inbox-py/pyproject.toml)):

```toml
[project.scripts]
ansi-adapter-github = "ansi_adapter_github:main"
```

Then configure `ansi.toml` with either an installed binary or ephemeral `uvx`:

```toml
[[adapters]]
id = "github"
command = ["uvx", "ansi-adapter-github"]
env = ["GITHUB_TOKEN", "GITHUB_WEBHOOK_SECRET"]
```

### TypeScript / JavaScript (`npm` / `npx`)

Expose a `"bin"` entry in `package.json` (see [`webhook-ts/package.json`](webhook-ts/package.json)):

```json
{
  "bin": {
    "ansi-adapter-slack": "./dist/index.js"
  }
}
```

Then configure `ansi.toml` with `npx -y` or a globally installed binary:

```toml
[[adapters]]
id = "slack"
command = ["npx", "-y", "ansi-adapter-slack"]
env = ["SLACK_BOT_TOKEN", "SLACK_SIGNING_SECRET"]
```

### Native Binaries (Rust, Go, Zig, etc.)

Any executable that handles `--describe` and speaks NDJSON on `stdin`/`stdout`
works identically:

```toml
[[adapters]]
id = "linear"
command = ["ansi-adapter-linear"]
env = ["LINEAR_API_KEY", "LINEAR_WEBHOOK_SECRET"]
```
