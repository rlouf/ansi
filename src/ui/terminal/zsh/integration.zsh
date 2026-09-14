# ANSI foreground shell integration.
[[ -n ${ZSH_VERSION-} && -o interactive ]] || return 0
if [[ ${_ANSI_OWNER-} == $$ && -n ${_ANSI_SESSION-} ]]; then
  if [[ -z @SESSION@ || @SESSION@ == $_ANSI_SESSION ]]; then
    return 0
  fi
fi
typeset _ansi_binding
_ansi_binding=$(@EXECUTABLE@ __shell-bind @DATABASE@ @WORKSPACE@ @SESSION@) || return $?
eval "$_ansi_binding"
unset _ansi_binding
typeset -g _ANSI_EXE=@EXECUTABLE@ _ANSI_DATABASE=@DATABASE@ _ANSI_OWNER=$$
typeset -gx ANSI_SESSION=$_ANSI_SESSION
typeset -gi _ANSI_CURSOR=0 _ANSI_SEQUENCE=0 _ANSI_ACTIVE=0 _ANSI_WARNED=0 _ANSI_STARTED=0 _ANSI_IMPORT_NEEDED=0
typeset -g _ANSI_COMMAND='' _ANSI_CWD='' _ANSI_ID='' _ANSI_COMMAND_SESSION=''
typeset -g _ANSI_IMPORT_NOTICE="$_ANSI_DATABASE.shell-$_ANSI_BINDING.history"
typeset -gA _ANSI_IMPORTED=()
typeset -gi _ANSI_LEASED=0 _ANSI_LEASE_WARNED=0
typeset -g _ANSI_LEASE='' _ANSI_PLUGIN_BIN=''
typeset -gi _ANSI_BRIDGE_R=0 _ANSI_BRIDGE_W=0 _ANSI_BRIDGE_PID=0 _ANSI_TURN_ACTIVE=0 _ANSI_TURN_YOLO=0 _ANSI_STAGED_LINE=0
typeset -g _ANSI_STAGED_ID='' _ANSI_STAGED_CMD='' _ANSI_RUNNING_ID=''
typeset -gi _ANSI_TURN_INTERRUPTED=0
typeset -gi _ANSI_ACCEPTED_STAGED=0 _ANSI_RESTORE_HISTCHARS=0
typeset -g _ANSI_SUBMITTED_ID='' _ANSI_SAVED_HISTCHARS=''
typeset -g _ANSI_STATUS='' _ANSI_STATUS_DISPLAY=''
typeset -gi _ANSI_INTERRUPT_NOTICE=0 _ANSI_NOTICE_FD=0
zmodload zsh/datetime
zmodload -F zsh/files b:zf_rm
autoload -Uz add-zsh-hook add-zle-hook-widget

