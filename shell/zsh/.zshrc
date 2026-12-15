# mterm shell integration (zsh): chain to the real .zshrc, add prompt marks, restore ZDOTDIR.
_mt_wrap="$ZDOTDIR"
_mt_user="${MTERM_ORIG_ZDOTDIR:-$HOME}"
[[ -z $HISTFILE || $HISTFILE == "$_mt_wrap/.zsh_history" ]] && HISTFILE="$_mt_user/.zsh_history"
if [[ -f "$_mt_user/.zshrc" ]]; then
  ZDOTDIR="$_mt_user"
  builtin source -- "$_mt_user/.zshrc"
fi
# Our hooks go in after your config so they run after any prompt theme.
[[ -r "$_mt_wrap/mterm-integration.zsh" ]] && builtin source -- "$_mt_wrap/mterm-integration.zsh"
# Back to normal: child shells and later rc files (.zlogin) see your real ZDOTDIR.
if [[ -n ${MTERM_ORIG_ZDOTDIR-} ]]; then ZDOTDIR="$MTERM_ORIG_ZDOTDIR"; else unset ZDOTDIR; fi
unset _mt_wrap _mt_user MTERM_ORIG_ZDOTDIR
