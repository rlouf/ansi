#!/usr/bin/env bash
# Model-checks the ansi-dispatch concurrency protocol (Dispatch.tla) with TLC.
#
# Usage: verification/tla/check.sh [--quick | --deep] [config ...]
#   (default)  every config below except MC_safety_deep (about 10 minutes)
#   --quick    only the configs that finish in well under a minute
#   --deep     every config, including MC_safety_deep (about 20 minutes)
#   config ... run just these configs (names without .cfg)
#
# Each config has an expected outcome.  "pass" configs must finish with no
# error.  "violates:<Property>" configs reproduce a known defect of the Rust
# code (see README) and must still report exactly that property; once the
# code is fixed, flip their expectation to "pass".  The script exits
# non-zero on any unexpected outcome.
#
# TLA2TOOLS_JAR overrides the jar; otherwise it is downloaded once into
# verification/tla/.tools/ (gitignored).
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tools="$here/.tools"
jar="${TLA2TOOLS_JAR:-$tools/tla2tools.jar}"
url="${TLA2TOOLS_URL:-https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar}"
workers="${TLC_WORKERS:-4}"
heap="${TLC_HEAP:-8g}"

if [[ ! -f "$jar" ]]; then
    mkdir -p "$tools"
    echo "downloading tla2tools.jar from $url"
    curl -fsSL --retry 3 -o "$jar.tmp" "$url"
    mv "$jar.tmp" "$jar"
fi

# name|expectation|tier
configs=(
    "MC_safety|pass|quick"
    "MC_routing|pass|quick"
    "MC_waits|pass|quick"
    "MC_waits_cancel|pass|quick"
    "MC_live_api|pass|default"
    "MC_safety_deep|pass|deep"
    "MC_attempt_bound|violates:AttemptBound|quick"
    "MC_orphan_attempt|violates:SingleRunningAttempt|quick"
    "MC_terminal_orphan|violates:TerminalNoRunningAttempt|quick"
    "MC_host_orphan|violates:TerminalNoRunningAttempt|quick"
    "MC_live_host|violates:EventuallyTerminal|quick"
    "MC_strict_transitions|violates:StrictQueueTransitions|quick"
)

tier="default"
selected=()
for arg in "$@"; do
    case "$arg" in
        --quick) tier="quick" ;;
        --deep) tier="deep" ;;
        -h|--help) sed -n '2,19p' "$0"; exit 0 ;;
        *) selected+=("$arg") ;;
    esac
done

wanted() {
    local name="$1" t="$2"
    if ((${#selected[@]})); then
        local s
        for s in "${selected[@]}"; do [[ "$s" == "$name" ]] && return 0; done
        return 1
    fi
    case "$tier" in
        quick) [[ "$t" == quick ]] ;;
        default) [[ "$t" != deep ]] ;;
        deep) true ;;
    esac
}

cd "$here"
java -cp "$jar" tla2sany.SANY MC.tla > /dev/null || {
    java -cp "$jar" tla2sany.SANY MC.tla
    exit 1
}

meta="$(mktemp -d)"
trap 'rm -rf "$meta"' EXIT
failures=0
for entry in "${configs[@]}"; do
    IFS='|' read -r name expect t <<< "$entry"
    wanted "$name" "$t" || continue
    log="$meta/$name.log"
    echo "=== $name (expect $expect)"
    set +e
    java -XX:+UseParallelGC -Xmx"$heap" -cp "$jar" tlc2.TLC \
        -workers "$workers" -deadlock -cleanup -noGenerateSpecTE -metadir "$meta/$name" \
        -config "$name.cfg" MC.tla > "$log" 2>&1
    status=$?
    set -e
    grep -E '^(Error:|Model checking completed|[0-9,]+ states generated|The depth|Finished in)' "$log" | sed 's/^/    /'
    if [[ "$expect" == pass ]]; then
        if [[ $status -ne 0 ]] || ! grep -q '^Model checking completed. No error has been found.' "$log"; then
            echo "FAIL: $name reported an error (log: $log)"
            sed -n '/^Error:/,$p' "$log" | head -80
            failures=$((failures + 1))
            trap - EXIT
        fi
    else
        prop="${expect#violates:}"
        if grep -qE "^Error: (Invariant|Action property|Temporal property) $prop (is|was) violated" "$log"; then
            echo "    known defect reproduced: $prop"
        else
            echo "FAIL: $name no longer violates $prop (fixed? update the expectation) (log: $log)"
            failures=$((failures + 1))
            trap - EXIT
        fi
    fi
done

if ((failures)); then
    echo "$failures config(s) had unexpected results"
    exit 1
fi
echo "all selected configs behaved as expected"