ansi() {
  local -a ansi_arguments=( "$@" )
  local -a ansi_store=( --session-store "$_ANSI_DATABASE" )
  local ansi_argument
  local -i ansi_new=0 ansi_new_prompt=0 ansi_help=0 ansi_index=0 ansi_status=0 ansi_yolo=${ANSI_YOLO:-0}
  for ansi_argument in "$@"; do
    (( ++ansi_index ))
    case $ansi_argument in
      --) break ;;
      --vm) command "$_ANSI_EXE" "$@"; return $? ;;
      --session-store|--session-store=*) ansi_store=() ;;
      --new) ansi_new=$ansi_index ;;
      --yolo) ansi_yolo=1 ;;
      --help|-h|--version|-V) ansi_help=1 ;;
    esac
  done
  if (( ansi_new && ! ansi_help )); then
    _ansi_new_session "$@" || return $?
    ansi_arguments[$ansi_new]=()
    (( ansi_new_prompt )) || return 0
  fi
  if (( _ANSI_TURN_ACTIVE )) && kill -0 $_ANSI_BRIDGE_PID 2>/dev/null; then
    if [[ $# -eq 1 && $1 == cancel ]]; then
      _ansi_interrupt_turn
      return 0
    fi
    builtin print -ru2 -- 'ansi: a turn is still running in this shell; ansi cancel stops it'
    return 1
  fi
  if (( ! ansi_help && ! ZSH_SUBSHELL )) && [[ -t 0 || -p /dev/stdin ]] && [[ -t 1 && -t 2 && -o zle ]] && _ansi_bridge_start; then
    local ansi_stage="$_ANSI_DATABASE.stage-$$-$RANDOM"
    command "$_ANSI_EXE" --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" "${ansi_store[@]}" --shell-stage "$ansi_stage" "${ansi_arguments[@]}" || ansi_status=$?
    if [[ -f $ansi_stage ]]; then
      local ansi_submitted
      ansi_submitted=$(<"$ansi_stage")
      builtin zf_rm -f -- "$ansi_stage"
      _ANSI_TURN_ACTIVE=1 _ANSI_TURN_YOLO=$ansi_yolo _ANSI_TURN_INTERRUPTED=0
      _ANSI_STATUS='thinking · 0s'
      builtin print -u $_ANSI_BRIDGE_W -r -- "follow $ansi_submitted"
    fi
    return $ansi_status
  fi
  command "$_ANSI_EXE" --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" "${ansi_store[@]}" --shell-history-notice "$_ANSI_IMPORT_NOTICE" "${ansi_arguments[@]}" || ansi_status=$?
  [[ -f $_ANSI_IMPORT_NOTICE ]] && _ANSI_IMPORT_NEEDED=1
  return $ansi_status
}

# The bridge stages each of a turn's commands at this prompt and returns what
# the command wrote to ~result to the model. It is a coprocess; the line
# editor watches its pipe.
_ansi_bridge_start() {
  if (( _ANSI_BRIDGE_PID )) && kill -0 $_ANSI_BRIDGE_PID 2>/dev/null; then
    return 0
  fi
  _ansi_bridge_stop
  coproc command "$_ANSI_EXE" __shell-bridge "$_ANSI_DATABASE" "$_ANSI_WORKSPACE" "$_ANSI_SESSION" || return 1
  _ANSI_BRIDGE_PID=$!
  disown 2>/dev/null
  exec {_ANSI_BRIDGE_R}<&p {_ANSI_BRIDGE_W}>&p
  local ansi_line
  if ! IFS= read -r -u $_ANSI_BRIDGE_R -t 10 ansi_line || [[ $ansi_line != ready ]]; then
    _ansi_bridge_stop
    return 1
  fi
  zle -F -w $_ANSI_BRIDGE_R _ansi_bridge_handle
  return 0
}

_ansi_bridge_stop() {
  (( _ANSI_BRIDGE_R )) && { zle -F $_ANSI_BRIDGE_R 2>/dev/null; exec {_ANSI_BRIDGE_R}<&-; }
  (( _ANSI_BRIDGE_W )) && exec {_ANSI_BRIDGE_W}>&-
  (( _ANSI_BRIDGE_PID )) && kill $_ANSI_BRIDGE_PID 2>/dev/null
  _ANSI_BRIDGE_R=0 _ANSI_BRIDGE_W=0 _ANSI_BRIDGE_PID=0 _ANSI_TURN_ACTIVE=0 _ANSI_STAGED_LINE=0
  _ANSI_STAGED_ID='' _ANSI_STAGED_CMD=''
  _ANSI_TURN_INTERRUPTED=0
}

_ansi_bridge_handle() {
  local ansi_line
  if ! IFS= read -r -u $1 ansi_line; then
    _ansi_bridge_stop
    zle -M -- 'ansi: the shell bridge stopped'
    return 0
  fi
  local -a ansi_parts
  ansi_parts=(${=ansi_line})
  if (( _ANSI_TURN_INTERRUPTED )) && [[ $ansi_parts[1] != done ]]; then
    case $ansi_parts[1] in
      stage) builtin zf_rm -f -- "$ansi_parts[4]" ;;
      commentary|answer) builtin zf_rm -f -- "$ansi_parts[2]" ;;
    esac
    return 0
  fi
  case $ansi_parts[1] in
    status) _ansi_show_status "${ansi_line#status }" ;;
    stage)  _ansi_stage "$ansi_parts[2]" "$ansi_parts[3]" "$ansi_parts[4]" "$ansi_parts[5]" ;;
    commentary)
      zle -I
      builtin print
      builtin print -Pn -- '%F{8}ansi%f '
      builtin print -r -- "$(<"$ansi_parts[2]")"
      builtin print
      builtin zf_rm -f -- "$ansi_parts[2]"
      zle -R
      ;;
    answer)
      zle -I
      if ! (( $+commands[glow] )) || ! command glow --pager=false --tui=false - < "$ansi_parts[2]"; then
        builtin print -r -- "✦ $(<"$ansi_parts[2]")"
      fi
      builtin zf_rm -f -- "$ansi_parts[2]"
      ;;
    error)  zle -I; builtin print -ru2 -- "ansi: ${ansi_line#error }" ;;
    done)
      _ANSI_TURN_ACTIVE=0 _ANSI_TURN_YOLO=0 _ANSI_TURN_INTERRUPTED=0
      _ANSI_STATUS=''
      if [[ -n $_ANSI_STAGED_ID ]]; then
        if [[ $BUFFER == "$_ANSI_STAGED_CMD" ]]; then
          BUFFER='' CURSOR=0
        fi
        _ANSI_STAGED_ID='' _ANSI_STAGED_CMD='' _ANSI_STAGED_LINE=0
      fi
      zle -M -- ''
      _ansi_prompt_status
      zle -R
      ;;
  esac
  return 0
}

