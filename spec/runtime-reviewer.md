# Runtime reviewer

The manual agent in [agents/runtime-reviewer.md](../agents/runtime-reviewer.md)
reviews scheduling, delegation, cancellation, recovery, and runtime query costs.
It produces a Markdown report without changing source code.

## Run a review

From the ANSI repository, choose two committed revisions. This example reviews
the latest commit; replace the refs to select another range:

```bash
base=$(git rev-parse --verify 'HEAD~1^{commit}') &&
head=$(git rev-parse --verify 'HEAD^{commit}') &&
review="runtime-$(date -u +%Y%m%dT%H%M%SZ)-$(uuidgen)" &&
target/debug/ansi --agent runtime-reviewer --name "$review" \
  "Review base $base against head $head. Review ID: $review. Session name: $review."
```

Use a configured model, or add `--model PROFILE`. The foreground command displays
progress. The agent extracts HEAD into a temporary snapshot, excluding concurrent
working-tree edits. The agent definition comes from the invocation workspace,
so it can review revisions predating its introduction.

Check that the definition loads without starting a model review:

```bash
target/debug/ansi agents --json
```

## Read the result

Open `reports/runtime/<review-id>.md` in your editor. Reports include revision
hashes, findings, evidence, checks, limitations, and an outcome even for a clean
review. Reports are local generated artifacts, ignored by Git.

To discuss the result in its original session:

```bash
target/debug/ansi attach "$review"
```

A missing report is not a clean result: the run may be active or may have failed
before publication. Inspect it with `ansi sessions show "$review"`. There is no
external failure reporter, index, schedule, or commit watcher yet.

## First-version limits

Review-only behavior is an agent instruction, not an enforced filesystem
permission boundary. The agent may write reports and temporary reproductions.
Checks run against an extracted snapshot, without automatic dependency
installation. Git-dependent tests or submodules may require a later isolated
worktree runner.

Before automating, manually review a known change and assess the evidence and
usefulness of the report. Manifest validation alone does not establish review
quality or verify the model's adherence to these instructions.
