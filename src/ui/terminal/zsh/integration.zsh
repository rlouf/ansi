# Agent commands execute in the runtime. The shell needs only completions.
if (( $+functions[ansi] )); then
  unfunction ansi
fi