_ansi_show_status() {
  _ANSI_STATUS=$1
  _ansi_prompt_status
  zle -R
}

_ansi_prompt_status() {
  if [[ -n $_ANSI_STATUS_DISPLAY && $POSTDISPLAY == "$_ANSI_STATUS_DISPLAY" ]]; then
    POSTDISPLAY=''
  fi
  region_highlight=( "${(@)region_highlight:#* memo=ansi-status}" )
  _ANSI_STATUS_DISPLAY=''
  [[ -z $BUFFER && -z $POSTDISPLAY ]] || return 0
  local ansi_status=''
  if (( _ANSI_NOTICE_FD )); then
    ansi_status=interrupted
  elif [[ -n $_ANSI_STAGED_ID ]]; then
    ansi_status=waiting
  elif (( _ANSI_TURN_ACTIVE && ! _ANSI_TURN_INTERRUPTED )); then
    ansi_status=$_ANSI_STATUS
  fi
  [[ -n $ansi_status ]] || return 0
  _ANSI_STATUS_DISPLAY="ansi · $ansi_status"
  POSTDISPLAY=$_ANSI_STATUS_DISPLAY
  region_highlight+=( "0 ${#POSTDISPLAY} ${ZSH_AUTOSUGGEST_HIGHLIGHT_STYLE:-fg=8} memo=ansi-status" )
}

_ansi_prompt_init() {
  if (( _ANSI_INTERRUPT_NOTICE )); then
    _ANSI_INTERRUPT_NOTICE=0
    if (( _ANSI_NOTICE_FD )); then
      zle -F $_ANSI_NOTICE_FD
      exec {_ANSI_NOTICE_FD}<&-
    fi
    exec {_ANSI_NOTICE_FD}< <(command sleep 1.5)
    zle -F -w $_ANSI_NOTICE_FD _ansi_notice_expired
  fi
  _ansi_prompt_status
}

_ansi_notice_expired() {
  zle -F $1
  exec {_ANSI_NOTICE_FD}<&-
  _ANSI_NOTICE_FD=0
  _ansi_prompt_status
  zle -R
}

