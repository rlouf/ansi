# ansi-worktree

`ansi-worktree` isolates agent filesystem work in Git worktrees and separates
**write-scope enforcement** (`WriteScope`) from **how completed work lands**
(`LandingPolicy`).

It owns three closely related surfaces:

- [`StagedWorkspace`] (backed by vendored `stagefs`) — CoW-clones any workspace
  (Git or non-Git) into isolated `orig/` + `work/` trees, computes BLAKE3
  content-addressed [`Changeset`]s, enforces [`WriteScope`], supports
  `assert_read` premises and `merge_preview` → `commit_previewed` verification,
  and lands via WAL-backed three-way merge (`Apply`), retained review
  (`Staged`), or exported Git commits/branches (`GitCommit` / `GitBranch`).
- [`ChildWorkspace`] — snapshots the invoking tree (including dirty edits and
  non-ignored untracked files without mutating the parent index) for delegated
  child sessions whose branches stay retained for review.
- [`IsolatedWorktree`] — low-level Git worktree squash, cherry-pick, branch
  push, conflict preservation, and post-crash [`recover_landing`] used by
  Git-based landing policies.

Nothing in this crate touches SQLite, 9P, models, or the runtime actor.

## Test

```sh
cargo test -p ansi-worktree
```
