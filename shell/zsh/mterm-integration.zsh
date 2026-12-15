# mterm prompt marks (OSC 133): A = prompt start, B = input start,
# C = command output start, D = command finished.
# They let the terminal repaint your prompt exactly when the window is resized.
[[ -o interactive ]] || return 0
[[ ${TERM-} == dumb ]] && return 0
[[ -n ${_MTERM_ZSH_INTEGRATED-} ]] && return 0
typeset -g _MTERM_ZSH_INTEGRATED=1
typeset -g _mterm_ran=

# OSC 7: tell the terminal the working directory (file://host/path, percent-encoded), so a new tab
# opens here. Only sent when it changed.
typeset -g _mterm_cwd=
_mterm_osc7() {
  [[ $PWD == $_mterm_cwd ]] && return
  _mterm_cwd=$PWD
  local LC_ALL=C c hex out= i
  for (( i = 1; i <= ${#PWD}; i++ )); do
    c=${PWD[i]}
    case $c in
      [a-zA-Z0-9/._~-]) out+=$c ;;
      *) builtin printf -v hex '%%%02X' "'$c"; out+=$hex ;;
    esac
  done
  builtin print -rn -- $'\e]7;file://'$HOST$out$'\a'
}

_mterm_precmd() {
  _mterm_osc7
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

# Codepoint-level backspace: with COMBINING_CHARS on, zsh deletes a whole base+marks cluster per
# backspace. Run only the builtin delete under `nocombiningchars` (except after ZWJ / keycap /
# variation selectors, where cluster deletion is right). Registered in place, no key rebinding.
_mterm_backward_delete_char() {
  setopt localoptions
  if [[ -n $LBUFFER && ${LBUFFER[-1]} != [$'\u200d'$'\u20e3'$'\ufe00'-$'\ufe0f'] ]]; then
    setopt nocombiningchars
  fi
  zle .backward-delete-char -- "$@"
}

_mterm_vi_backward_delete_char() {
  setopt localoptions
  if [[ -n $LBUFFER && ${LBUFFER[-1]} != [$'\u200d'$'\u20e3'$'\ufe00'-$'\ufe0f'] ]]; then
    setopt nocombiningchars
  fi
  zle .vi-backward-delete-char -- "$@"
}

_mterm_wrap_bdc() {
  setopt localoptions
  if [[ -n $LBUFFER && ${LBUFFER[-1]} != [$'\u200d'$'\u20e3'$'\ufe00'-$'\ufe0f'] ]]; then
    setopt nocombiningchars
  fi
  zle _mterm_orig_bdc -- "$@"
}

_mterm_wrap_vbdc() {
  setopt localoptions
  if [[ -n $LBUFFER && ${LBUFFER[-1]} != [$'\u200d'$'\u20e3'$'\ufe00'-$'\ufe0f'] ]]; then
    setopt nocombiningchars
  fi
  zle _mterm_orig_vbdc -- "$@"
}

# Install on widget $1: builtin -> our function $2; an existing user widget -> keep it under the
# alias $4 and wrap it with $3; ours already -> skip.
_mterm_install_bs() {
  local w=$1 builtin_fn=$2 wrap_fn=$3 orig=$4 cur=${widgets[$1]-}
  case $cur in
    builtin) zle -N $w $builtin_fn ;;
    user:_mterm_*) ;;
    user:*)
      [[ -z ${widgets[$orig]+1} ]] || return 0
      zle -A $w $orig && zle -N $w $wrap_fn ;;
  esac
  return 0
}

_mterm_setup_backspace() {
  emulate -L zsh
  [[ -o zle ]] || return 0
  [[ -z ${MTERM_NO_CODEPOINT_BACKSPACE-} ]] || return 0
  zmodload zsh/zleparameter 2>/dev/null || return 0
  _mterm_install_bs backward-delete-char _mterm_backward_delete_char _mterm_wrap_bdc _mterm_orig_bdc
  _mterm_install_bs vi-backward-delete-char _mterm_vi_backward_delete_char _mterm_wrap_vbdc _mterm_orig_vbdc
  return 0
}
_mterm_setup_backspace
unfunction _mterm_setup_backspace _mterm_install_bs
