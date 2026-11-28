# mterm shell integration (bash). mterm starts bash with --rcfile pointing here, which skips the
# usual login-shell profile files, so we replay them first, then add prompt marks.
if [ -r /etc/profile ]; then . /etc/profile; fi
_mt_found=
for _mt_f in "$HOME/.bash_profile" "$HOME/.bash_login" "$HOME/.profile"; do
  if [ -r "$_mt_f" ]; then . "$_mt_f"; _mt_found=1; break; fi
done
if [ -z "$_mt_found" ] && [ -r "$HOME/.bashrc" ]; then . "$HOME/.bashrc"; fi
unset _mt_f _mt_found
_mt_dir=$(dirname "${BASH_SOURCE[0]}")
[ -r "$_mt_dir/mterm-integration.bash" ] && . "$_mt_dir/mterm-integration.bash"
unset _mt_dir
