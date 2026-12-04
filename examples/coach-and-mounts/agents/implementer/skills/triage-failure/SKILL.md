---
name: triage-failure
description: Steps for isolating flaky or multi-layer test failures before editing code.
---
# Failure Triage

1. Re-run the single failing test in isolation to distinguish deterministic bugs
   from ordering or shared-state issues.
2. Capture the exact assertion diff and check whether the contract changed or
   the implementation regressed.
3. Prefer adding a minimal unit regression test beside the fix rather than
   loosening existing assertions.
