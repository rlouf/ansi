#!/usr/bin/env bash
# Runs what .github/workflows/ci.yml runs, on this machine: the lint job,
# then the tests. Pass --quick to stop after the lint job. It exists so a
# change can be checked the same way when hosted CI is unavailable; keep the
# two in step.
set -euo pipefail

cd "$(dirname "$0")/.."
export CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-always}"
export CARGO_INCREMENTAL=0
export RUSTFLAGS="${RUSTFLAGS:--D warnings}"

step() {
    printf '\n==> %s\n' "$1"
}

step "Format"
cargo fmt --all -- --check
step "Clippy"
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
step "Headless library, without the terminal frontend"
cargo check --lib --no-default-features --locked
step "Documentation"
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
step "ShellCheck"
git ls-files -z '*.sh' '*.bash' | xargs -0 shellcheck --severity=warning

if [ "${1:-}" = "--quick" ]; then
    exit 0
fi

step "Tests"
cargo test --workspace --all-targets --locked
step "VM setup and retry behavior"
python3 tests/vm_setup.py
step "Doctests"
cargo test --workspace --doc --locked
