#!/usr/bin/env sh
# Zero-dependency POSIX shell reference adapter for ansi (adapter-v0).
#
# Demonstrates that any executable speaking newline-delimited JSON on
# stdin/stdout integrates directly with ansi without any SDK or runtime.

set -eu

if [ "${1:-}" = "--describe" ]; then
    printf '%s\n' '{"id":"echo","protocol_versions":[0],"events":{"echo.deliver":null},"operations":[{"name":"echo.deliver","semantics":"idempotent_with_key"}]}'
    exit 0
fi

while IFS= read -r line; do
    case "$line" in
        *'"op":"shutdown"'*)
            exit 0
            ;;
        *'"op":"deliver"'*)
            effect_key=$(printf '%s\n' "$line" | sed -n 's/.*"effect_key":"\([^"]*\)".*/\1/p')
            if [ -n "$effect_key" ]; then
                printf '{"op":"result","effect_key":"%s","status":"completed","result":{"echoed":true}}\n' "$effect_key"
            fi
            ;;
    esac
done
