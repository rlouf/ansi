---
name: safe-refactor
description: Checklist for incremental, test-backed refactoring without behavior drift.
---
# Safe Refactoring Checklist

1. **Establish a baseline.** Run the relevant test suite before editing any code
   so you know what already passes.
2. **Separate cleanup from behavior changes.** Keep pure structural refactors
   distinct from functional fixes.
3. **Preserve public contracts.** Check serialized formats, CLI flags, error
   variants, and doc examples before renaming or removing symbols.
4. **Verify edge cases.** Add or extend unit tests for any subtle branch you
   touched, then re-run formatting, lints, and tests.
