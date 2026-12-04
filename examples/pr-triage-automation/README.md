# Event-Driven PR Triage & Review Automation

Demonstrates multi-agent event choreography, declarative HMAC-SHA256 webhooks,
structured JSON output schemas, and named locks:

```text
  GitHub Webhook (POST /hooks/github)
       │  HMAC-SHA256 verified on host, published as github.pull_request
       ▼
  agents/triage.md   (where: draft == false, action in [opened, synchronize])
       │  JSON output schema validated & auto-published as pr.triaged
       ▼
  agents/reviewer.md (where: needs_review == true, lock: pr-review)
       │  stages pr.reviewed via /events/publish
       ▼
  Journal + SSE stream (GET /events/stream?types=pr.*)
```

## Usage

```sh
cd examples/pr-triage-automation

# Inspect the event graph:
ansi agents graph

# Install the declarative webhook plugin and set its HMAC secret:
ansi plugins install ./plugins/github --no-connect
ansi plugins connect github --webhook-secret "$GITHUB_WEBHOOK_SECRET"

# Start the workspace runtime (serves [http] on 127.0.0.1:8787):
export ANSI_HTTP_TOKEN="local-dev-token"
ansi runtime serve
```

In another terminal, simulate an event directly (without needing GitHub):

```sh
ansi events emit github.pull_request \
  --payload '{"action":"opened","pull_request":{"number":42,"draft":false,"title":"Fix parser escapes"}}'

# Watch events commit live:
ansi events tail -f
```
