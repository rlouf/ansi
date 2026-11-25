# ansi-worktree

`ansi-worktree` isolates agent filesystem work in Git worktrees and separates
**write-scope enforcement** (`WriteScope`) from **how completed work lands**
(`LandingPolicy`).

It owns two closely related surfaces:

- [`ChildWorkspace`] — snapshots the invoking tree (including dirty edits and
  non-ignored untracked files without mutating the parent index) for delegated
  child sessions whose branches stay retained for review.
- [`IsolatedWorktree`] — prepares a clean worktree from a target branch, checks
  every changed or untracked path against a [`WriteScope`], squashes edits into
  one commit with an `Ansi-Delivery` recovery trailer, lands the result under a
  [`LandingPolicy`] (`KeepWorktree`, `Commit`, or `Branch`), preserves the
  worktree on merge conflict, and detects already-landed commits after a crash
  via [`recover_landing`].

Nothing in this crate touches SQLite, 9P, models, or the runtime actor.

## Test

```sh
cargo test -p ansi-worktree
```
