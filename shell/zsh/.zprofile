# mterm shell integration (zsh): chain to the real .zprofile.
_mt_wrap="$ZDOTDIR"
_mt_user="${MTERM_ORIG_ZDOTDIR:-$HOME}"
if [[ -f "$_mt_user/.zprofile" ]]; then
  ZDOTDIR="$_mt_user"
  builtin source -- "$_mt_user/.zprofile"
  ZDOTDIR="$_mt_wrap"
fi
unset _mt_wrap _mt_user
