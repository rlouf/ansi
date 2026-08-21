# ANSI effect journal v1

Reads are repeatable observations and do not require an effect lifecycle.
Mutating actions and arbitrary capabilities use a stable `EffectId` and the
ordered lifecycle:

```text
planned -> started -> completed
                   -> failed
                   -> ambiguous
```

`planned` describes the exact authorized operation and retry policy. `started`
must commit before external execution begins. `completed` links authoritative
observations; `failed` records a known failure; `ambiguous` means recovery found
a start without a terminal fact.

Revision-bound writes and edits are content-idempotent. Bash is unsafe to retry
by default. Extension capabilities declare their policy. ANSI never claims
exactly-once external execution and never automatically retries an unsafe or
ambiguous effect.
