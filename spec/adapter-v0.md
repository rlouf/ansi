# ansi adapter protocol, version 0 (`adapter-v0`)

Status: normative.

This specification defines the wire protocol between an `ansi` runtime host and
an external adapter process in any language. Adapters bridge external systems
(webhooks, messaging services, polling APIs, filesystem watchers) into `ansi`'s
durable journal and carry leased outbound deliveries back out.

The key words MUST, MUST NOT, SHOULD, and MAY are interpreted as described in
RFC 2119. [README.md](README.md) says what counts as a compatible change.

## 1. Packaging and discovery

An adapter is any executable command configured in `ansi.toml` under
`[[adapters]]` (for example via `pip`/`uvx`, `npm`/`npx`, `cargo install`, or a
standalone binary). See [`examples/adapters/README.md`](../examples/adapters/README.md)
for zero-dependency Python, TypeScript, and POSIX shell examples and packaging
templates.

Before launching an adapter for live traffic, the host invokes the command with
one extra argument:

```text
<command...> --describe
```

The process MUST print one UTF-8 JSON object to `stdout` and exit with status
`0`. Its fields are:

| Field | Required | Meaning |
|---|---|---|
| `id` | yes | Stable non-empty adapter identifier (matches `[[adapters]].id`) |
| `protocol_versions` | yes | Sorted list of supported protocol versions; MUST contain `0` |
| `http` | no | Boolean (`false` when omitted); `true` opts into forwarded HTTP requests from `[webhooks]` |
| `events` | yes | Map from owned event type to Draft 2020-12 JSON Schema object or `null` |
| `filters` | no | Map from owned ingress event type to filter JSON Schema or `null` |
| `operations` | no | Array of `{name, semantics, options_schema?}` describing outbound delivery operations; every `name` MUST appear in `events` |
| `settings` | no | Array of host environment variable names the adapter expects |

Each operation's `semantics` MUST be one of `idempotent_with_key`,
`connector_deduplicated`, `at_least_once`, or `unsafe_to_retry`.

No two adapters in one workspace may own the same event type.

## 2. Framing

Once discovered, the host starts `<command...>` without `--describe`.

- All protocol messages are single-line UTF-8 JSON objects terminated by `\n`
  (NDJSON):
  - `stdin` carries **host → adapter** messages.
  - `stdout` carries **adapter → host** messages.
- `stderr` is reserved for diagnostic logs; adapters MUST NOT write protocol
  messages to `stderr` or non-protocol text to `stdout`.
- Each line MUST NOT exceed `2 MiB` (`2_097_152` bytes).
- Unknown `op` values or malformed JSON lines are protocol errors.

## 3. Adapter → Host messages

### 3.1 `publish` (ingress)

Submits one external fact for durable ingestion and routing:

```json
{"op":"publish","req":"1","event_type":"github.push","idempotency_key":"gh:deliv-1","payload":{"ref":"refs/heads/main"}}
```

- `req` (required string): caller-chosen correlation id, echoed in `ack` or `error`.
- `event_type` (required non-empty string): MUST be declared in the adapter's `--describe` `events`.
- `payload` (required JSON object): validated against the event's schema when declared.
- `idempotency_key` (optional non-empty string): deduplicates retries in `journal-v0`.

The host responds with `ack` or `error` carrying the same `req`.

### 3.2 `http_response` (optional HTTP reply)

Answers a prior host `http` frame:

```json
{"op":"http_response","req":"h-1","status":202,"headers":{"content-type":"application/json"},"body":"{\"ok\":true}"}
```

- `req` (required string): MUST match the `req` of the pending `http` frame.
- `status` (required integer `100..=599`): HTTP status code.
- `headers` (optional string-to-string map).
- `body` (optional UTF-8 string) or `body_b64` (optional standard base64 string). At most one of `body` and `body_b64` may be set; omitting both sends an empty body.

### 3.3 `heartbeat` (egress lease renewal)

Signals that an in-flight `deliver` operation is still making progress:

```json
{"op":"heartbeat","effect_key":"eff_123"}
```

### 3.4 `result` (egress completion)

Finishes a pending `deliver` operation:

```json
{"op":"result","effect_key":"eff_123","status":"completed","result":{"ts":"1700.1"}}
```

or on failure:

```json
{"op":"result","effect_key":"eff_123","status":"failed","error":"rate limited"}
```

- `effect_key` (required string): MUST match the pending `deliver` frame.
- `status` MUST be `"completed"` or `"failed"`.
- `"completed"` MAY carry a JSON object `result` (defaults to `{}`).
- `"failed"` MUST carry a non-empty string `error`.

## 4. Host → Adapter messages

### 4.1 `ack` and `error` (ingress receipts)

```json
{"op":"ack","req":"1","event_id":"evt_abc","inserted":true}
{"op":"error","req":"1","error":"payload failed schema validation"}
```

### 4.2 `http` (optional forwarded webhook)

When `[webhooks]` is configured in `ansi.toml` and the adapter declared
`"http": true`, HTTP requests to `<route_prefix>/<adapter_id>[/<subpath>]` are
forwarded as:

```json
{"op":"http","req":"h-1","method":"POST","path":"/events","query":"a=1","headers":{"x-hub-signature-256":"sha256=..."},"body_b64":"e30="}
```

- `path` is the path suffix after `<route_prefix>/<adapter_id>` (always starts with `/`).
- `headers` has lowercased header names.
- `body_b64` is standard base64 of the raw request bytes so HMAC verification matches byte-for-byte.

### 4.3 `deliver` (leased outbound effect)

```json
{"op":"deliver","effect_key":"eff_123","operation":"slack.reply","idempotency_key":"slack:evt_1","payload":{"text":"done"},"options":{"channel":"#ops"},"semantics":"idempotent_with_key"}
```

Adapters SHOULD use `idempotency_key` when calling upstream APIs.

### 4.4 `shutdown`

```json
{"op":"shutdown"}
```

Sent before process termination. Adapters SHOULD flush pending responses and
exit `0` promptly.

## 5. Supervision and failure semantics

- If an adapter process exits unexpectedly, any in-flight `deliver` tasks fail
  (honoring `unsafe_to_retry` vs retryable `DeliverySemantics` in `dispatch`),
  in-flight `http` requests receive `502 Bad Gateway`, and the host restarts the
  adapter with exponential backoff.
- Secrets declared in `[[adapters]].env` stay on the host and never enter the VM.

## 6. Conformance

`vectors/adapter/messages.json` pins valid and invalid encodings for every
`adapter-v0` message and `--describe` payload, verified by
`crates/adapter/tests/adapter.rs`.
