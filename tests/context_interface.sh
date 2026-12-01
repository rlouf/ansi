# shellcheck shell=bash
(
set -euo pipefail

context --help >/tmp/context-help 2>/tmp/context-help-err
test ! -s /tmp/context-help-err
grep -q 'Examples:' /tmp/context-help

status_out=$(context status)
printf '%s\n' "$status_out" | grep -q '^prompt: '
printf '%s\n' "$status_out" | grep -q 'OBJECT_ID'

pins_out=$(context pins)
printf '%s\n' "$pins_out" | grep -q 'harness'

# Pick a harness-pinned component and a non-pinned historical component from current.json.
context_dir=${ANSI_CONTEXT_DIR:-/context}
harness_id=$(jq -r '.pins[] | select(.created_by == "harness") | .component_object_id' "$context_dir/pins.json" | head -n 1)
hist_user_id=$(jq -r '.components[] | select(.kind == "user_message" and (.data.objective == null)) | .object_id' "$context_dir/current.json" | head -n 1)
asst_id=$(jq -r '.components[] | select(.kind == "assistant_message" and (.message.tool_calls != null)) | .object_id' "$context_dir/current.json" | head -n 1)
tool_id=$(jq -r '.components[] | select(.kind == "tool_result") | .object_id' "$context_dir/current.json" | head -n 1)

test -n "$harness_id"
test -n "$hist_user_id"
test -n "$asst_id"
test -n "$tool_id"

# Usage errors must return exit code 2.
if context unknown-subcommand >/tmp/ctx-out 2>/tmp/ctx-err; then exit 91; else test $? -eq 2; fi
if context compact >/tmp/ctx-out 2>/tmp/ctx-err; then exit 92; else test $? -eq 2; fi
if context compact "$hist_user_id" >/tmp/ctx-out 2>/tmp/ctx-err; then exit 93; else test $? -eq 2; fi
if context restore >/tmp/ctx-out 2>/tmp/ctx-err; then exit 94; else test $? -eq 2; fi

# Refusals (harness pin compact / unpin, missing object) must return exit code 3.
if context compact "$harness_id" --summary "nope" >/tmp/ctx-out 2>/tmp/ctx-err; then exit 95; else test $? -eq 3; fi
grep -qi 'harness-pinned' /tmp/ctx-err
if context unpin "$harness_id" >/tmp/ctx-out 2>/tmp/ctx-err; then exit 96; else test $? -eq 3; fi
grep -qi 'harness-pinned' /tmp/ctx-err
if context show "b3:0000000000000000000000000000000000000000000000000000000000000000" >/tmp/ctx-out 2>/tmp/ctx-err; then exit 97; else test $? -eq 3; fi

# Pin and unpin an agent-chosen component.
pin_reply=$(context pin "$hist_user_id" --reason "Keep initial request")
printf '%s\n' "$pin_reply" | jq -e --arg id "$hist_user_id" '.ok == true and .op == "pin" and .object_id == $id' >/dev/null
context pins | grep -q "$hist_user_id"

# Agent-pinned component cannot be compacted until unpinned.
if context compact "$hist_user_id" --summary "blocked" >/tmp/ctx-out 2>/tmp/ctx-err; then exit 98; else test $? -eq 3; fi
grep -qi 'pinned' /tmp/ctx-err

unpin_reply=$(context unpin "$hist_user_id")
printf '%s\n' "$unpin_reply" | jq -e --arg id "$hist_user_id" '.ok == true and .op == "unpin" and .object_id == $id' >/dev/null

# Compact an inline-summary tool exchange, inspect original via show, then compact another via stdin.
compact_reply=$(context compact "$asst_id" "$tool_id" --summary "Ran diagnostic command.")
printf '%s\n' "$compact_reply" | jq -e '.ok == true and .op == "compact"' >/dev/null
sum_id=$(printf '%s\n' "$compact_reply" | jq -er '.object_id')
test -n "$sum_id"

# Page in elided original bytes without uncompacting.
context show "$tool_id" | jq -e '.kind == "tool_result"' >/dev/null
context show "$sum_id" | jq -e '.kind == "compacted_context"' >/dev/null

# Compact historical user message using stdin (--summary -).
stdin_reply=$(printf 'Summary read from stdin' | context compact "$hist_user_id" --summary -)
stdin_sum_id=$(printf '%s\n' "$stdin_reply" | jq -er '.object_id')
test -n "$stdin_sum_id"

# Restore both compactions.
restore_reply=$(context restore "$stdin_sum_id")
printf '%s\n' "$restore_reply" | jq -e --arg id "$stdin_sum_id" '.ok == true and .op == "restore" and .object_id == $id' >/dev/null
restore_reply2=$(context restore "$sum_id")
printf '%s\n' "$restore_reply2" | jq -e --arg id "$sum_id" '.ok == true and .op == "restore" and .object_id == $id' >/dev/null
)
