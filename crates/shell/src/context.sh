#!/bin/bash
set -u
umask 077
export LC_ALL=C

context_dir=${ANSI_CONTEXT_DIR:-/context}

usage() {
    printf '%s\n' \
        'usage: context status' \
        '       context pins' \
        '       context show <object_id>' \
        '       context compact <id>... --summary TEXT|-' \
        '       context restore <object_id>' \
        '       context pin <object_id> [--reason TEXT]' \
        '       context unpin <object_id>' \
        '       context --help'
}

fail() {
    local code=$1
    shift
    printf 'context: %s\n' "$*" >&2
    exit "$code"
}

help() {
    usage
    cat <<'HELP'

Inspect and manage this session's working memory through /context/.

  status                                    List prepared prompt components, ~tokens, pins, and previews.
  pins                                      List active harness and agent-authored pins.
  show <object_id>                          Print /context/objects/<object_id> (immutable trace JSON).
  compact <id>... --summary TEXT|-          Compact completed non-pinned components into a derived summary.
                                            Each <id> may be a 0-based index (3), inclusive range (2..6),
                                            unique b3: prefix, or full b3:... object_id.
                                            Pass --summary - to read the summary text from stdin.
  restore <object_id>                       Uncompact a derived compaction by its b3:... object_id or unique prefix.
  pin <id> [--reason TEXT]                  Pin a component (index, prefix, or object_id) against automatic trimming or eviction.
  unpin <id>                                Remove an agent-authored pin (harness pins cannot be unpinned).
  -h, --help                                Show this help message.

All commands speak directly to /context/current.json, /context/pins.json,
/context/objects/<id>, and /context/ctl. Raw jq and direct JSONL writes to
/context/ctl remain supported; read /context/help for the wire contract.

Examples:
  context status
  context show b3:0123...
  context compact b3:aaa... b3:bbb... --summary "Checked build logs; all 12 tests passed."
  printf 'Summary from stdin\n' | context compact b3:aaa... --summary -
  context pin b3:ccc... --reason "Keep key schema"
  context unpin b3:ccc...
  context restore b3:sum...

Exit codes: 0 success, 2 invalid usage or input, 3 I/O or /context/ctl refusal.
HELP
}

require_jq() {
    command -v jq >/dev/null || fail 3 'jq is required'
}

send_ctl() {
    local frame=$1
    local ctl="$context_dir/ctl"
    if [ "${#frame}" -ge 65536 ]; then
        fail 2 'control command exceeds 64 KiB'
    fi
    exec 3<> "$ctl" || fail 3 "$ctl: cannot open"
    if ! printf '%s\n' "$frame" >&3 2>/dev/null; then
        local reason=
        IFS= read -r reason <&3 2>/dev/null || true
        exec 3>&-
        if [ -n "$reason" ]; then
            fail 3 "$reason"
        fi
        fail 3 "$ctl: command refused"
    fi
    local reply=
    if ! IFS= read -r reply <&3; then
        exec 3>&-
        fail 3 "$ctl: cannot read reply"
    fi
    exec 3>&-
    if ! printf '%s\n' "$reply" | jq -e 'type == "object" and .ok == true' >/dev/null 2>&1; then
        local reason
        reason=$(printf '%s\n' "$reply" | jq -r 'if type == "object" and (.error | type == "string") then .error else empty end' 2>/dev/null || true)
        fail 3 "${reason:-$reply}"
    fi
    printf '%s\n' "$reply"
}

