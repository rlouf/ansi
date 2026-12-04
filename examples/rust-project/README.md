# Sandboxed Rust Project with Guardrails

A commit-safe starter layout for a Rust repository:

- **`ansi.toml`** pins a `rust:1-slim` micro-VM image with `ripgrep`, `jq`, and
  native build libraries, bakes in `claude` and `codex` for `ansi run`, and
  declares a commit-safe model profile referencing `ANTHROPIC_API_KEY`.
- **`agents/coder/`** is a directory-backed agent with two Git-style hooks:
  - `hooks/pre-command` blocks destructive git commands (`git reset --hard`,
    force pushes) before they run.
  - `hooks/pre-finish` runs `cargo test --quiet` in `/workspace` before
    accepting a final answer, feeding any test failure back to the model.
- **`skills/safe-refactor/SKILL.md`** is a reusable checklist mounted at
  `/skills/safe-refactor/SKILL.md` inside the VM.

## Usage

```sh
# Copy these files into your Rust repository, then check the workspace:
ansi doctor
ansi agents

# Run the guarded coder agent on a task:
ansi --agent coder 'Refactor the config parser to eliminate duplicate branches'

# Or run Claude Code / Codex inside the same Rust micro-VM:
ansi run claude
ansi run codex
```
