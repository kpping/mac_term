# mterm prompt marks (OSC 133): A = prompt start, B = input start,
# C = command output start, D = command finished.
# They let the terminal repaint your prompt exactly when the window is resized.
[[ -o interactive ]] || return 0
[[ -n $_MTERM_ZSH_INTEGRATED ]] && return 0
typeset -g _MTERM_ZSH_INTEGRATED=1
typeset -g _mterm_ran=

_mterm_precmd() {
  [[ -n $_mterm_ran ]] && builtin print -rn -- $'\e]133;D\a'
  _mterm_ran=
  # Wrap the prompt (idempotent, so themes that rebuild PS1 every time are fine).
  if [[ $PS1 != *'133;B'* ]]; then
    PS1=$'%{\e]133;A\a%}'$PS1$'%{\e]133;B\a%}'
  fi
}
_mterm_preexec() {
  _mterm_ran=1
  builtin print -rn -- $'\e]133;C\a'
}

autoload -Uz add-zsh-hook
add-zsh-hook precmd _mterm_precmd
add-zsh-hook preexec _mterm_preexec
