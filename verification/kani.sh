#!/usr/bin/env bash
# Runs every Kani proof harness in the workspace.
#
# Harnesses live beside the code they prove, in `proofs.rs` modules compiled
# only under `cfg(kani)`, so ordinary builds and tests never see them.
# Install Kani once with `cargo install --locked kani-verifier && cargo kani setup`.
#
# Usage: verification/kani.sh [crate ...]   (default: every crate with proofs)
set -euo pipefail

cd "$(dirname "$0")/.."

crates=("$@")
if [ ${#crates[@]} -eq 0 ]; then
  crates=(ansi-substrate ansi-journal ansi-dispatch ansi-ninep)
fi

status=0
for crate in "${crates[@]}"; do
  echo "== $crate"
  # Stubbing replaces BLAKE3 and powf where a proof does not depend on them;
  # each stub says why beside its harness.
  if ! cargo kani -p "$crate" -Z stubbing --output-format terse; then
    status=1
  fi
done
exit $status
