#!/bin/bash
set -u
umask 077
export LC_ALL=C

usage() {
    printf '%s\n' 'usage: call [-o FILE] [--key KEY] SERVICE [JSON]'
}
fail() {
    local code=$1
    shift
    printf 'call: %s\n' "$*" >&2
    exit "$code"
}
help() {
    usage
    cat <<'HELP'

Call a filesystem service and wait for its result.

  -o, --output FILE  Atomically save a successful result; leave stdout empty.
  --key KEY         Recover the same invocation when repeated with identical input.
  -h, --help        Show this help.
  --                Treat remaining arguments as SERVICE and JSON, not options.

Options may appear before or after SERVICE and JSON. Supply one JSON value as
an argument, or omit it to read JSON from stdin. Inline JSON leaves stdin unread.
Use -- before a negative JSON number. Service-specific flags are not supported.

Successful result JSON goes unchanged to stdout; errors go to stderr.
Without --key, each call starts a fresh invocation. Failures after submission
print recovery information. Interruption stops the local wait, not remote work.

Examples:
  call /tools/web/search '{"query":"9P"}'
  call /tools/web/search --key research -o search.json <request.json
  call /tools/web/search <request.json | jq '.metadata.sources'

Exit codes: 0 success, 1 service failure, 2 invalid input or usage,
            3 I/O or submission failure, 4 cancellation or interruption.
HELP
}
output=
key=
positional=()
options=true
while [ "$#" -gt 0 ]; do
    if [ "$options" = true ]; then
        case "$1" in
            -o|--output|--key)
                [ "$#" -ge 2 ] || { usage >&2; exit 2; }
                [ -n "$2" ] || fail 2 "$1 requires a nonempty value"
                case "$1" in
                    -o|--output) output=$2 ;;
                    --key) key=$2 ;;
                esac
                shift 2
                continue ;;
            --) options=false; shift; continue ;;
            --help|-h) help; exit 0 ;;
            -*) usage >&2; fail 2 "unknown option: $1" ;;
        esac
    fi
    positional+=("$1")
    shift
done
[ "${#positional[@]}" -ge 1 ] && [ "${#positional[@]}" -le 2 ] || { usage >&2; exit 2; }
set -- "${positional[@]}"
service=${1%/}
shift
[ -n "$service" ] || fail 2 'missing service directory'
[ "$#" -gt 0 ] || [ ! -t 0 ] || fail 2 'missing JSON input'
command -v jq >/dev/null || fail 3 'jq is required'

scratch=
staged=
child=
submitted=false
invocation=
cleanup() {
    local code=$?
    trap - EXIT
    if [ -n "$child" ]; then
        kill "$child" 2>/dev/null || true
        wait "$child" 2>/dev/null || true
    fi
    [ -z "$staged" ] || rm -f -- "$staged"
    [ -z "$scratch" ] || rm -rf -- "$scratch"
    if [ "$code" -ne 0 ] && [ "$submitted" = true ]; then
        printf 'call: request key: %s\n' "$key" >&2
        [ -z "$invocation" ] || printf 'call: invocation: %s\n' "$invocation" >&2
        printf 'call: retry with the same service, key, and input to recover; remote work was not cancelled\n' >&2
    fi
    exit "$code"
}
trap cleanup EXIT
trap 'fail 4 "interrupted; stopped the local wait"' INT TERM HUP
run() {
    "$@" <&0 &
    child=$!
    wait "$child"
    local code=$?
    child=
    return "$code"
}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/ansi-call.XXXXXXXX") || fail 3 'cannot create temporary directory'
if [ "$#" -eq 1 ]; then
    printf '%s' "$1" > "$scratch/input" || fail 3 'cannot buffer input'
else
    run head -c 65537 > "$scratch/input" || fail 3 'cannot read JSON from stdin'
fi
[ "$(wc -c < "$scratch/input")" -le 65536 ] || fail 2 'request exceeds 64 KiB'
jq -e -s 'length == 1' "$scratch/input" >/dev/null || fail 2 'input must contain exactly one valid JSON value'
if [ -z "$key" ]; then
    key=$(cat /proc/sys/kernel/random/uuid) || fail 3 'cannot generate request key'
fi
[ "${#key}" -le 128 ] || fail 2 'request key exceeds 128 bytes'
jq -c -s --arg id "$key" '{id:$id,input:.[0]}' "$scratch/input" > "$scratch/frame" || fail 2 'cannot encode request'
[ "$(wc -c < "$scratch/frame")" -le 65536 ] || fail 2 'framed request exceeds 64 KiB'
if [ -n "$output" ]; then
    [ ! -d "$output" ] || fail 3 "$output: output destination is a directory"
    directory=$(dirname -- "$output")
    staged=$(mktemp "$directory/.ansi-call.XXXXXXXX") || fail 3 "$output: cannot create temporary output"
else
    staged=$scratch/result
fi
exec 3<> "$service/call" || fail 3 "$service: cannot open call"
submitted=true
run cat "$scratch/frame" >&3 || fail 3 "$service: submission failed or was rejected"
IFS= read -r invocation <&3 || fail 3 "$service: cannot read invocation receipt"
exec 3>&-
[ -n "$invocation" ] && [ "${invocation#/}" != "$invocation" ] || fail 3 "$service: invalid invocation receipt"
run cat "$invocation/result" > "$scratch/result" || fail 3 "$invocation: cannot retrieve and buffer result"
state=$(jq -er '.state | strings' "$invocation/status") || fail 3 "$invocation: cannot read terminal status"
case "$state" in
    succeeded) ;;
    failed|unknown|cancelled)
        printf 'call: %s: service outcome: %s\n' "$service" "$state" >&2
        cat "$scratch/result" >&2
        [ "$state" != cancelled ] || exit 4
        exit 1 ;;
    *) fail 3 "$invocation: unexpected terminal status: $state" ;;
esac
if [ -n "$output" ]; then
    run cat "$scratch/result" > "$staged" || fail 3 "$output: result obtained but writing temporary output failed"
    mv -fT -- "$staged" "$output" || fail 3 "$output: result obtained but atomic output replacement failed"
    staged=
else
    run cat "$staged" || fail 3 'result obtained but writing stdout failed'
fi
