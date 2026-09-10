exec </dev/null 2>&"$ANSI_EXECUTOR_STDERR_FD"
eval "exec ${ANSI_EXECUTOR_STDERR_FD}>&-"
unset ANSI_EXECUTOR_STDERR_FD
set -m
set +H
if [[ -n ${ANSI_EXECUTOR_READY-} ]]; then
  while [[ ! -f $ANSI_EXECUTOR_READY ]]; do sleep 0.01; done
  unset ANSI_EXECUTOR_READY
fi
_ansi_command_finished() {
  local ansi_status=$?
  trap - EXIT
  printf '%s\n' "$ansi_status" > "$ANSI_EXECUTOR_STATUS"
  wait
  exit "$ansi_status"
}
trap _ansi_command_finished EXIT
eval "$1"