cmd_status() {
    [ "$#" -eq 0 ] || fail 2 'status takes no arguments'
    require_jq
    local current="$context_dir/current.json"
    local pins="$context_dir/pins.json"
    [ -r "$current" ] || fail 3 "$current: cannot read"
    [ -r "$pins" ] || fail 3 "$pins: cannot read"
    jq -r --slurpfile pins "$pins" '
        if .status != "prepared" then
            "status: \(.status // "unknown")"
        else
            ($pins[0].pins // [] | map({key: .component_object_id, value: .created_by}) | from_entries) as $pinmap |
            "prompt: \(.prompt_object_id)  est_tokens: \(.tokens.estimated_input // "unknown")  compactions: \((.compactions // []) | length)",
            "IDX\tOBJECT_ID\tKIND\t~TOK\tPIN\tPREVIEW",
            ((.components // []) | to_entries[] |
                (.value.index // .key | tostring) as $idx |
                (.value.object_id // "-") as $id |
                (.value.kind // "-") as $kind |
                ((.value.estimated_tokens // 0) | tostring) as $tok |
                ($pinmap[$id] // "-") as $pin |
                ((.value.message.content // .value.data.summary // .value.data.content // .value.representation // "")
                    | tostring
                    | gsub("[\r\n\t]+"; " ")
                    | if length > 72 then .[0:69] + "..." else . end
                ) as $preview |
                "\($idx)\t\($id)\t\($kind)\t\($tok)\t\($pin)\t\($preview)"
            )
        end
    ' "$current" || fail 3 'cannot format context status'
}

cmd_pins() {
    [ "$#" -eq 0 ] || fail 2 'pins takes no arguments'
    require_jq
    local pins="$context_dir/pins.json"
    [ -r "$pins" ] || fail 3 "$pins: cannot read"
    jq -r '
        if .status != "prepared" then
            "status: \(.status // "unknown")"
        else
            "OBJECT_ID\tCREATED_BY\tSCOPE\tKIND\tREASON",
            ((.pins // [])[] |
                "\(.component_object_id // "-")\t\(.created_by // "-")\t\(.scope // "-")\t\(.kind // "-")\t\(.reason // "-")"
            )
        end
    ' "$pins" || fail 3 'cannot format context pins'
}

cmd_show() {
    [ "$#" -eq 1 ] || fail 2 'usage: context show <object_id>'
    local id=$1
    [ -n "$id" ] || fail 2 'object_id must not be empty'
    case "$id" in
        */*|.|..) fail 2 "invalid object_id: $id" ;;
    esac
    local path="$context_dir/objects/$id"
    cat -- "$path" || fail 3 "$path: cannot read object"
}

cmd_compact() {
    require_jq
    local summary=
    local has_summary=false
    local options=true
    local ids=()
    while [ "$#" -gt 0 ]; do
        if [ "$options" = true ]; then
            case "$1" in
                --summary)
                    [ "$#" -ge 2 ] || fail 2 '--summary requires a value'
                    summary=$2
                    has_summary=true
                    shift 2
                    continue ;;
                --)
                    options=false
                    shift
                    continue ;;
                -h|--help)
                    help
                    exit 0 ;;
                -*)
                    fail 2 "unknown option for compact: $1" ;;
            esac
        fi
        ids+=("$1")
        shift
    done
    [ "${#ids[@]}" -gt 0 ] || fail 2 'compact requires at least one component object_id'
    [ "$has_summary" = true ] || fail 2 'compact requires --summary TEXT or --summary -'
    if [ "$summary" = "-" ]; then
        summary=$(cat) || fail 3 'cannot read summary from stdin'
    fi
    [ -n "$summary" ] || fail 2 'compact summary must not be empty'
    local frame
    frame=$(jq -cn --arg summary "$summary" '{op:"compact",components:$ARGS.positional,summary:$summary}' --args "${ids[@]}") \
        || fail 2 'cannot encode compact request'
    send_ctl "$frame"
}

cmd_restore() {
    require_jq
    [ "$#" -eq 1 ] || fail 2 'usage: context restore <object_id>'
    local id=$1
    [ -n "$id" ] || fail 2 'object_id must not be empty'
    local frame
    frame=$(jq -cn --arg id "$id" '{op:"restore",object_id:$id}') || fail 2 'cannot encode restore request'
    send_ctl "$frame"
}

cmd_pin() {
    require_jq
    local reason=
    local has_reason=false
    local options=true
    local positional=()
    while [ "$#" -gt 0 ]; do
        if [ "$options" = true ]; then
            case "$1" in
                --reason)
                    [ "$#" -ge 2 ] || fail 2 '--reason requires a value'
                    reason=$2
                    has_reason=true
                    shift 2
                    continue ;;
                --)
                    options=false
                    shift
                    continue ;;
                -h|--help)
                    help
                    exit 0 ;;
                -*)
                    fail 2 "unknown option for pin: $1" ;;
            esac
        fi
        positional+=("$1")
        shift
    done
    [ "${#positional[@]}" -eq 1 ] || fail 2 'usage: context pin <object_id> [--reason TEXT]'
    local id=${positional[0]}
    [ -n "$id" ] || fail 2 'object_id must not be empty'
    local frame
    if [ "$has_reason" = true ]; then
        frame=$(jq -cn --arg id "$id" --arg reason "$reason" '{op:"pin",object_id:$id,reason:$reason}') \
            || fail 2 'cannot encode pin request'
    else
        frame=$(jq -cn --arg id "$id" '{op:"pin",object_id:$id}') \
            || fail 2 'cannot encode pin request'
    fi
    send_ctl "$frame"
}

cmd_unpin() {
    require_jq
    [ "$#" -eq 1 ] || fail 2 'usage: context unpin <object_id>'
    local id=$1
    [ -n "$id" ] || fail 2 'object_id must not be empty'
    local frame
    frame=$(jq -cn --arg id "$id" '{op:"unpin",object_id:$id}') || fail 2 'cannot encode unpin request'
    send_ctl "$frame"
}

[ "$#" -gt 0 ] || { usage >&2; exit 2; }
subcommand=$1
shift
case "$subcommand" in
    -h|--help|help)
        help
        exit 0 ;;
    status) cmd_status "$@" ;;
    pins) cmd_pins "$@" ;;
    show) cmd_show "$@" ;;
    compact) cmd_compact "$@" ;;
    restore) cmd_restore "$@" ;;
    pin) cmd_pin "$@" ;;
    unpin) cmd_unpin "$@" ;;
    *)
        usage >&2
        fail 2 "unknown subcommand: $subcommand" ;;
esac
