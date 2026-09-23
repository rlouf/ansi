# shellcheck shell=bash
(
set -e
call --list | grep -Fx /tools/test/echo
call test/echo --help > /tmp/service-help
cmp /tmp/service-help /tools/test/echo/help
call test/echo --schema > /tmp/service-schema
cmp /tmp/service-schema /tools/test/echo/input.schema.json
invocation=$(call --no-wait test/echo '{"async":true}')
case "$invocation" in /tools/test/echo/*) ;; *) exit 91 ;; esac
call status "$invocation" | jq -e '.state == "running" or .state == "succeeded"'
call wait "$invocation" -o /workspace/async.json
jq -e '.async == true' /workspace/async.json
if call wait "$invocation" -o /workspace/async.json 2>/tmp/no-overwrite; then exit 92; fi
grep -q -- '--force' /tmp/no-overwrite
printf old > /workspace/async.json
call wait "$invocation" --force -o /workspace/async.json
jq -e '.async == true' /workspace/async.json
ln -s /workspace/missing /workspace/dangling.json
if call wait "$invocation" -o /workspace/dangling.json; then exit 93; fi
test -L /workspace/dangling.json
invocation=$(call --no-wait --key publish-race test/echo '{"slow":true}')
call wait "$invocation" -o /workspace/race.json >/tmp/race-out 2>/tmp/race-err &
waiter=$!
sleep 0.2
printf preserved > /workspace/race.json
if wait "$waiter"; then exit 97; else test $? = 3; fi
test "$(cat /workspace/race.json)" = preserved
test ! -s /tmp/race-out
grep -q "$invocation" /tmp/race-err
test -z "$(find /workspace -maxdepth 1 -name '.ansi-call.*' -print)"
invocation=$(call --no-wait --key async-cancel test/echo '{"slow":true}')
call cancel "$invocation"
if call wait "$invocation" >/tmp/cancel-out 2>/tmp/cancel-err; then exit 94; else test $? = 4; fi
test ! -s /tmp/cancel-out
grep -q "$invocation" /tmp/cancel-err
if call --no-wait -o /workspace/invalid.json test/echo '{}'; then exit 95; else test $? = 2; fi
if call test/echo --schema '{}'; then exit 96; else test $? = 2; fi
)
