_ansi_job_ids() {
  local executable=@EXECUTABLE@
  [[ -n ${_ANSI_EXE-} ]] && executable=$_ANSI_EXE
  local id description
  local -a ids descriptions
  while IFS= read -r -d '' id && IFS= read -r -d '' description; do
    ids+=( "$id" )
    descriptions+=( "$id  $description" )
  done < <(command "$executable" __shell-complete-jobs "${ansi_completion_database-}" 2>/dev/null)
  (( ${#ids} )) && compadd -d descriptions -a ids
}
