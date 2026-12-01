# mterm prompt marks (OSC 133): A = prompt start, B = input start,
# C = command output start, D = command finished.
# They let the terminal repaint your prompt exactly when the window is resized.
[[ $- == *i* ]] || return 0
[[ -n ${_MTERM_BASH_INTEGRATED-} ]] && return 0

# C needs a hook that runs when a command starts. bash >= 4.4 has PS0. Older bash (macOS's
# /bin/bash is 3.2) needs a DEBUG trap; if you already use one we leave everything alone
# rather than clobber it.
if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then
  PS0="${PS0-}"'\e]133;C\a'
else
  if [[ -n $(trap -p DEBUG) ]]; then return 0; fi
  _mterm_debug() {
    local _r=$?
    if [[ -n ${_mterm_at_prompt-} && $BASH_COMMAND != _mterm_* ]]; then
      _mterm_at_prompt=
      builtin printf '\e]133;C\a'
    fi
    return $_r
  }
  trap '_mterm_debug' DEBUG
fi
_MTERM_BASH_INTEGRATED=1
_mterm_first=1

# OSC 7: tell the terminal the working directory (file://host/path, percent-encoded), so a new tab
# opens here. Only sent when it changed.
_mterm_osc7() {
  [[ $PWD == "${_mterm_cwd-}" ]] && return
  _mterm_cwd=$PWD
  local LC_ALL=C c out= i
  for (( i = 0; i < ${#PWD}; i++ )); do
    c=${PWD:i:1}
    case $c in
      [a-zA-Z0-9/._~-]) out+=$c ;;
      *) builtin printf -v c '%02X' "'$c"; out+="%${c: -2}" ;; # bytes >127 sign-extend; keep the low byte
    esac
  done
  builtin printf '\e]7;file://%s%s\a' "${HOSTNAME-}" "$out"
}

_mterm_prompt() {
  local _r=$?
  _mterm_osc7
  [[ -z $_mterm_first ]] && builtin printf '\e]133;D\a'
  _mterm_first=
  # Mark A is printed here, just before bash draws the prompt, instead of being embedded in PS1:
  # readline (especially macOS's bash 3.2) miscounts invisible sequences in a prompt that wraps,
  # which garbles the line when the window is resized. The terminal only needs to know the row
  # where the prompt starts. Mark B (input start) is not needed, so it is not emitted.
  builtin printf '\e]133;A\a'
  _mterm_at_prompt=1
  return $_r
}

# Run last, so any other prompt hooks have already run. PROMPT_COMMAND is an array in bash >= 5.1.
case "$(declare -p PROMPT_COMMAND 2>/dev/null)" in
  "declare -a"*) PROMPT_COMMAND+=(_mterm_prompt) ;;
  *) PROMPT_COMMAND="${PROMPT_COMMAND-}"$'\n'"_mterm_prompt" ;;
esac
