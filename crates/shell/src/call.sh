#!/bin/bash
set -u
umask 077
export LC_ALL=C

service_read() {
    if [ "${ANSI_CALL_TRANSPORT:-}" = host ]; then
        ansi-fs read "$1"
    elif [ -e "$1" ]; then
        cat -- "$1"
    else
        cat -- "/agent$1"
    fi
}
usage() {
    printf '%s\n' 'usage: call [-o FILE] [--force] [--key KEY] [--no-wait] SERVICE [JSON]' '       call SERVICE --help|--schema' '       call --list' '       call status|wait|cancel INVOCATION [-o FILE] [--force]'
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
  --force           Allow atomic replacement of an existing output file.
  --no-wait         Submit and print the invocation path without waiting.
  --schema          Print the service input schema without submitting.
  --list            List the available service paths.
  --key KEY         Recover the same invocation when repeated with identical input.
  -h, --help        Show command help, or service help when SERVICE is supplied.
  --                Treat remaining arguments as SERVICE and JSON, not options.

Options may appear before or after SERVICE and JSON. Supply one JSON value as
an argument, or omit it to read JSON from stdin. Inline JSON leaves stdin unread.
Use -- before a negative JSON number. Service-specific flags are not supported.

Relative service names resolve under /tools. Absolute paths are also accepted.
status prints invocation status JSON; wait delivers its result; cancel requests
remote cancellation. --no-wait prints only the invocation path to stdout.
-o refuses existing destinations unless --force is supplied. Successful saves
are reported on stderr only when stderr is a terminal.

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
force=false
no_wait=false
discovery=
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
            --help|-h) discovery=help; shift; continue ;;
            --schema) discovery=input.schema.json; shift; continue ;;
            --list) discovery=list; shift; continue ;;
            --force) force=true; shift; continue ;;
            --no-wait) no_wait=true; shift; continue ;;
            -*) usage >&2; fail 2 "unknown option: $1" ;;
        esac
    fi
    positional+=("$1")
    shift