_ansi_stage() {
  local ansi_cmd
  ansi_cmd=$(<"$3")
  builtin zf_rm -f -- "$3"
  _ANSI_STAGED_ID=$1 _ANSI_STAGED_CMD=$ansi_cmd
  _ANSI_IMPORTED[$2]=1
  hash -d result="$4"
  builtin print -rS -- "$ansi_cmd"
  if [[ -z $BUFFER ]]; then
    _ansi_stage_line
  fi
}

_ansi_stage_line() {
  BUFFER=$_ANSI_STAGED_CMD
  CURSOR=${#BUFFER}
  _ANSI_STAGED_LINE=1
  if (( ${+widgets[zle-line-pre-redraw]} )); then
    zle zle-line-pre-redraw -w
  fi
  zle -R
  if (( _ANSI_TURN_YOLO )); then
    command "$_ANSI_EXE" __shell-kick 2>/dev/null || zle -M -- 'ansi: press Enter to run the staged command'
  fi
}

_ansi_accept_line() {
  if [[ -n $_ANSI_STAGED_ID && $BUFFER == "$_ANSI_STAGED_CMD" ]]; then
    _ANSI_SUBMITTED_ID=$_ANSI_STAGED_ID
    if [[ -o banghist ]]; then
      _ANSI_RESTORE_HISTCHARS=1
      _ANSI_SAVED_HISTCHARS=$histchars
      histchars=''
    fi
  fi
  zle _ansi_original_accept_line -- "$@"
}

_ansi_restore_history_expansion() {
  if (( _ANSI_RESTORE_HISTCHARS )); then
    histchars=$_ANSI_SAVED_HISTCHARS
    _ANSI_RESTORE_HISTCHARS=0
  fi
}

_ansi_line_finish() {
  _ANSI_ACCEPTED_STAGED=0
  if [[ -n $_ANSI_STAGED_ID && $BUFFER == "$_ANSI_STAGED_CMD" ]]; then
    _ANSI_ACCEPTED_STAGED=1
  fi
}

_ansi_interrupt_turn() {
  (( _ANSI_TURN_ACTIVE && ! _ANSI_TURN_INTERRUPTED )) || return 0
  _ANSI_TURN_INTERRUPTED=1 _ANSI_STAGED_LINE=0 _ANSI_TURN_YOLO=0
  _ANSI_INTERRUPT_NOTICE=1 _ANSI_STATUS=''
  _ANSI_STAGED_ID='' _ANSI_STAGED_CMD=''
  builtin print -u $_ANSI_BRIDGE_W -r -- 'cancel'
}

_ansi_writes_result() {
  local -a ansi_words=( ${(z)1} )
  local ansi_word ansi_previous=''
  local -i ansi_command_start=1 ansi_tee=0
  for ansi_word in "${ansi_words[@]}"; do
    if [[ $ansi_word == '~result' ]]; then
      case ${ansi_previous##<->} in
        '>'|'>>'|'>|'|'>!'|'>>|'|'>>!'|'>&'|'>>&'|'>&!'|'>&|'|'>>&!'|'>>&|'|'&>'|'&>>') return 0 ;;
        '<'|'<<'|'<<-'|'<<<'|'<&') ;;
        *) (( ansi_tee )) && return 0 ;;
      esac
    fi
    case $ansi_word in
      '|'|'|&'|'||'|'&&'|';'|'&'|'('|')'|'{'|'}'|$'\n') ansi_command_start=1 ansi_tee=0 ;;
      *)
        if (( ansi_command_start )); then
          case ${(Q)ansi_word} in
            command|builtin|noglob|nocorrect) ;;
            tee|*/tee) ansi_tee=1 ansi_command_start=0 ;;
            *) ansi_command_start=0 ;;
          esac
        fi
        ;;
    esac
    ansi_previous=$ansi_word
  done
  return 1
}

