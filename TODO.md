# TODO

Gaps found by comparing mTerm with iTerm2. Nothing here is decided yet: review and pick what to
implement.

## Modified keys

- [x] Ctrl/Shift/Cmd + arrows: send xterm modifier sequences (`ESC[1;5C`, `ESC[1;2C`, ...).
      Today `special_key` drops the modifier, so word-jump in vim/tmux/readline doesn't work.
- [x] Cmd+Left / Cmd+Right: line start / end (Home / End). Cmd keys currently return early to the menu.
- [x] Cmd+Backspace: kill line (`Ctrl+U`).
- [x] Ctrl+Backspace, Shift+Home/End and modified F-keys are encoded. [ ] Ctrl+Tab is still left to AppKit tab switching.
- [ ] Decide on the kitty keyboard protocol (CSI u) for Ctrl+Enter, Ctrl+Shift+letters, etc.
- [x] Shift+Enter sends `ESC CR` (newline in Claude Code). Revisit if the CSI u work lands.

## Protocol gaps (apps misbehave without these)

Found by comparing with iTerm2, Alacritty, Ghostty, kitty and WezTerm. Roughly in priority order.

- [x] Bell (BEL): system sound + dock bounce when in the background, rate limited. [ ] Not configurable, no visual flash.
- [x] Focus reporting (DECSET 1004), used by vim and tmux.
- [x] OSC 10/11/12 and OSC 4 color queries (nvim, bat and delta detect dark/light from these).
- [x] DA2, XTVERSION and DECRQM replies (only DA1 answers today).
- [x] Synchronized output (DECSET 2026) to avoid flicker and tearing in TUIs.
- [ ] OSC 8 hyperlinks (see Cmd+click under Features).
- [x] Underline styles (SGR 4:x, 21), conceal (SGR 8); blink (SGR 5) is parsed but not animated; 58/59 are parsed but the underline color is not stored (no room in the 16-byte cell).
- [x] OSC 4/10/11/12 set and OSC 104/110/111/112 reset, per window. CSI I / Z / g (tab forward, back, clear).
- [x] OSC 7 current working directory.

## Features

- [ ] Cmd+click to open URLs and file paths.
- [ ] Keybinding remapping in the config file (key -> text / escape sequence).
- [ ] Split panes (Cmd+D / Cmd+Shift+D).
- [ ] Middle-click paste, copy-on-select (optional).
- [ ] Inline images (imgcat / sixel / kitty graphics).
- [ ] Profiles and a settings UI.
- [ ] Hotkey window, triggers, paste history, instant replay, tmux `-CC` integration.
- [ ] Background opacity / blur, native fullscreen.
- [ ] Session restore, tab drag/reorder and move tab to a new window.
- [ ] Ligatures (optional).
- [ ] Secure Keyboard Entry, and OSC 9/777 desktop notifications for long-running commands.
- [ ] Scrollbar.
- [ ] Reload the config without a restart.
- [ ] Check Nerd Font / powerline symbol fallback.
