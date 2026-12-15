# mterm shell integration (zsh) -- chains to your real config, then adds prompt marks.
# mterm starts zsh with ZDOTDIR pointing at this directory. Each file here sources the
# real file from $MTERM_ORIG_ZDOTDIR (or $HOME), and .zshrc restores ZDOTDIR at the end.
_mt_wrap="$ZDOTDIR"
_mt_user="${MTERM_ORIG_ZDOTDIR:-$HOME}"
# zsh defaults HISTFILE to $ZDOTDIR/.zsh_history, which would be this wrapper dir. Point it at
# the real location (your own HISTFILE setting in your rc files still wins, it runs later).
[[ -z $HISTFILE || $HISTFILE == "$_mt_wrap/.zsh_history" ]] && HISTFILE="$_mt_user/.zsh_history"
if [[ -f "$_mt_user/.zshenv" ]]; then
  if [[ -n ${MTERM_ORIG_ZDOTDIR-} ]]; then ZDOTDIR="$MTERM_ORIG_ZDOTDIR"; else unset ZDOTDIR; fi
  builtin source -- "$_mt_user/.zshenv"
  # The user's .zshenv may set ZDOTDIR (e.g. XDG); remember it for the later files.
  if [[ -n ${ZDOTDIR-} && $ZDOTDIR != "$_mt_wrap" ]]; then
    MTERM_ORIG_ZDOTDIR="$ZDOTDIR"
  elif [[ -z ${ZDOTDIR-} ]]; then
    unset MTERM_ORIG_ZDOTDIR
  fi
  ZDOTDIR="$_mt_wrap"
fi
unset _mt_wrap _mt_user
