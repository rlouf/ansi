# Provenance and reliability implementation plan

ANSI will adopt Zeta's provenance and failure semantics without expanding into
ambient-agent orchestration.

## Naming

- `ModelInvocation` is the provider-neutral collection of everything supplied
  to a model attempt.
- `ProviderRequest` is the exact provider-specific payload produced from an
  invocation.
- `InvocationId` and `EffectId` are stable typed identifiers.
- `%context` previews the next invocation; `%request` inspects a request that
  was actually sent.
- `TurnInvocation -> TurnResult` is the transport-neutral execution boundary.

## Work

- [ ] Introduce pre-dispatch `ModelInvocation` and exact `ProviderRequest`
  artifacts.
- [ ] Persist every provider attempt, including failures and cancellations,
  and link its response or error to the invocation.
- [ ] Add `%request`, `%request N`, and `%request diff A B` while retaining
  `%context` for previews.
- [ ] Journal mutating effects as
  `planned -> started -> completed/failed/ambiguous` with explicit retry
  policies.
- [ ] Specify the CAS, session journal, model invocation, and effect journal;
  add golden compatibility vectors.
- [ ] Add `ansi store verify` and `ansi store rebuild`; rebuilding may replace
  derived indexes and catalogs but must not rewrite canonical history.
- [ ] Extract a serializable `TurnInvocation -> TurnResult` boundary without
  adding a second runtime.
- [ ] Add provenance-preserving context transforms that link replacements to
  their original components rather than rewriting conversation history.

## Retry semantics

- Reads are repeatable and do not need durable effect records.
- Revision-bound writes and edits are content-idempotent.
- Bash is unsafe to retry by default.
- Custom capabilities declare their retry policy.
- A started effect without a terminal event becomes ambiguous during recovery
  and is never retried automatically when unsafe.

## Deferred

Request replay remains out of scope until verification, provider replay, and
effect replay have separate commands and safety contracts. The default must
never repeat external effects.

## Acceptance criteria

- Every provider attempt has a hash-verifiable request artifact before
  dispatch.
- Failed and cancelled attempts remain inspectable.
- No mutating effect starts before its planned and started records are
  committed.
- Recovery exposes ambiguous effects without retrying them.
- Store verification detects corrupt hashes, links, derivations, event order,
  branch heads, and projections.
- Store rebuilding changes only derived state.
- Compaction preserves links to every replaced source component.
- Formatting, Clippy, executable tests, and doctests pass after every phase.