_ansi_lease() {
  local ansi_lease
  local -i ansi_status=0
  ansi_lease=$(command "$_ANSI_EXE" __shell-lease "$_ANSI_DATABASE" "$_ANSI_SESSION" "$$" 2>/dev/null) || ansi_status=$?
  if (( ansi_status == 3 )); then
    return 0
  elif (( ansi_status )); then
    (( _ANSI_LEASE_WARNED )) || builtin print -ru2 -- 'ansi: plugins are unavailable in this shell'
    _ANSI_LEASE_WARNED=1
    return 1
  fi
  eval "$ansi_lease"
  _ANSI_LEASED=1
  return 0
}

_ansi_release() {
  [[ -n $_ANSI_LEASE ]] || return 0
  command "$_ANSI_EXE" __shell-release "$_ANSI_DATABASE" "$_ANSI_LEASE" >/dev/null 2>&1
  path=(${path:#$_ANSI_PLUGIN_BIN})
  unset ANSI_PLUGIN_SOCKET ANSI_PLUGIN_TOKEN
  _ANSI_LEASE='' _ANSI_PLUGIN_BIN='' _ANSI_LEASED=0
}

_ansi_new_session() {
  if (( ZSH_SUBSHELL )); then
    builtin print -ru2 -- 'ansi: --new must run in the owning shell, outside a pipeline or subshell'
    return 2
  fi
  if (( _ANSI_IMPORT_NEEDED )) || [[ -f $_ANSI_IMPORT_NOTICE ]]; then
    _ansi_import_history || return $?
  fi
  _ansi_release
  local ansi_binding
  ansi_binding=$(command "$_ANSI_EXE" __shell-new --shell-session "$_ANSI_SESSION" --shell-workspace "$_ANSI_WORKSPACE" --session-store "$_ANSI_DATABASE" "$@") || return $?
  eval "$ansi_binding"
  ANSI_SESSION=$_ANSI_SESSION
  _ANSI_IMPORT_NOTICE="$_ANSI_DATABASE.shell-$_ANSI_BINDING.history"
  _ANSI_CURSOR=0 _ANSI_SEQUENCE=0 _ANSI_WARNED=0 _ANSI_IMPORT_NEEDED=0
  _ANSI_IMPORTED=()
}

_ansi_record() {
  builtin print -rn -- "$1" | command "$_ANSI_EXE" __shell-record "$_ANSI_DATABASE" "$7" "$4" "$2" "$3" "$5" "$6" 2>/dev/null
}

_ansi_preexec() {
  _ansi_restore_history_expansion
  _ANSI_SUBMITTED_ID=''
  if [[ -n $_ANSI_STAGED_ID ]]; then
    if (( _ANSI_ACCEPTED_STAGED )); then
      _ANSI_STAGED_LINE=0 _ANSI_ACTIVE=0
      _ANSI_RUNNING_ID=$_ANSI_STAGED_ID
      _ANSI_STAGED_ID='' _ANSI_STAGED_CMD=''
      builtin print -u $_ANSI_BRIDGE_W -r -- "begin $_ANSI_RUNNING_ID"
      export ANSI_AGENT_EXECUTION=1
      return 0
    fi
    if _ansi_writes_result "$1"; then
      _ansi_interrupt_turn
    fi
  fi
  [[ -n $1 ]] || return 0
  local LC_ALL=C
  if (( ${#1} > 1048576 )) || [[ $1 == *$'\0'* ]]; then
    builtin print -ru2 -- 'ansi: command capture skipped a source over 1 MiB or containing NUL'
    _ANSI_ACTIVE=0
    return 0
  fi
  _ANSI_COMMAND=$1
  _ANSI_CWD=$PWD
  _ANSI_STARTED=$(( EPOCHREALTIME * 1000 ))
  (( ++_ANSI_SEQUENCE ))
  _ANSI_ID="$_ANSI_BINDING:$_ANSI_SEQUENCE"
  _ANSI_COMMAND_SESSION=$_ANSI_SESSION
  _ANSI_ACTIVE=1
  return 0
}

_ansi_import_history() {
  local cursor identity source
  local -i complete=0
  builtin zf_rm -f -- "$_ANSI_IMPORT_NOTICE" || return 1
  while IFS= read -r -d '' cursor && IFS= read -r -d '' identity && IFS= read -r -d '' source; do
    if [[ $cursor == done ]]; then
      complete=1
      break
    fi
    [[ -n ${_ANSI_IMPORTED[$identity]-} ]] || {
      builtin print -rS -- "$source" || return 1
      _ANSI_IMPORTED[$identity]=1
    }
    _ANSI_CURSOR=$cursor
  done < <(command "$_ANSI_EXE" __shell-history "$_ANSI_DATABASE" "$_ANSI_SESSION" "$_ANSI_CURSOR" 2>/dev/null)
  if (( complete )); then
    _ANSI_IMPORT_NEEDED=0
    return 0
  fi
  builtin print -ru2 -- 'ansi: history import is incomplete; retrying at the next prompt'
  _ANSI_IMPORT_NEEDED=1
  return 1
}

_ansi_precmd() {
  local ansi_status=$?
  _ansi_restore_history_expansion
  if [[ -n $_ANSI_SUBMITTED_ID && $_ANSI_SUBMITTED_ID == $_ANSI_STAGED_ID ]]; then
    builtin print -u $_ANSI_BRIDGE_W -r -- "failed $_ANSI_SUBMITTED_ID $(( ansi_status ? ansi_status : 1 )) $PWD"
    _ANSI_STAGED_ID='' _ANSI_STAGED_CMD='' _ANSI_STAGED_LINE=0
  fi
  _ANSI_SUBMITTED_ID=''
  local -i ansi_finished=$(( EPOCHREALTIME * 1000 ))
  if [[ -n $_ANSI_RUNNING_ID ]]; then
    unset ANSI_AGENT_EXECUTION
    builtin print -u $_ANSI_BRIDGE_W -r -- "done $_ANSI_RUNNING_ID $ansi_status $PWD"
    _ANSI_RUNNING_ID=''
  fi
  if (( $+functions[compdef] )) && [[ ${_comps[ansi]-} != _ansi ]]; then
    compdef _ansi ansi
  fi
  if (( _ANSI_ACTIVE )); then
    _ANSI_ACTIVE=0
    if _ansi_record "$_ANSI_COMMAND" "$_ANSI_CWD" "$_ANSI_STARTED" "$_ANSI_ID" "$ansi_status" "$ansi_finished" "$_ANSI_COMMAND_SESSION"; then
      _ANSI_WARNED=0
    else
      (( _ANSI_WARNED )) || builtin print -ru2 -- 'ansi: command capture is unavailable; the command was not recorded'
      _ANSI_WARNED=1
    fi
  fi
  if (( _ANSI_IMPORT_NEEDED )) || [[ -f $_ANSI_IMPORT_NOTICE ]]; then
    _ansi_import_history
  fi
  (( ZSH_SUBSHELL || _ANSI_LEASED )) || _ansi_lease
  return 0
}

_ansi_exit() {
  (( ZSH_SUBSHELL )) && return 0
  _ansi_release
  _ansi_bridge_stop
  builtin zf_rm -f -- "$_ANSI_IMPORT_NOTICE"
}

add-zsh-hook preexec _ansi_preexec
add-zsh-hook precmd _ansi_precmd
add-zsh-hook zshexit _ansi_exit
zle -A accept-line _ansi_original_accept_line
zle -N accept-line _ansi_accept_line
zle -N _ansi_bridge_handle
zle -N _ansi_notice_expired
add-zle-hook-widget line-init _ansi_prompt_init
add-zle-hook-widget line-pre-redraw _ansi_prompt_status
add-zle-hook-widget line-finish _ansi_line_finish