done
if [ "$discovery" = list ]; then
    [ "${#positional[@]}" -eq 0 ] && [ -z "$output" ] && [ -z "$key" ] && [ "$no_wait" = false ] && [ "$force" = false ] || fail 2 'list does not accept execution options'
    if [ "${ANSI_CALL_TRANSPORT:-}" = host ]; then ansi-fs list; else
        for path in /tools/*/*; do
            [ -e "$path" ] || continue
            if [ -d "$path" ]; then
                [ -e "$path/call" ] || continue
                [ "$(cat "$path/input.schema.json")" != false ] || continue
                printf '%s\n' "$path"
            elif [ -x "$path" ]; then
                printf '%s\n' "$path"
            fi
        done
    fi
    exit $?
fi
if [ "${#positional[@]}" -eq 0 ] && [ "$discovery" = help ]; then
    help
    exit 0
fi
[ "${#positional[@]}" -ge 1 ] && [ "${#positional[@]}" -le 2 ] || { usage >&2; exit 2; }
set -- "${positional[@]}"
action=call
case "$1" in
    status|wait|cancel) action=$1; shift ;;
esac
[ "$#" -gt 0 ] || fail 2 'missing service or invocation path'
service=${1%/}
shift
[ -n "$service" ] || fail 2 'missing service directory'
if [ "$action" = call ]; then
    case "$service" in /*) ;; *) service=/tools/$service ;; esac
else
    [ "$#" -eq 0 ] && [ -z "$key" ] && [ "$no_wait" = false ] && [ -z "$discovery" ] || fail 2 'invalid invocation command options'
    case "$service" in /*) ;; *) fail 2 'expected an absolute invocation path' ;; esac
fi
if [ -n "$discovery" ]; then
    [ "$#" -eq 0 ] && [ -z "$output" ] && [ -z "$key" ] && [ "$force" = false ] && [ "$no_wait" = false ] || fail 2 'discovery does not accept input or execution options'
    if [ "${ANSI_CALL_TRANSPORT:-}" != host ] && [ -f "$service" ] && [ ! -d "$service" ]; then
        action_dir="/agent/.actions/${service#/tools/}"
        if [ "$discovery" = input.schema.json ]; then
            jq -c '.input_schema' "$action_dir/action.json" || fail 3 "$service: cannot read action schema"
        else
            /run/ansi-invoke "$service" --ansi-help || fail 3 "$service: cannot read help"
        fi
    else
        service_read "$service/$discovery" || fail 3 "$service: cannot read $discovery"
    fi
    exit 0
fi
[ "$force" = false ] || [ -n "$output" ] || fail 2 '--force requires --output'
[ "$no_wait" = false ] || [ -z "$output" ] || fail 2 '--no-wait cannot be combined with --output'
case "$action" in
    status|cancel)
        [ -z "$output" ] || fail 2 "$action does not accept --output"
        if [ "$action" = status ]; then
            service_read "$service/status" || fail 3 "$service: cannot read status"
        else
            if [ "${ANSI_CALL_TRANSPORT:-}" = host ]; then
                ansi-fs write "$service/ctl" $'cancel\n'
            elif [ -e "$service/ctl" ]; then
                printf 'cancel\n' > "$service/ctl"
            else
                printf 'cancel\n' > "/agent$service/ctl"
            fi || fail 3 "$service: cannot request cancellation"
        fi
        exit 0 ;;
esac
command -v jq >/dev/null || fail 3 'jq is required'

scratch=
staged=
child=
submitted=false
invocation=
[ "$action" != wait ] || invocation=$service
cleanup() {
    local code=$?
    trap - EXIT
    if [ -n "$child" ]; then
        kill "$child" 2>/dev/null || true
        wait "$child" 2>/dev/null || true
    fi
    [ -z "$staged" ] || rm -f -- "$staged"
    [ -z "$scratch" ] || rm -rf -- "$scratch"
    if [ "$code" -ne 0 ] && [ "$action" = wait ]; then
        printf 'call: invocation: %s; retry call wait with this path to recover\n' "$invocation" >&2
    fi
    if [ "$code" -ne 0 ] && [ "$submitted" = true ]; then
        printf 'call: request key: %s\n' "$key" >&2
        [ -z "$invocation" ] || printf 'call: invocation: %s\n' "$invocation" >&2
        printf 'call: recover with the same service, key, and input; local interruption does not cancel remote work\n' >&2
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
if [ "$action" = call ]; then
    [ "$#" -gt 0 ] || [ ! -t 0 ] || fail 2 'missing JSON input'
    if [ "$#" -eq 1 ]; then
        printf '%s' "$1" > "$scratch/input" || fail 3 'cannot buffer input'
    else
        run head -c 65537 > "$scratch/input" || fail 3 'cannot read JSON from stdin'
    fi
    [ "$(wc -c < "$scratch/input")" -le 65536 ] || fail 2 'request exceeds 64 KiB'
    jq -e -s 'length == 1' "$scratch/input" >/dev/null || fail 2 'input must contain exactly one valid JSON value'
    if [ -z "$key" ]; then
        if [ "${ANSI_CALL_TRANSPORT:-}" = host ]; then key=$(ansi-fs key); else key=$(cat /proc/sys/kernel/random/uuid); fi || fail 3 'cannot generate request key'
    fi
    [ "${#key}" -le 128 ] || fail 2 'request key exceeds 128 bytes'
    jq -c -s --arg id "$key" '{id:$id,input:.[0]}' "$scratch/input" > "$scratch/frame" || fail 2 'cannot encode request'
    [ "$(wc -c < "$scratch/frame")" -le 65536 ] || fail 2 'framed request exceeds 64 KiB'
fi
if [ -n "$output" ]; then
    if [ "$force" = false ] && { [ -e "$output" ] || [ -L "$output" ]; }; then
        fail 3 "$output: already exists; use --force to replace it"
    fi
    [ ! -d "$output" ] || fail 3 "$output: output destination is a directory"
    directory=$(dirname -- "$output")
    staged=$(mktemp "$directory/.ansi-call.XXXXXXXX") || fail 3 "$output: cannot create temporary output"
else
    staged=$scratch/result
fi
if [ "$action" = call ]; then
    if [ "${ANSI_CALL_TRANSPORT:-}" = host ]; then
        submitted=true
        invocation=$(ansi-fs submit "$service" "$(cat "$scratch/frame")"$'\n') || fail 3 "$service: submission failed"
    elif [ -f "$service" ] && [ ! -d "$service" ]; then
        action_call="/agent/.actions/${service#/tools/}/call"
        exec 3<> "$action_call" || fail 3 "$service: cannot open action call"
        submitted=true
        run cat "$scratch/frame" >&3 || fail 3 "$service: submission failed"
        IFS= read -r reply <&3 || fail 3 "$service: cannot read action reply"
        exec 3>&-
        if [ "$(printf '%s\n' "$reply" | jq -r '.ok')" != true ]; then
            msg=$(printf '%s\n' "$reply" | jq -r '.error.message // "action refused"')
            fail 3 "$service: $msg"
        fi
        mode=$(printf '%s\n' "$reply" | jq -r '.mode')
        if [ "$mode" = sync ] || [ "$mode" = staged ]; then
            printf '%s\n' "$reply" | jq -c '.result' > "$scratch/result"
            if [ -n "$output" ]; then
                run cat "$scratch/result" > "$staged" || fail 3 "$output: cannot write output"
                if [ "$force" = true ]; then mv -fT -- "$staged" "$output"; else ln -T -- "$staged" "$output" && rm -f -- "$staged"; fi || fail 3 "$output: cannot publish output"
                staged=
            else
                cat "$scratch/result"
            fi
            exit 0
        fi
        invocation=$(printf '%s\n' "$reply" | jq -r '.resource_path')
    else
    exec 3<> "$service/call" || fail 3 "$service: cannot open call"
    submitted=true
    run cat "$scratch/frame" >&3 || fail 3 "$service: submission failed or was rejected; inspect call $service --schema for accepted fields"
    IFS= read -r invocation <&3 || fail 3 "$service: cannot read invocation receipt"
    exec 3>&-
    fi
    [ -n "$invocation" ] && [ "${invocation#/}" != "$invocation" ] || fail 3 "$service: invalid invocation receipt"
    if [ "$no_wait" = true ]; then
        printf '%s\n' "$invocation" || fail 3 'submitted but cannot write invocation path'
        exit 0
    fi
else
    invocation=$service
fi
run service_read "$invocation/result" > "$scratch/result" || fail 3 "$invocation: cannot retrieve and buffer result"
state=$(service_read "$invocation/status" | jq -er '.state | strings') || fail 3 "$invocation: cannot read terminal status"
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
    if [ "${ANSI_CALL_TRANSPORT:-}" = host ]; then
        ansi-fs publish "$staged" "$output" "$force" || fail 3 "$output: result obtained but atomic output publication failed"
    elif [ "$force" = true ]; then
        mv -fT -- "$staged" "$output" || fail 3 "$output: result obtained but atomic output replacement failed"
    else
        # A hard link publishes the complete file atomically and fails on EEXIST.
        ln -T -- "$staged" "$output" || fail 3 "$output: result obtained but cannot publish without overwriting"
        rm -f -- "$staged"
    fi
    [ ! -t 2 ] || printf 'Saved result to %s\n' "$output" >&2
    staged=
else
    run cat "$staged" || fail 3 'result obtained but writing stdout failed'
fi
