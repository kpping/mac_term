# TODO

Gaps found by comparing mTerm with iTerm2. Nothing here is decided yet: review and pick what to
implement.

## Modified keys

- [ ] Ctrl/Shift/Cmd + arrows: send xterm modifier sequences (`ESC[1;5C`, `ESC[1;2C`, ...).
      Today `special_key` drops the modifier, so word-jump in vim/tmux/readline doesn't work.
- [ ] Cmd+Left / Cmd+Right: line start / end (Home / End). Cmd keys currently return early to the menu.
- [ ] Cmd+Backspace: kill line (`Ctrl+U`).
- [ ] Ctrl+Backspace, Shift+Home/End, modified F-keys, Ctrl+Tab: encode the modifiers.
- [ ] Decide on the kitty keyboard protocol (CSI u) for Ctrl+Enter, Ctrl+Shift+letters, etc.
- [x] Shift+Enter sends `ESC CR` (newline in Claude Code). Revisit if the CSI u work lands.

## Features

- [ ] Cmd+click to open URLs and file paths.
- [ ] Keybinding remapping in the config file (key -> text / escape sequence).
- [ ] Split panes (Cmd+D / Cmd+Shift+D).
- [ ] Middle-click paste, copy-on-select (optional).
- [ ] Inline images (imgcat / sixel / kitty graphics).
- [ ] Profiles and a settings UI.
- [ ] Hotkey window, triggers, paste history, instant replay, tmux `-CC` integration.
