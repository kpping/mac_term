//! Terminal state machine: grid, cursor, modes. Fed by `vte`.
//! Design for low RAM/CPU: 16-byte cells, interned combining clusters,
//! per-row dirty bits, bounded scrollback in a ring (VecDeque).
use std::collections::{HashMap, VecDeque};
use unicode_width::UnicodeWidthChar;
use vte::{Params, Perform};

pub const WIDE: u16 = 1 << 0; // first half of a double-width char
pub const WIDE_CONT: u16 = 1 << 1; // second half (renderer skips)
pub const BOLD: u16 = 1 << 2;
pub const DIM: u16 = 1 << 3;
pub const ITALIC: u16 = 1 << 4;
pub const UNDERLINE: u16 = 1 << 5;
pub const INVERSE: u16 = 1 << 6;
pub const STRIKE: u16 = 1 << 7;
/// Blank cell left at the end of a row when a wide char didn't fit and wrapped. Not content.
pub const WRAP_PAD: u16 = 1 << 8;
pub const BLINK: u16 = 1 << 9;
pub const CONCEAL: u16 = 1 << 10;
/// Underline style, 3 bits (valid when UNDERLINE is set): see UL_* below.
pub const UL_SHIFT: u16 = 11;
pub const UL_MASK: u16 = 7 << UL_SHIFT;
pub const UL_SINGLE: u16 = 0;
pub const UL_DOUBLE: u16 = 1;
pub const UL_CURLY: u16 = 2;
pub const UL_DOTTED: u16 = 3;
pub const UL_DASHED: u16 = 4;

/// Color: top byte tag. 0 = default, 1 = palette index, 2 = RGB.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Color(pub u32);
impl Color {
    pub const DEFAULT: Color = Color(0);
    pub fn idx(i: u8) -> Color { Color(1 << 24 | i as u32) }
    pub fn rgb(r: u8, g: u8, b: u8) -> Color { Color(2 << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32) }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Cell {
    pub ch: char,
    /// Index+1 into the combining-cluster pool (0 = none). Used for Thai marks etc.
    pub ext: u16,
    pub attrs: u16,
    pub fg: Color,
    pub bg: Color,
}
impl Cell {
    pub const BLANK: Cell = Cell { ch: ' ', ext: 0, attrs: 0, fg: Color::DEFAULT, bg: Color::DEFAULT };
}

/// A search hit: stable row id, first and last column (inclusive).
pub type Hit = (u64, usize, usize);

#[derive(Clone)]
pub struct Row {
    pub cells: Vec<Cell>,
    pub dirty: bool,
    /// True when this row soft-wrapped into the next one (copy joins them without a newline).
    pub wrapped: bool,
}
impl Row {
    fn new(cols: usize, bg: Color) -> Row {
        Row { cells: vec![Cell { bg, ..Cell::BLANK }; cols], dirty: true, wrapped: false }
    }
}

/// DECSC / DECRC state. Deliberately has no `autowrap` (xterm doesn't save it either).
#[derive(Clone, Copy)]
struct Saved {
    row: usize,
    col: usize,
    attrs: u16,
    fg: Color,
    bg: Color,
    origin: bool,
    g0_acs: bool,
    g1_acs: bool,
    gl_is_g1: bool,
    wrap_pending: bool,
}

impl Default for Saved {
    fn default() -> Saved {
        Saved { row: 0, col: 0, attrs: 0, fg: Color::DEFAULT, bg: Color::DEFAULT, origin: false,
                g0_acs: false, g1_acs: false, gl_is_g1: false, wrap_pending: false }
    }
}

/// OSC 9;4 progress / activity state.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ProgressState {
    #[default]
    None,           // 0: remove
    Normal(u8),     // 1: 0..=100 (clamped)
    Error(u8),      // 2: 0..=100 (clamped)
    Indeterminate,  // 3: busy / working (ignores progress param)
    Paused(u8),     // 4: 0..=100 (clamped)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum MouseMode {
    #[default]
    Off,
    Press,  // 1000
    Drag,   // 1002
    Motion, // 1003
}

/// Which DCS string is being collected (XTGETTCAP / DECRQSS); everything else is ignored.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DcsKind { #[default] None, Xtgettcap, Decrqss }

/// Longest DCS payload kept; a longer one is dropped without an answer.
const DCS_MAX: usize = 4096;

/// What `OSC 1337 ; SetProfile=<name>` asked for, waiting for the view (`.workflow/spec.md` §3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileRequest {
    /// `SetProfile=` (empty / whitespace) or `SetProfile=auto`.
    Auto,
    /// `SetProfile=default`.
    Default,
    /// `SetProfile=<name>` (trimmed, casing preserved).
    Named(String),
}

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    pub grid: Vec<Row>,
    alt_grid: Vec<Row>,
    pub scrollback: VecDeque<Vec<Cell>>,
    /// Parallel to `scrollback`: whether each stored line soft-wrapped into the next.
    scrollback_wrapped: VecDeque<bool>,
    pub scrollback_max: usize,
    /// Total lines ever scrolled off the top. Gives every line a stable id:
    /// live grid row r has id `scrolled_total + r`; selections survive new output.
    pub scrolled_total: u64,
    pub cur_row: usize,
    pub cur_col: usize,
    wrap_pending: bool,
    attrs: u16,
    fg: Color,
    bg: Color,
    saved: Saved,
    alt_saved: Saved,
    top: usize,
    bot: usize, // inclusive scroll region
    tabs: Vec<bool>,
    // modes
    pub on_alt: bool,
    pub cursor_visible: bool,
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    /// DECSET 1004: the program wants `CSI I` / `CSI O` when the window gains or loses focus.
    pub focus_events: bool,
    /// DECSET 2026: when the program began a synchronized update; the view holds back redraws
    /// until it ends (or a timeout passes, so a program that never ends it can't freeze the screen).
    pub sync_since: Option<std::time::Instant>,
    /// Working directory the shell reported with OSC 7 (local host only).
    pub cwd: Option<std::path::PathBuf>,
    pub mouse: MouseMode,
    pub mouse_sgr: bool,
    pub autowrap: bool,
    pub origin: bool,
    pub title: Option<String>,
    pub title_dirty: bool,
    /// Text from an OSC 52 clipboard write, waiting for the view to put it on the clipboard.
    pub clipboard: Option<String>,
    /// Cursor shape and blink requested by the program (DECSCUSR); None = use the config.
    pub cursor_override: Option<(crate::config::CursorShape, bool)>,
    /// A BEL arrived; the view rings the bell and clears this.
    pub bell: bool,
    /// Colors set by the program (OSC 4/10/11/12); None = the configured ones. `colors_gen`
    /// changes on every set or reset so the renderer knows to repaint.
    pub dyn_fg: Option<u32>,
    pub dyn_bg: Option<u32>,
    pub dyn_cursor: Option<u32>,
    pub pal_override: Option<Box<[u32; 256]>>,
    pub colors_gen: u32,
    /// The resolved look of this window's profile (`.workflow/spec.md` §3.1).
    pub theme: crate::config::Theme,
    /// `build_palette_from(&theme.ansi)`, cached so queries and frames never rebuild it.
    pub base_palette: Box<[u32; 256]>,
    /// Bitmask of palette indices (0..256) explicitly set by OSC 4 (cleared by OSC 104).
    pal_set: [u64; 4],
    /// `cwd` changed through OSC 7 since the view last looked.
    pub cwd_dirty: bool,
    /// Pending `OSC 1337 ; SetProfile=...`, taken by the view.
    pub profile_request: Option<ProfileRequest>,
    /// Bytes to write back to the child (DSR, DA replies).
    pub reply: Vec<u8>,
    /// OSC 133 shell integration: the shell is sitting at a prompt (after mark A, before C).
    pub at_prompt: bool,
    /// Stable row id where the current prompt started (mark A).
    prompt_start: u64,
    /// Stable row ids of every prompt start (mark A), oldest first. Cleared by a reflow, which
    /// renumbers rows; the shell's redraw then marks the current prompt again.
    prompts: Vec<u64>,
    /// True once any OSC 133 mark has been seen (the shell has integration).
    pub integrated: bool,
    // combining cluster interning
    pool: Vec<Box<[char]>>,
    pool_map: HashMap<Box<[char]>, u16>,
    last_printed: Option<char>,
    // --- tmux support ---
    /// Physical cell size in pixels (CSI 14/16 t, TIOCSWINSZ).
    pub cell_px: (usize, usize),
    /// DECSET 69 (DECLRMM) and the DECSLRM margins (0 and cols - 1 unless set).
    pub left_right_margins: bool,
    left: usize,
    right: usize,
    /// IRM (CSI 4 h): printing shifts the rest of the line right.
    pub insert_mode: bool,
    /// DECSET 2031: report light/dark changes with `CSI ? 997 ; n n`.
    pub theme_events: bool,
    /// DECSET 1007: on the alternate screen the wheel sends arrow keys.
    pub alt_scroll: bool,
    pub app_keypad: bool,
    g0_acs: bool,
    g1_acs: bool,
    gl_is_g1: bool,
    /// xterm modifyOtherKeys level (CSI > 4 ; n m).
    pub modify_other_keys: u8,
    kitty_stack: Vec<u8>,
    alt_kitty_stack: Vec<u8>,
    title_stack: Vec<Option<String>>,
    /// Size of the main screen while the alternate one is shown (reflowed on return).
    main_dims: Option<(usize, usize)>,
    pub progress: ProgressState,
    pub progress_dirty: bool,
    /// (title, body) from OSC 9 / OSC 777, waiting for the view.
    pub notification: Option<(String, String)>,
    dcs_kind: DcsKind,
    dcs_buf: Vec<u8>,
}

impl Term {
    pub fn new(cols: usize, rows: usize, scrollback_max: usize) -> Term {
        let theme = crate::config::get().resolve_theme(None);
        let base_palette = Box::new(crate::gpu::build_palette_from(&theme.ansi));
        let mut t = Term {
            cols, rows,
            grid: (0..rows).map(|_| Row::new(cols, Color::DEFAULT)).collect(),
            alt_grid: Vec::new(),
            scrollback: VecDeque::new(), scrollback_wrapped: VecDeque::new(),
            scrollback_max, scrolled_total: 0,
            cur_row: 0, cur_col: 0, wrap_pending: false,
            attrs: 0, fg: Color::DEFAULT, bg: Color::DEFAULT,
            saved: Saved::default(), alt_saved: Saved::default(),
            top: 0, bot: rows - 1,
            tabs: vec![false; cols],
            on_alt: false, cursor_visible: true, app_cursor: false,
            bracketed_paste: false, focus_events: false, sync_since: None, cwd: None, mouse: MouseMode::Off, mouse_sgr: false,
            autowrap: true, origin: false,
            title: None, title_dirty: false, clipboard: None, bell: false,
            dyn_fg: None, dyn_bg: None, dyn_cursor: None, pal_override: None, colors_gen: 0, cursor_override: None,
            theme, base_palette,
            pal_set: [0; 4], cwd_dirty: false, profile_request: None,
            reply: Vec::new(), at_prompt: false, prompt_start: 0, prompts: Vec::new(), integrated: false,
            pool: Vec::new(), pool_map: HashMap::new(),
            last_printed: None,
            cell_px: (8, 16), left_right_margins: false, left: 0, right: cols - 1,
            insert_mode: false, theme_events: false, alt_scroll: true, app_keypad: false,
            g0_acs: false, g1_acs: false, gl_is_g1: false,
            modify_other_keys: 0, kitty_stack: Vec::new(), alt_kitty_stack: Vec::new(),
            title_stack: Vec::new(), main_dims: None,
            progress: ProgressState::None, progress_dirty: false, notification: None,
            dcs_kind: DcsKind::None, dcs_buf: Vec::new(),
        };
        t.reset_tabs();
        t
    }

    /// Switch to another profile's look. Program-set colors (OSC 4/10/11/12, DECSCUSR) stay on top of
    /// it; palette entries the program never set follow the new theme immediately.
    pub fn apply_theme(&mut self, theme: crate::config::Theme) {
        let theme_before = self.theme_code();
        self.theme = theme;
        self.base_palette = Box::new(crate::gpu::build_palette_from(&self.theme.ansi));
        if let Some(pal) = self.pal_override.as_mut() {
            for i in 0..16 {
                if self.pal_set[0] & (1u64 << i) == 0 { pal[i] = self.base_palette[i]; }
            }
        }
        self.colors_changed();
        if self.theme_events {
            let theme_after = self.theme_code();
            if theme_after != theme_before {
                self.reply.extend_from_slice(format!("\x1b[?997;{theme_after}n").as_bytes());
            }
        }
    }

    /// Active Kitty keyboard flags (only bit 0, "disambiguate", is implemented).
    pub fn kitty_flags(&self) -> u8 { self.kitty_stack.last().copied().unwrap_or(0) }

    /// Cmd+K: drop the scrollback and everything on screen except the current prompt (or the
    /// cursor line), which moves to the top so the shell stays consistent. Main screen only.
    pub fn clear_buffer(&mut self) {
        if self.on_alt { return; }
        self.scrollback.clear();
        self.scrollback_wrapped.clear();
        self.prompts.clear();
        let cur = self.cur_row;
        let start = if self.at_prompt && self.prompt_start >= self.scrolled_total {
            ((self.prompt_start - self.scrolled_total) as usize).min(cur)
        } else { cur };
        let keep: Vec<Row> = self.grid.drain(start..=cur).collect();
        let n = keep.len();
        self.grid = keep;
        while self.grid.len() < self.rows { self.grid.push(self.blank_row()); }
        self.cur_row = cur - start;
        self.prompt_start = self.scrolled_total;
        let _ = n;
        self.mark_all_dirty();
    }

    /// Row ids spanning everything worth selecting: all scrollback through the last used row.
    pub fn content_range(&self) -> ((u64, usize), (u64, usize)) {
        let first = if self.on_alt { self.scrolled_total } else { self.scrolled_total - self.scrollback.len() as u64 };
        let last_row = (0..self.rows).rev()
            .find(|&r| r <= self.cur_row || self.grid[r].cells.iter().any(|c| *c != Cell::BLANK))
            .unwrap_or(0);
        ((first, 0), (self.scrolled_total + last_row as u64, self.cols - 1))
    }

    fn record_prompt(&mut self, id: u64) {
        // A redraw of the same prompt (or a cleared screen) must not leave duplicates or stale ids.
        while self.prompts.last().is_some_and(|&l| l >= id) { self.prompts.pop(); }
        self.prompts.push(id);
        let base = self.scrolled_total - self.scrollback.len() as u64;
        let keep = self.prompts.partition_point(|&p| p < base);
        if keep > 0 && keep >= self.prompts.len() / 2 { self.prompts.drain(..keep); }
    }

    /// Nearest prompt row strictly above (`dir < 0`) or below (`dir > 0`) row id `from`.
    pub fn prompt_from(&self, from: u64, dir: i32) -> Option<u64> {
        let base = self.scrolled_total - self.scrollback.len() as u64;
        if dir < 0 {
            self.prompts.iter().rev().find(|&&p| p < from && p >= base).copied()
        } else {
            self.prompts.iter().find(|&&p| p > from).copied()
        }
    }

    /// Move to the next tab stop `n` times; with none left, stop at the last column.
    fn tab_forward(&mut self, n: usize) {
        let limit = if self.in_lr() { self.right } else { self.cols - 1 };
        for _ in 0..n {
            let mut c = self.cur_col + 1;
            while c < limit && !self.tabs[c] { c += 1; }
            self.cur_col = c.min(limit);
        }
        self.wrap_pending = false;
    }

    /// Move to the previous tab stop `n` times; with none left, stop at column 0.
    fn tab_back(&mut self, n: usize) {
        let lo = if self.in_lr() { self.left } else { 0 };
        for _ in 0..n {
            let mut c = self.cur_col.saturating_sub(1).max(lo);
            while c > lo && !self.tabs[c] { c -= 1; }
            self.cur_col = c;
        }
        self.wrap_pending = false;
    }

    /// Is the cursor between the left and right margins (always true without DECLRMM)?
    fn in_lr(&self) -> bool { self.cur_col >= self.left && self.cur_col <= self.right }

    /// Are the left/right margins narrower than the screen?
    fn narrow(&self) -> bool { self.left > 0 || self.right < self.cols - 1 }

    /// Carriage return: to the left margin when the cursor is inside the margins.
    fn carriage_return(&mut self) {
        self.cur_col = if self.left_right_margins && self.cur_col >= self.left { self.left } else { 0 };
        self.wrap_pending = false;
    }

    /// Blank any half of a wide char whose other half is gone, on one row.
    fn fix_pairs(&mut self, row: usize) {
        let cells = &mut self.grid[row].cells;
        let n = cells.len();
        for c in 0..n {
            let a = cells[c].attrs;
            if a & WIDE != 0 && !(c + 1 < n && cells[c + 1].attrs & WIDE_CONT != 0) { cells[c] = Cell::BLANK; }
            else if a & WIDE_CONT != 0 && !(c > 0 && cells[c - 1].attrs & WIDE != 0) { cells[c] = Cell::BLANK; }
        }
    }

    fn reset_tabs(&mut self) {
        for (i, t) in self.tabs.iter_mut().enumerate() { *t = i % 8 == 0; }
    }

    pub fn cluster(&self, ext: u16) -> &[char] {
        if ext == 0 { &[] } else { self.pool.get(ext as usize - 1).map_or(&[], |b| &b[..]) }
    }

    fn intern(&mut self, cluster: Vec<char>) -> u16 {
        let key: Box<[char]> = cluster.into_boxed_slice();
        if let Some(&i) = self.pool_map.get(&key) { return i; }
        if self.pool.len() >= u16::MAX as usize - 1 { return 0; }
        self.pool.push(key.clone());
        let i = self.pool.len() as u16;
        self.pool_map.insert(key, i);
        i
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        if cols == self.cols && rows == self.rows { return; }
        // Min 2 columns so a double-width char always fits on a row.
        let (cols, rows) = (cols.max(2), rows.max(1));
        if !self.on_alt {
            // Main screen: reflow soft-wrapped lines to the new width, like iTerm2.
            self.reflow(cols, rows);
        } else {
            // Alt screen apps redraw themselves on SIGWINCH; just crop/pad. The saved main screen
            // (`alt_grid`) is left alone: it is reflowed once, when the app leaves.
            self.grid.truncate(rows);
            for r in self.grid.iter_mut() {
                r.cells.resize(cols, Cell::BLANK);
                if r.cells.last().is_some_and(|c| c.attrs & WIDE != 0) { *r.cells.last_mut().unwrap() = Cell::BLANK; }
                r.dirty = true;
            }
            while self.grid.len() < rows { self.grid.push(Row::new(cols, Color::DEFAULT)); }
        }
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bot = rows - 1;
        self.left = 0;
        self.right = cols - 1;
        self.tabs.resize(cols, false);
        self.reset_tabs();
        self.cur_row = self.cur_row.min(rows - 1);
        self.cur_col = self.cur_col.min(cols - 1);
        self.wrap_pending = false;
    }

    fn push_scrollback(&mut self, mut cells: Vec<Cell>, wrapped: bool) {
        self.scrolled_total += 1;
        if self.scrollback_max == 0 { return; }
        // Store only up to the last non-blank cell: typical lines are far shorter than the
        // window, and readers treat missing cells as blank.
        // Never trim a soft-wrapped row: its trailing space is real content, not padding.
        if !wrapped {
            cells.truncate(cells.iter().rposition(|c| *c != Cell::BLANK).map_or(0, |i| i + 1));
        }
        cells.shrink_to_fit();
        if self.scrollback.len() >= self.scrollback_max {
            self.scrollback.pop_front();
            self.scrollback_wrapped.pop_front();
        }
        self.scrollback.push_back(cells);
        self.scrollback_wrapped.push_back(wrapped);
    }


    /// Row by stable id (scrollback or live grid).
    pub fn row_by_id(&self, id: u64) -> Option<&[Cell]> {
        let sb = self.scrollback.len() as u64;
        let base = self.scrolled_total - sb;
        let l = id.checked_sub(base)?;
        if l < sb { Some(&self.scrollback[l as usize]) }
        else { self.grid.get((l - sb) as usize).map(|r| &r.cells[..]) }
    }

    /// Whether the row soft-wrapped into the following row.
    pub fn row_wrapped(&self, id: u64) -> bool {
        let sb = self.scrollback.len() as u64;
        let Some(l) = id.checked_sub(self.scrolled_total - sb) else { return false };
        if l < sb { self.scrollback_wrapped[l as usize] }
        else { self.grid.get((l - sb) as usize).is_some_and(|r| r.wrapped) }
    }

    /// Text between two (row id, col) positions, both inclusive. Trailing blanks trimmed per line.
    pub fn text_range(&self, s: (u64, usize), e: (u64, usize)) -> String {
        let mut out = String::new();
        for id in s.0..=e.0 {
            let Some(row) = self.row_by_id(id) else { continue };
            let mut line = String::new();
            if !row.is_empty() {
                let c0 = if id == s.0 { s.1 } else { 0 };
                let c1 = if id == e.0 { e.1 } else { row.len() - 1 }.min(row.len() - 1);
                for cell in row.iter().take(c1 + 1).skip(c0) {
                    if cell.attrs & (WIDE_CONT | WRAP_PAD) != 0 { continue; }
                    line.push(cell.ch);
                    line.extend(self.cluster(cell.ext));
                }
            }
            // A soft-wrapped row continues on the next one: keep its spaces, add no newline.
            let joined = id != e.0 && self.row_wrapped(id);
            out.push_str(if joined { &line } else { line.trim_end() });
            if id != e.0 && !joined { out.push('\n'); }
        }
        out
    }

    /// Text of a rectangle: rows `ids.0..=ids.1`, columns `cols.0..=cols.1` on every row.
    pub fn text_rect(&self, ids: (u64, u64), cols: (usize, usize)) -> String {
        let mut lines = Vec::new();
        for id in ids.0..=ids.1 {
            let mut line = String::new();
            if let Some(row) = self.row_by_id(id) {
                for cell in row.iter().take(cols.1 + 1).skip(cols.0) {
                    if cell.attrs & (WIDE_CONT | WRAP_PAD) != 0 { continue; }
                    line.push(cell.ch);
                    line.extend(self.cluster(cell.ext));
                }
            }
            lines.push(line.trim_end().to_string());
        }
        lines.join("\n")
    }

    /// Inclusive column bounds of the "word" under `col` (run of non-space, non-bracket cells).
    pub fn word_bounds(&self, id: u64, col: usize) -> (usize, usize) {
        let Some(row) = self.row_by_id(id) else { return (col, col) };
        let is_word = |c: &Cell| !c.ch.is_whitespace() && !"\"'`()[]{}<>|,;".contains(c.ch);
        let col = col.min(row.len().saturating_sub(1));
        if row.is_empty() || !is_word(&row[col]) { return (col, col); }
        let (mut a, mut b) = (col, col);
        while a > 0 && is_word(&row[a - 1]) { a -= 1; }
        while b + 1 < row.len() && is_word(&row[b + 1]) { b += 1; }
        (a, b)
    }

    /// Build cells for IME pre-edit text (zero-width marks attach to the previous cell).
    pub fn make_cells(&mut self, text: &str, attrs: u16) -> Vec<Cell> {
        let mut out: Vec<Cell> = Vec::new();
        for ch in text.chars() {
            match ch.width() {
                Some(0) | None => {
                    // attach to the last non-continuation cell
                    let Some(i) = out.iter().rposition(|c| c.attrs & WIDE_CONT == 0) else { continue };
                    let mut cl = self.cluster(out[i].ext).to_vec();
                    if cl.len() < 8 { cl.push(ch); out[i].ext = self.intern(cl); }
                }
                Some(w) => {
                    out.push(Cell { ch, attrs: attrs | if w == 2 { WIDE } else { 0 }, ..Cell::BLANK });
                    if w == 2 { out.push(Cell { ch: ' ', attrs: attrs | WIDE_CONT, ..Cell::BLANK }); }
                }
            }
        }
        out
    }


    /// Re-wrap scrollback + screen to `new_cols`, keep the cursor on the same character,
    /// and refill the screen from the bottom (pulling history back in when the window grows).
    fn reflow(&mut self, new_cols: usize, new_rows: usize) {
        if new_cols != self.cols { self.prompts.clear(); }
        let sb = self.scrollback.len();
        // Last screen row that matters: the cursor row or the last row with content.
        let used = (0..self.grid.len()).rev()
            .find(|&r| r == self.cur_row || self.grid[r].wrapped || self.grid[r].cells.iter().any(|c| *c != Cell::BLANK))
            .unwrap_or(0)
            .max(self.cur_row.min(self.grid.len() - 1));

        // Rows that must NOT be reflowed ("fixed block"). A shell redraws its prompt on resize by
        // moving up the number of rows the prompt occupied at the OLD width, so those rows must
        // keep their layout or the shell will move up too far and erase output.
        //  - With OSC 133 marks: the whole prompt, from its start row to the cursor's line.
        //  - Without marks: the cursor's own logical line, but only when widening.
        let cursor_i = sb + self.cur_row;
        let wrapped_at = |i: usize| -> bool {
            if i < sb { self.scrollback_wrapped[i] } else { self.grid.get(i - sb).is_some_and(|r| r.wrapped) }
        };
        let line_start = |mut i: usize| { while i > 0 && wrapped_at(i - 1) { i -= 1; } i };
        let line_end = |mut i: usize| { while i + 1 < sb + self.grid.len() && wrapped_at(i) { i += 1; } i };
        let base = self.scrolled_total - sb as u64;
        let fixed: Option<(usize, usize)> = if self.at_prompt && self.prompt_start >= base
            && ((self.prompt_start - base) as usize) <= cursor_i {
            Some(((self.prompt_start - base) as usize, line_end(cursor_i)))
        } else if new_cols > self.cols {
            Some((line_start(cursor_i), line_end(cursor_i)))
        } else { None };

        // 1. Join soft-wrapped rows into logical lines. Track the cursor in logical coordinates.
        let mut lines: Vec<Vec<Cell>> = Vec::new();
        let (mut cursor_line, mut cursor_off) = (usize::MAX, 0usize);
        let mut block: Vec<(Vec<Cell>, bool)> = Vec::new();
        let mut block_at = usize::MAX; // index into `lines` where the fixed block goes
        let mut open = false;
        for i in 0..sb + used.max(fixed.map_or(0, |f| f.1.saturating_sub(sb))) + 1 {
            let (cells, wrapped): (&[Cell], bool) = if i < sb {
                (&self.scrollback[i], self.scrollback_wrapped[i])
            } else {
                let r = &self.grid[i - sb];
                (&r.cells, r.wrapped)
            };
            if fixed.is_some_and(|(fa, fb)| i >= fa && i <= fb) {
                if block_at == usize::MAX { block_at = lines.len(); }
                block.push((cells.to_vec(), wrapped));
                open = false;
                continue;
            }
            if !open { lines.push(Vec::new()); }
            let idx = lines.len() - 1;
            let line = &mut lines[idx];
            if i == cursor_i {
                cursor_line = idx;
                cursor_off = line.len() + self.cur_col;
            }
            if wrapped {
                line.extend(cells.iter().filter(|c| c.attrs & WRAP_PAD == 0));
            } else {
                let n = cells.iter().rposition(|c| *c != Cell::BLANK).map_or(0, |k| k + 1);
                line.extend(cells[..n].iter().filter(|c| c.attrs & WRAP_PAD == 0));
            }
            open = wrapped;
        }
        // Cursor row index inside the block, if it is there.
        let block_cursor = fixed.filter(|&(fa, fb)| cursor_i >= fa && cursor_i <= fb).map(|(fa, _)| cursor_i - fa);

        // The cursor may sit past the end of the stored text (e.g. after a prompt's trailing
        // space, which is trimmed). Pad the line so the cursor still has a cell to land on.
        if let Some(l) = lines.get_mut(cursor_line) {
            if l.len() < cursor_off { l.resize(cursor_off, Cell::BLANK); }
        }

        // 2. Re-wrap every logical line at the new width; place the fixed block in order.
        let mut out: Vec<(Vec<Cell>, bool)> = Vec::new();
        let mut cursor_new = (0usize, 0usize);
        let has_block = !block.is_empty();
        let mut emitted = false;
        let mut emit_block = |out: &mut Vec<(Vec<Cell>, bool)>, cursor_new: &mut (usize, usize)| {
            for (j, (cells, wrapped)) in std::mem::take(&mut block).into_iter().enumerate() {
                let mut cells = cells;
                if block_cursor == Some(j) { *cursor_new = (out.len(), self.cur_col.min(new_cols - 1)); }
                if cells.len() > new_cols {
                    cells.truncate(new_cols); // shell will repaint; never split a wide char
                    if cells.last().is_some_and(|c| c.attrs & WIDE != 0) { *cells.last_mut().unwrap() = Cell::BLANK; }
                } else if wrapped {
                    // Padding of a wrapped row is layout, not content: copy must skip it.
                    cells.resize(new_cols, Cell { attrs: WRAP_PAD, ..Cell::BLANK });
                }
                out.push((cells, wrapped));
            }
        };
        for (li, line) in lines.iter().enumerate() {
            if li == block_at && !emitted { emit_block(&mut out, &mut cursor_new); emitted = true; }
            let mut row: Vec<Cell> = Vec::with_capacity(new_cols);
            let mut i = 0;
            loop {
                let at_cursor = li == cursor_line && i == cursor_off;
                if i >= line.len() && !at_cursor { break; }
                let w = if i < line.len() && line[i].attrs & WIDE != 0 { 2 } else { 1 };
                if row.len() + w > new_cols {
                    // Wide char doesn't fit: leave a pad cell so copy doesn't see a space.
                    while row.len() < new_cols { row.push(Cell { attrs: WRAP_PAD, ..Cell::BLANK }); }
                    out.push((std::mem::replace(&mut row, Vec::with_capacity(new_cols)), true));
                }
                if at_cursor { cursor_new = (out.len(), row.len()); }
                if i >= line.len() { break; }
                row.push(line[i]);
                if w == 2 { row.push(line.get(i + 1).copied().unwrap_or(Cell { ch: ' ', attrs: WIDE_CONT, ..Cell::BLANK })); i += 1; }
                i += 1;
            }
            out.push((row, false));
        }
        if has_block && !emitted { emit_block(&mut out, &mut cursor_new); }

        // 3. Last `new_rows` rows become the screen; the rest becomes scrollback.
        let start = out.len().saturating_sub(new_rows).min(cursor_new.0);
        self.scrollback.clear();
        self.scrollback_wrapped.clear();
        let mut tail = out.split_off(start);
        for (mut cells, wrapped) in out {
            if !wrapped {
                cells.truncate(cells.iter().rposition(|c| *c != Cell::BLANK).map_or(0, |k| k + 1));
            }
            cells.shrink_to_fit();
            self.scrollback.push_back(cells);
            self.scrollback_wrapped.push_back(wrapped);
        }
        while self.scrollback.len() > self.scrollback_max {
            self.scrollback.pop_front();
            self.scrollback_wrapped.pop_front();
        }
        // Keep ids valid: base = scrolled_total - scrollback.len() must not underflow.
        self.scrolled_total = self.scrolled_total.max(self.scrollback.len() as u64);

        tail.truncate(new_rows);
        self.grid = tail.into_iter().map(|(mut cells, wrapped)| {
            cells.resize(new_cols, Cell::BLANK);
            Row { cells, dirty: true, wrapped }
        }).collect();
        while self.grid.len() < new_rows { self.grid.push(Row::new(new_cols, Color::DEFAULT)); }
        self.cur_row = cursor_new.0 - start;
        self.cur_col = cursor_new.1.min(new_cols - 1);
        self.saved = Saved::default();
    }

    /// Case-insensitive substring search over scrollback and the screen (only the screen on the
    /// alternate buffer). Hits are sorted by row then column and do not overlap. A match never
    /// spans two rows, so a soft-wrapped line can hide a hit that straddles the wrap.
    pub fn find_all(&self, query: &str) -> Vec<Hit> {
        let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
        let mut hits = Vec::new();
        if needle.is_empty() { return hits; }
        let end = self.scrolled_total + self.rows as u64;
        let first = if self.on_alt { self.scrolled_total } else { self.scrolled_total - self.scrollback.len() as u64 };
        let mut hay: Vec<(char, usize, usize)> = Vec::new(); // (lowercased char, first col, last col)
        for id in first..end {
            let Some(row) = self.row_by_id(id) else { continue };
            hay.clear();
            for (col, cell) in row.iter().enumerate() {
                if cell.attrs & (WIDE_CONT | WRAP_PAD) != 0 { continue; }
                let last = col + usize::from(cell.attrs & WIDE != 0);
                let chars = std::iter::once(cell.ch).chain(self.cluster(cell.ext).iter().copied());
                for ch in chars.flat_map(char::to_lowercase) { hay.push((ch, col, last)); }
            }
            let mut i = 0;
            while i + needle.len() <= hay.len() {
                if hay[i..i + needle.len()].iter().zip(&needle).all(|(h, n)| h.0 == *n) {
                    hits.push((id, hay[i].1, hay[i + needle.len() - 1].2));
                    i += needle.len();
                } else {
                    i += 1;
                }
            }
        }
        hits
    }

    pub fn mark_all_dirty(&mut self) { for r in &mut self.grid { r.dirty = true; } }

    /// Heap bytes held by scrollback cell storage.
    #[cfg(test)]
    pub fn scrollback_bytes(&self) -> usize {
        self.scrollback.iter().map(|r| r.capacity() * std::mem::size_of::<Cell>()).sum()
    }

    fn blank_row(&self) -> Row { Row::new(self.cols, self.bg) }

    /// Scroll only columns `left..=right` of rows `top..=bot` (DECLRMM). Never feeds scrollback.
    fn scroll_cols(&mut self, up: bool, n: usize) {
        let (top, bot, l, r) = (self.top, self.bot, self.left, self.right);
        let n = n.min(bot - top + 1);
        let bg = Cell { bg: self.bg, ..Cell::BLANK };
        let copy = |grid: &mut [Row], dst: usize, src: usize| {
            if dst < src {
                let (a, b) = grid.split_at_mut(src);
                a[dst].cells[l..=r].copy_from_slice(&b[0].cells[l..=r]);
            } else {
                let (a, b) = grid.split_at_mut(dst);
                b[0].cells[l..=r].copy_from_slice(&a[src].cells[l..=r]);
            }
        };
        if up {
            for row in top..bot + 1 - n { copy(&mut self.grid, row, row + n); }
            for row in bot + 1 - n..=bot { self.grid[row].cells[l..=r].fill(bg); }
        } else {
            for row in (top + n..=bot).rev() { copy(&mut self.grid, row, row - n); }
            for row in top..top + n { self.grid[row].cells[l..=r].fill(bg); }
        }
        for row in top..=bot {
            self.fix_pairs(row);
            let rw = &mut self.grid[row];
            rw.wrapped = false;
            rw.dirty = true;
        }
    }

    fn scroll_up(&mut self, n: usize) {
        if self.narrow() { return self.scroll_cols(true, n); }
        let n = n.min(self.bot - self.top + 1);
        for _ in 0..n {
            let blank = self.blank_row();
            let old = self.grid.remove(self.top);
            if self.top == 0 && !self.on_alt { self.push_scrollback(old.cells, old.wrapped); }
            self.grid.insert(self.bot, blank);
        }
        for r in &mut self.grid[self.top..=self.bot] { r.dirty = true; }
    }

    fn scroll_down(&mut self, n: usize) {
        if self.narrow() { return self.scroll_cols(false, n); }
        let n = n.min(self.bot - self.top + 1);
        for _ in 0..n {
            let blank = self.blank_row();
            self.grid.remove(self.bot);
            self.grid.insert(self.top, blank);
        }
        for r in &mut self.grid[self.top..=self.bot] { r.dirty = true; }
    }

    fn linefeed(&mut self) {
        if self.cur_row == self.bot {
            // With margins, a cursor outside them cannot scroll the region.
            if !(self.narrow() && !self.in_lr()) { self.scroll_up(1); }
        } else if self.cur_row + 1 < self.rows { self.cur_row += 1; }
    }

    fn reverse_index(&mut self) {
        if self.cur_row == self.top {
            if !(self.narrow() && !self.in_lr()) { self.scroll_down(1); }
        } else if self.cur_row > 0 { self.cur_row -= 1; }
    }

    fn erase_cells(&mut self, row: usize, from: usize, to: usize) {
        let bg = self.bg;
        let r = &mut self.grid[row];
        for c in &mut r.cells[from..to.min(self.cols)] { *c = Cell { bg, ..Cell::BLANK }; }
        if to >= self.cols { r.wrapped = false; }
        r.dirty = true;
    }

    fn put(&mut self, ch: char, width: usize) {
        // Inside the margins text wraps at the right margin and continues at the left one.
        let full = !self.narrow();
        let inside = self.in_lr();
        let r_edge = if inside { self.right } else { self.cols - 1 };
        let wrap_col = if inside { self.left } else { 0 };
        if self.wrap_pending {
            if self.autowrap {
                self.grid[self.cur_row].dirty = true;
                if full { self.grid[self.cur_row].wrapped = true; }
                self.cur_col = wrap_col;
                self.linefeed();
            }
            self.wrap_pending = false;
        }
        if self.cur_col + width > r_edge + 1 {
            // Wide char doesn't fit before the right edge: wrap first.
            if !self.autowrap { return; }
            let (r, c) = (self.cur_row, self.cur_col);
            if c > 0 && self.grid[r].cells[c].attrs & WIDE_CONT != 0 { self.grid[r].cells[c - 1] = Cell::BLANK; }
            self.erase_cells(r, c, r_edge + 1);
            if full {
                for cell in &mut self.grid[r].cells[c..] { cell.attrs |= WRAP_PAD; }
                self.grid[r].wrapped = true;
            }
            self.fix_pairs(r);
            self.cur_col = wrap_col;
            self.linefeed();
        }
        if self.insert_mode { self.insert_blanks(self.cur_row, self.cur_col, r_edge, width); }
        let (row, col) = (self.cur_row, self.cur_col);
        // Overwriting half of a wide char blanks its partner.
        let cells = &mut self.grid[row].cells;
        if cells[col].attrs & WIDE_CONT != 0 && col > 0 { cells[col - 1] = Cell::BLANK; }
        if cells[col].attrs & WIDE != 0 && col + 1 < self.cols { cells[col + 1] = Cell::BLANK; }
        let base = self.attrs & !(WIDE | WIDE_CONT);
        cells[col] = Cell { ch, ext: 0, attrs: base | if width == 2 { WIDE } else { 0 }, fg: self.fg, bg: self.bg };
        if width == 2 {
            if col + 2 < self.cols && cells[col + 2].attrs & WIDE_CONT != 0 { cells[col + 2] = Cell::BLANK; }
            cells[col + 1] = Cell { ch: ' ', ext: 0, attrs: base | WIDE_CONT, fg: self.fg, bg: self.bg };
        }
        self.grid[row].dirty = true;
        if col + width > r_edge { self.cur_col = r_edge; self.wrap_pending = true; }
        else { self.cur_col = col + width; }
    }

    /// Shift `col..=edge` of a row right by `n` cells (dropping what falls off the edge) and blank
    /// the gap, never leaving half of a wide char behind. Used by IRM and ICH.
    fn insert_blanks(&mut self, row: usize, col: usize, edge: usize, n: usize) {
        if col > edge { return; }
        let n = n.min(edge - col + 1);
        let blank = Cell { bg: self.bg, ..Cell::BLANK };
        let cells = &mut self.grid[row].cells;
        if col > 0 && cells[col].attrs & WIDE_CONT != 0 { cells[col - 1] = Cell::BLANK; cells[col] = Cell::BLANK; }
        if edge + 1 - col > n { cells.copy_within(col..=edge - n, col + n); }
        cells[col..col + n].fill(blank);
        self.grid[row].dirty = true;
        self.fix_pairs(row);
    }

    /// Delete `n` cells at `col`, pulling `col + n..=edge` left and blanking the end (DCH).
    fn delete_cells(&mut self, row: usize, col: usize, edge: usize, n: usize) {
        if col > edge { return; }
        let n = n.min(edge - col + 1);
        let blank = Cell { bg: self.bg, ..Cell::BLANK };
        let cells = &mut self.grid[row].cells;
        if edge + 1 - col > n { cells.copy_within(col + n..=edge, col); }
        cells[edge + 1 - n..=edge].fill(blank);
        self.grid[row].dirty = true;
        self.fix_pairs(row);
    }

    /// Attach a zero-width char (Thai vowel/tone mark, VS, ZWJ...) to the previous cell.
    fn attach_combining(&mut self, ch: char) {
        let mut col = if self.wrap_pending { self.cur_col } else { self.cur_col.saturating_sub(1) };
        let row = self.cur_row;
        if self.grid[row].cells[col].attrs & WIDE_CONT != 0 && col > 0 { col -= 1; }
        let cell = self.grid[row].cells[col];
        if cell.ch == ' ' && cell.ext == 0 && self.cur_col == 0 && !self.wrap_pending { return; }
        let mut cluster: Vec<char> = self.cluster(cell.ext).to_vec();
        if cluster.len() >= 8 { return; } // pathological zalgo guard
        cluster.push(ch);
        let ext = self.intern(cluster);
        let c = &mut self.grid[row].cells[col];
        c.ext = ext;
        self.grid[row].dirty = true;
    }

    /// Grapheme joining: emoji ZWJ sequences, skin tone modifiers, flag pairs and VS16 belong to
    /// the previous cell instead of starting a new one. Returns true if `c` was consumed.
    fn join_cluster(&mut self, c: char) -> bool {
        let u = c as u32;
        let interesting = u == 0x200D || u == 0xFE0F || (0x1F3FB..=0x1F3FF).contains(&u)
            || (0x1F1E6..=0x1F1FF).contains(&u) || u >= 0x2190;
        if !interesting || (self.cur_col == 0 && !self.wrap_pending) { return false; }
        let row = self.cur_row;
        let mut col = if self.wrap_pending { self.cur_col } else { self.cur_col - 1 };
        if self.grid[row].cells[col].attrs & WIDE_CONT != 0 && col > 0 { col -= 1; }
        let cell = self.grid[row].cells[col];
        if cell.ch == ' ' && cell.ext == 0 { return false; }
        let base = cell.ch as u32;
        let wide = cell.attrs & WIDE != 0;
        let after_zwj = self.cluster(cell.ext).last() == Some(&'\u{200D}');
        if after_zwj && u >= 0x2190 && base >= 0x2190 || (0x1F3FB..=0x1F3FF).contains(&u) && wide {
            self.attach_combining(c);
            return true;
        }
        // Flag: two regional indicators fill one wide cell. VS16 makes a text symbol an emoji (wide).
        let pair = (0x1F1E6..=0x1F1FF).contains(&u) && (0x1F1E6..=0x1F1FF).contains(&base) && cell.ext == 0;
        let emoji = u == 0xFE0F && base >= 0xA9 && !self.cluster(cell.ext).contains(&c);
        // Widening takes one more cell, which must stay inside the margins the cursor is in.
        let r_edge = if col >= self.left && col <= self.right { self.right } else { self.cols - 1 };
        if (pair || emoji) && !wide && !self.wrap_pending && col + 1 == self.cur_col && col + 1 <= r_edge {
            let mut cluster: Vec<char> = self.cluster(cell.ext).to_vec();
            cluster.push(c);
            let ext = self.intern(cluster);
            let cells = &mut self.grid[row].cells;
            if cells[col + 1].attrs & WIDE != 0 && col + 2 < self.cols { cells[col + 2] = Cell::BLANK; }
            if col + 2 < self.cols && cells[col + 2].attrs & WIDE_CONT != 0 { cells[col + 2] = Cell::BLANK; }
            let b = cell.attrs & !(WIDE | WIDE_CONT);
            cells[col].ext = ext;
            cells[col].attrs |= WIDE;
            cells[col + 1] = Cell { ch: ' ', ext: 0, attrs: b | WIDE_CONT, fg: cell.fg, bg: cell.bg };
            self.grid[row].dirty = true;
            if col + 1 >= r_edge { self.cur_col = r_edge; self.wrap_pending = true; }
            else { self.cur_col = col + 2; }
            return true;
        }
        false
    }

    fn sgr(&mut self, params: &Params) {
        // Work on parameter groups: `4:3` is one group (code 4, sub-parameter 3), `38;2;r;g;b` is
        // five groups. Sub-parameters never leak into the next code.
        let groups: Vec<&[u16]> = params.iter().collect();
        if groups.is_empty() { self.attrs = 0; self.fg = Color::DEFAULT; self.bg = Color::DEFAULT; return; }
        let set_ul = |attrs: &mut u16, style: u16| *attrs = (*attrs & !UL_MASK) | UNDERLINE | style << UL_SHIFT;
        let mut i = 0;
        while i < groups.len() {
            let g = groups[i];
            let p = g[0];
            i += 1;
            match p {
                0 => { self.attrs = 0; self.fg = Color::DEFAULT; self.bg = Color::DEFAULT; }
                1 => self.attrs |= BOLD,
                2 => self.attrs |= DIM,
                3 => self.attrs |= ITALIC,
                4 => match if g.len() >= 3 && g[1] == 0 { Some(&g[2]) } else { g.get(1) } {
                    None | Some(1) => set_ul(&mut self.attrs, UL_SINGLE),
                    Some(0) => self.attrs &= !(UNDERLINE | UL_MASK),
                    Some(2) => set_ul(&mut self.attrs, UL_DOUBLE),
                    Some(3) => set_ul(&mut self.attrs, UL_CURLY),
                    Some(4) => set_ul(&mut self.attrs, UL_DOTTED),
                    Some(5) => set_ul(&mut self.attrs, UL_DASHED),
                    Some(_) => set_ul(&mut self.attrs, UL_SINGLE),
                },
                5 | 6 => self.attrs |= BLINK,
                7 => self.attrs |= INVERSE,
                8 => self.attrs |= CONCEAL,
                9 => self.attrs |= STRIKE,
                21 => set_ul(&mut self.attrs, UL_DOUBLE),
                22 => self.attrs &= !(BOLD | DIM),
                23 => self.attrs &= !ITALIC,
                24 => self.attrs &= !(UNDERLINE | UL_MASK),
                25 => self.attrs &= !BLINK,
                27 => self.attrs &= !INVERSE,
                28 => self.attrs &= !CONCEAL,
                29 => self.attrs &= !STRIKE,
                30..=37 => self.fg = Color::idx((p - 30) as u8),
                39 => self.fg = Color::DEFAULT,
                40..=47 => self.bg = Color::idx((p - 40) as u8),
                49 => self.bg = Color::DEFAULT,
                90..=97 => self.fg = Color::idx((p - 90 + 8) as u8),
                100..=107 => self.bg = Color::idx((p - 100 + 8) as u8),
                // 58 sets the underline color. A cell has no room for one, so the color is parsed
                // (to keep the following codes in sync) and the underline uses the text color.
                38 | 48 | 58 => {
                    let (c, used) = ext_color(g, &groups[i..]);
                    i += used;
                    if let Some(c) = c {
                        if p == 38 { self.fg = c } else if p == 48 { self.bg = c }
                    }
                }
                _ => {}
            }
        }
    }

    fn set_mode(&mut self, params: &Params, private: bool, on: bool) {
        for p in params.iter().flat_map(|p| p.iter().copied()) {
            if !private {
                if p == 4 { self.insert_mode = on; }
                continue;
            }
            match p {
                1 => self.app_cursor = on,
                6 => { self.origin = on; self.goto(0, 0); }
                7 => self.autowrap = on,
                // AT&T 610 blink: only edits the blink of a cursor style the program already chose,
                // so tmux's `?12l` on detach never overrides the user's `cursor_blink`.
                12 => if let Some((shape, _)) = self.cursor_override { self.cursor_override = Some((shape, on)); },
                25 => self.cursor_visible = on,
                69 => {
                    self.left_right_margins = on;
                    if !on { self.left = 0; self.right = self.cols - 1; }
                }
                1007 => self.alt_scroll = on,
                2031 => self.theme_events = on,
                1000 => self.mouse = if on { MouseMode::Press } else { MouseMode::Off },
                1002 => self.mouse = if on { MouseMode::Drag } else { MouseMode::Off },
                1003 => self.mouse = if on { MouseMode::Motion } else { MouseMode::Off },
                1006 => self.mouse_sgr = on,
                1004 => self.focus_events = on,
                2004 => self.bracketed_paste = on,
                2026 => self.sync_since = if on { Some(std::time::Instant::now()) } else { None },
                47 | 1047 => self.switch_alt(on, false),
                1048 => if on { self.saved = self.save_cursor() } else { self.restore_cursor(self.saved) },
                1049 => self.switch_alt(on, true),
                _ => {}
            }
        }
    }

    fn save_cursor(&self) -> Saved {
        Saved {
            row: self.cur_row, col: self.cur_col, attrs: self.attrs, fg: self.fg, bg: self.bg,
            origin: self.origin, g0_acs: self.g0_acs, g1_acs: self.g1_acs, gl_is_g1: self.gl_is_g1,
            wrap_pending: self.wrap_pending,
        }
    }
    fn restore_cursor(&mut self, s: Saved) {
        self.cur_row = s.row.min(self.rows - 1);
        self.cur_col = s.col.min(self.cols - 1);
        self.attrs = s.attrs; self.fg = s.fg; self.bg = s.bg;
        self.origin = s.origin;
        self.g0_acs = s.g0_acs; self.g1_acs = s.g1_acs; self.gl_is_g1 = s.gl_is_g1;
        self.wrap_pending = s.wrap_pending;
    }

    fn switch_alt(&mut self, on: bool, save: bool) {
        if on == self.on_alt { return; }
        if on {
            // Save first, while origin / charset still describe the main screen.
            if save { self.alt_saved = self.save_cursor(); }
            self.main_dims = Some((self.cols, self.rows));
            self.wrap_pending = false;
            self.origin = false;
            self.left = 0; self.right = self.cols - 1;
            // Each screen has its own keyboard-protocol stack.
            std::mem::swap(&mut self.kitty_stack, &mut self.alt_kitty_stack);
            self.kitty_stack.clear();
            let blank: Vec<Row> = (0..self.rows).map(|_| Row::new(self.cols, Color::DEFAULT)).collect();
            self.alt_grid = std::mem::replace(&mut self.grid, blank);
            self.on_alt = true;
            self.top = 0; self.bot = self.rows - 1;
            self.mark_all_dirty();
        } else {
            self.grid = std::mem::take(&mut self.alt_grid); // frees alt memory when unused
            self.on_alt = false;
            std::mem::swap(&mut self.kitty_stack, &mut self.alt_kitty_stack);
            // A program that died inside the alternate screen must not leave these behind.
            self.left_right_margins = false;
            self.set_progress(ProgressState::None);
            let (new_c, new_r) = (self.cols, self.rows);
            match self.main_dims.take() {
                Some((old_c, old_r)) if (old_c, old_r) != (new_c, new_r) => {
                    // The window was resized while the alternate screen was up: bring the saved main
                    // screen back at its old size and reflow it once.
                    self.cols = old_c; self.rows = old_r;
                    if save { let s = self.alt_saved; self.restore_cursor(s); }
                    else { self.cur_row = self.cur_row.min(old_r - 1); self.cur_col = self.cur_col.min(old_c - 1); }
                    self.reflow(new_c, new_r);
                    self.cols = new_c; self.rows = new_r;
                    self.tabs.resize(new_c, false);
                    self.reset_tabs();
                }
                _ => if save { let s = self.alt_saved; self.restore_cursor(s); },
            }
            self.top = 0; self.bot = self.rows - 1;
            self.left = 0; self.right = self.cols - 1;
            self.wrap_pending = false;
            self.mark_all_dirty();
        }
    }

    fn goto(&mut self, row: usize, col: usize) {
        if self.origin {
            self.cur_row = (self.top + row).min(self.bot);
            self.cur_col = (self.left + col).min(self.right);
        } else {
            self.cur_row = row.min(self.rows - 1);
            self.cur_col = col.min(self.cols - 1);
        }
        self.wrap_pending = false;
    }

    /// Set the OSC 9;4 progress state; the view is told only when it really changed.
    fn set_progress(&mut self, p: ProgressState) {
        if self.progress != p { self.progress = p; self.progress_dirty = true; }
    }

    /// 1 = dark, 2 = light, from the luminance of the background in use (`CSI ? 996 n`, DECSET 2031).
    fn theme_code(&self) -> u8 {
        let rgb = self.dyn_bg.unwrap_or(self.theme.background);
        let (r, g, b) = ((rgb >> 16) & 255, (rgb >> 8) & 255, rgb & 255);
        if (299 * r + 587 * g + 114 * b) / 1000 < 128 { 1 } else { 2 }
    }

    /// DEC Special Graphics: map `c` when the active character set is the line-drawing one.
    fn map_acs(&self, c: char) -> char {
        if !((self.gl_is_g1 && self.g1_acs) || (!self.gl_is_g1 && self.g0_acs)) { return c; }
        match c {
            'j' => '┘', 'k' => '┐', 'l' => '┌', 'm' => '└', 'n' => '┼', 'q' => '─', 't' => '├', 'u' => '┤',
            'v' => '┴', 'w' => '┬', 'x' => '│', '`' => '◆', 'a' => '▒', 'f' => '°', 'g' => '±', 'o' => '⎺',
            'p' => '⎻', 'r' => '⎼', 's' => '⎽', 'y' => '≤', 'z' => '≥', '{' => 'π', '|' => '≠', '}' => '£',
            '~' => '·', '_' => ' ',
            _ => c,
        }
    }

    /// Soft terminal reset (DECSTR): modes, margins, attributes and charsets; not the screen.
    fn soft_reset(&mut self) {
        self.cursor_visible = true; self.origin = false; self.autowrap = true; self.insert_mode = false;
        self.app_cursor = false; self.app_keypad = false;
        self.left_right_margins = false;
        self.top = 0; self.bot = self.rows - 1; self.left = 0; self.right = self.cols - 1;
        self.attrs = 0; self.fg = Color::DEFAULT; self.bg = Color::DEFAULT;
        self.saved = Saved::default();
        self.g0_acs = false; self.g1_acs = false; self.gl_is_g1 = false;
        self.wrap_pending = false;
        self.modify_other_keys = 0;
        self.kitty_stack.clear();
        self.cursor_override = None;
    }

    /// The inclusive rectangle `(top, left, bottom, right)` of a DECFRA / DECERA / ... argument list
    /// starting at parameter `first` (Pt;Pl;Pb;Pr, 1-based, relative to the origin when it is on).
    /// None when it lies off-screen or is inverted.
    fn rect_args(&self, params: &Params, first: usize) -> Option<(usize, usize, usize, usize)> {
        let (r0, c0, h, w) = if self.origin { (self.top, self.left, self.bot - self.top + 1, self.right - self.left + 1) }
                             else { (0, 0, self.rows, self.cols) };
        let (pt, pl) = (arg(params, first, 1), arg(params, first + 1, 1));
        let (pb, pr) = (arg(params, first + 2, h).min(h), arg(params, first + 3, w).min(w));
        if pt > h || pl > w || pt > pb || pl > pr { return None; }
        Some((r0 + pt - 1, c0 + pl - 1, r0 + pb - 1, c0 + pr - 1))
    }

    /// Fill a rectangle with `cell`, then repair any wide char cut by its edges.
    fn fill_rect(&mut self, (t, l, b, r): (usize, usize, usize, usize), cell: Cell) {
        for row in t..=b {
            self.grid[row].cells[l..=r].fill(cell);
            if r >= self.cols - 1 { self.grid[row].wrapped = false; }
            self.grid[row].dirty = true;
            self.fix_pairs(row);
        }
    }

    /// DECRQSS reply for `m`: the current rendition as an SGR string.
    fn sgr_report(&self) -> String {
        let mut out = String::from("0");
        let a = self.attrs;
        for (bit, code) in [(BOLD, "1"), (DIM, "2"), (ITALIC, "3")] { if a & bit != 0 { out.push(';'); out.push_str(code); } }
        if a & UNDERLINE != 0 {
            let style = (a & UL_MASK) >> UL_SHIFT;
            if style == UL_SINGLE { out.push_str(";4"); } else { out.push_str(&format!(";4:{}", style + 1)); }
        }
        for (bit, code) in [(BLINK, "5"), (INVERSE, "7"), (CONCEAL, "8"), (STRIKE, "9")] { if a & bit != 0 { out.push(';'); out.push_str(code); } }
        for (c, base, bright, ext) in [(self.fg, 30, 90, 38), (self.bg, 40, 100, 48)] {
            let (tag, v) = (c.0 >> 24, c.0 & 0xffffff);
            match tag {
                1 if v < 8 => out.push_str(&format!(";{}", base + v)),
                1 if v < 16 => out.push_str(&format!(";{}", bright + v - 8)),
                1 => out.push_str(&format!(";{ext};5;{v}")),
                2 => out.push_str(&format!(";{ext};2;{};{};{}", v >> 16, (v >> 8) & 255, v & 255)),
                _ => {}
            }
        }
        out
    }

    /// XTGETTCAP: the value of one terminfo capability we answer for. `Some(None)` is a boolean.
    fn termcap(name: &str) -> Option<Option<String>> {
        let v = match name {
            "Tc" => return Some(None),
            "TN" => crate::config::get().term.clone(),
            "RGB" => "8/8/8".into(),
            "colors" => "256".into(),
            "Ms" => "\x1b]52;%p1%s;%p2%s\x07".into(),
            "Smulx" => "\x1b[4:%p1%dm".into(),
            "Sync" => "\x1b[?2026%?%p1%{1}%-%tl%eh%;".into(),
            "Ss" => "\x1b[%p1%d q".into(),
            "Se" => "\x1b[0 q".into(),
            "Cs" => "\x1b]12;%p1%s\x07".into(),
            "Cr" => "\x1b]112\x07".into(),
            "smxx" => "\x1b[9m".into(),
            "rmxx" => "\x1b[29m".into(),
            "sitm" => "\x1b[3m".into(),
            "ritm" => "\x1b[23m".into(),
            "Eneks" => "\x1b[>4;2m".into(),
            "Dseks" => "\x1b[>4m".into(),
            "Enmg" => "\x1b[?69h".into(),
            "Dsmg" => "\x1b[?69l".into(),
            "Clmg" => "\x1b[s".into(),
            "Swd" => "\x1b]7;".into(),
            "Spb" => "\x1b]9;4;%p1%d;%p2%d\x1b\\".into(),
            "Enfcs" => "\x1b[?1004h".into(),
            "Dsfcs" => "\x1b[?1004l".into(),
            "Enbp" => "\x1b[?2004h".into(),
            "Dsbp" => "\x1b[?2004l".into(),
            _ => return None,
        };
        Some(Some(v))
    }

}

/// Largest OSC 52 payload accepted (decoded bytes).
const OSC52_MAX: usize = 1 << 20;

/// Standard base64 (padding and whitespace optional). None on invalid input or if it exceeds `max`.
fn base64_decode(data: &[u8], max: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in data {
        let v = match b {
            b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62, b'/' => 63,
            b'=' | b' ' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            if out.len() > max { return None; }
        }
    }
    Some(out)
}

fn arg(params: &Params, n: usize, default: usize) -> usize {
    match params.iter().nth(n).and_then(|p| p.first()).copied() {
        Some(0) | None => default,
        Some(v) => v as usize,
    }
}

/// Parameter `i` (first sub-parameter) as sent, `None` when it is absent.
fn param_at(params: &Params, i: usize) -> Option<u16> {
    params.iter().nth(i).and_then(|p| p.first()).copied()
}

impl Perform for Term {
    fn print(&mut self, c: char) {
        let c = self.map_acs(c);
        if self.join_cluster(c) { return; }
        match c.width() {
            Some(0) | None => self.attach_combining(c),
            Some(w) => { self.put(c, w); self.last_printed = Some(c); }
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x08 => {
                if !(self.left_right_margins && self.cur_col == self.left) { self.cur_col = self.cur_col.saturating_sub(1); }
                self.wrap_pending = false;
            }
            0x07 => self.bell = true,
            0x09 => self.tab_forward(1),
            0x0A..=0x0C => { self.linefeed(); self.wrap_pending = false; }
            0x0D => self.carriage_return(),
            0x0E => self.gl_is_g1 = true,
            0x0F => self.gl_is_g1 = false,
            _ => {}
        }
    }

    fn hook(&mut self, params: &Params, inter: &[u8], ignore: bool, action: char) {
        self.dcs_buf.clear();
        // vte reports a DCS without parameters as a single 0.
        let no_params = params.is_empty() || (params.len() == 1 && param_at(params, 0) == Some(0));
        self.dcs_kind = match (!ignore && no_params, inter, action) {
            (true, b"+", 'q') => DcsKind::Xtgettcap,
            (true, b"$", 'q') => DcsKind::Decrqss,
            _ => DcsKind::None,
        };
    }

    fn put(&mut self, byte: u8) {
        if self.dcs_kind == DcsKind::None { return; }
        if self.dcs_buf.len() < DCS_MAX { self.dcs_buf.push(byte); }
        else { self.dcs_kind = DcsKind::None; self.dcs_buf.clear(); }
    }

    fn unhook(&mut self) {
        let buf = std::mem::take(&mut self.dcs_buf);
        match std::mem::take(&mut self.dcs_kind) {
            DcsKind::None => {}
            DcsKind::Xtgettcap => {
                for item in buf.split(|&b| b == b';') {
                    let orig = item;
                    let name = (|| {
                        if item.is_empty() || item.len() % 2 != 0 || !item.iter().all(u8::is_ascii_hexdigit) { return None; }
                        let bytes: Vec<u8> = item.chunks(2)
                            .map(|h| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap()).collect();
                        String::from_utf8(bytes).ok()
                    })();
                    let reply = match name.as_deref().and_then(Term::termcap) {
                        Some(None) => [&b"\x1bP1+r"[..], orig, b"\x1b\\"].concat(),
                        Some(Some(v)) => {
                            let hex: String = v.bytes().map(|b| format!("{b:02x}")).collect();
                            [&b"\x1bP1+r"[..], orig, b"=", hex.as_bytes(), b"\x1b\\"].concat()
                        }
                        None => [&b"\x1bP0+r"[..], orig, b"\x1b\\"].concat(),
                    };
                    self.reply.extend_from_slice(&reply);
                }
            }
            DcsKind::Decrqss => {
                use crate::config::CursorShape::*;
                let reply = match &buf[..] {
                    b" q" => {
                        let (shape, blink) = self.cursor_override.unwrap_or((self.theme.cursor_style, self.theme.cursor_blink));
                        let ps = match shape { Block => 1, Underline => 3, Bar => 5 } + if blink { 0 } else { 1 };
                        format!("\x1bP1$r{ps} q\x1b\\")
                    }
                    b"r" => format!("\x1bP1$r{};{}r\x1b\\", self.top + 1, self.bot + 1),
                    b"s" if self.left_right_margins => format!("\x1bP1$r{};{}s\x1b\\", self.left + 1, self.right + 1),
                    b"m" => format!("\x1bP1$r{}m\x1b\\", self.sgr_report()),
                    _ => "\x1bP0$r\x1b\\".to_string(),
                };
                self.reply.extend_from_slice(reply.as_bytes());
            }
        }
    }

    fn csi_dispatch(&mut self, params: &Params, inter: &[u8], _ignore: bool, action: char) {
        let private = inter.first() == Some(&b'?');
        let p0 = param_at(params, 0);
        if inter == b" " && action == 'q' {
            // DECSCUSR: 0 default, 1/2 block, 3/4 underline, 5/6 bar; odd = blinking.
            use crate::config::CursorShape::*;
            let ps = p0.unwrap_or(0);
            self.cursor_override = match ps {
                0 => None,
                1..=6 => Some((match ps { 1 | 2 => Block, 3 | 4 => Underline, _ => Bar }, ps % 2 == 1)),
                _ => self.cursor_override,
            };
            return;
        }
        if inter == b"?$" && action == 'p' {
            // DECRQM: report whether a private mode is set (1), reset (2) or unknown (0).
            let ps = p0.unwrap_or(0);
            let on = match ps {
                1 => Some(self.app_cursor), 6 => Some(self.origin), 7 => Some(self.autowrap),
                12 => Some(self.cursor_override.map_or(self.theme.cursor_blink, |(_, b)| b)),
                25 => Some(self.cursor_visible),
                47 | 1047 | 1049 => Some(self.on_alt),
                69 => Some(self.left_right_margins),
                1000 => Some(self.mouse == MouseMode::Press), 1002 => Some(self.mouse == MouseMode::Drag),
                1003 => Some(self.mouse == MouseMode::Motion), 1004 => Some(self.focus_events),
                1006 => Some(self.mouse_sgr), 1007 => Some(self.alt_scroll), 2004 => Some(self.bracketed_paste),
                2026 => Some(self.sync_since.is_some()),
                2031 => Some(self.theme_events),
                _ => None, // including 2027 (grapheme clustering): we don't offer to toggle it
            };
            let v = match on { Some(true) => 1, Some(false) => 2, None => 0 };
            self.reply.extend_from_slice(format!("\x1b[?{ps};{v}$y").as_bytes());
            return;
        }
        if inter == b">" {
            match action {
                // DA2: terminal type 1 (VT220-class), firmware 10, no ROM cartridge.
                'c' => self.reply.extend_from_slice(b"\x1b[>1;10;0c"),
                // XTVERSION (CSI > 0 q).
                'q' => self.reply.extend_from_slice(
                    format!("\x1bP>|mTerm {}\x1b\\", env!("CARGO_PKG_VERSION")).as_bytes()),
                // modifyOtherKeys: CSI > 4 ; n m sets it, CSI > 4 m or CSI > m turns it off.
                'm' => match p0 {
                    Some(4) => self.modify_other_keys = param_at(params, 1).unwrap_or(0).min(2) as u8,
                    None | Some(0) => self.modify_other_keys = 0,
                    _ => {}
                },
                // Kitty keyboard: push flags (only bit 0 is kept).
                'u' => {
                    if self.kitty_stack.len() >= 16 { self.kitty_stack.remove(0); }
                    self.kitty_stack.push((p0.unwrap_or(0) & 1) as u8);
                }
                _ => {}
            }
            return;
        }
        if private {
            match action {
                // XTQMODKEYS: report modifyOtherKeys (and never treat this as SGR).
                'm' if p0 == Some(4) => {
                    self.reply.extend_from_slice(format!("\x1b[>4;{}m", self.modify_other_keys).as_bytes());
                    return;
                }
                'm' => return,
                // Kitty keyboard query.
                'u' => {
                    self.reply.extend_from_slice(format!("\x1b[?{}u", self.kitty_flags()).as_bytes());
                    return;
                }
                // Theme query.
                'n' if p0 == Some(996) => {
                    self.reply.extend_from_slice(format!("\x1b[?997;{}n", self.theme_code()).as_bytes());
                    return;
                }
                _ => {}
            }
        }
        if inter == b"=" {
            match action {
                // DA3: unit id.
                'c' if matches!(p0, None | Some(0)) => self.reply.extend_from_slice(b"\x1bP!|00000000\x1b\\"),
                // Kitty keyboard: 1 set, 2 add bits, 3 clear bits.
                'u' => {
                    if self.kitty_stack.is_empty() { self.kitty_stack.push(0); }
                    let flags = (p0.unwrap_or(0) & 1) as u8;
                    let top = self.kitty_stack.last_mut().unwrap();
                    match param_at(params, 1).unwrap_or(1) { 1 => *top = flags, 2 => *top |= flags, 3 => *top &= !flags, _ => {} }
                }
                _ => {}
            }
            return;
        }
        if inter == b"<" {
            if action == 'u' {
                let n = arg(params, 0, 1).min(self.kitty_stack.len());
                self.kitty_stack.truncate(self.kitty_stack.len() - n);
            }
            return;
        }
        if inter == b"!" {
            if action == 'p' { self.soft_reset(); }
            return;
        }
        if inter == b"$" {
            match action {
                // DECRQM for ANSI modes: only IRM (4) is known.
                'p' => {
                    let ps = p0.unwrap_or(0);
                    let v = if ps == 4 { if self.insert_mode { 1 } else { 2 } } else { 0 };
                    self.reply.extend_from_slice(format!("\x1b[{ps};{v}$y").as_bytes());
                }
                // DECFRA: Pch ; Pt ; Pl ; Pb ; Pr
                'x' => {
                    let pch = match p0 { None | Some(0) => 32, Some(v) => v as u32 };
                    if !(32..=126).contains(&pch) && !(160..=255).contains(&pch) { return; }
                    let Some(rect) = self.rect_args(params, 1) else { return };
                    let ch = self.map_acs(char::from_u32(pch).unwrap_or(' '));
                    let attrs = self.attrs & !(WIDE | WIDE_CONT | WRAP_PAD);
                    self.fill_rect(rect, Cell { ch, ext: 0, attrs, fg: self.fg, bg: self.bg });
                }
                // DECERA: Pt ; Pl ; Pb ; Pr
                'z' => {
                    let Some(rect) = self.rect_args(params, 0) else { return };
                    self.fill_rect(rect, Cell { bg: self.bg, ..Cell::BLANK });
                }
                _ => {}
            }
            return;
        }
        if !inter.is_empty() && !private {
            return; // e.g. CSI SP q (cursor style) — ignored in v1
        }
        let n1 = arg(params, 0, 1);
        match action {
            'A' => { self.cur_row = self.cur_row.saturating_sub(n1).max(if self.cur_row >= self.top { self.top } else { 0 }); self.wrap_pending = false; }
            'B' | 'e' => { self.cur_row = (self.cur_row + n1).min(if self.cur_row <= self.bot { self.bot } else { self.rows - 1 }); self.wrap_pending = false; }
            'C' | 'a' => {
                let limit = if self.in_lr() { self.right } else { self.cols - 1 };
                self.cur_col = (self.cur_col + n1).min(limit); self.wrap_pending = false;
            }
            'D' => {
                let lo = if self.in_lr() { self.left } else { 0 };
                self.cur_col = self.cur_col.saturating_sub(n1).max(lo); self.wrap_pending = false;
            }
            'E' => { self.cur_row = (self.cur_row + n1).min(self.rows - 1); self.cur_col = 0; self.wrap_pending = false; }
            'F' => { self.cur_row = self.cur_row.saturating_sub(n1); self.cur_col = 0; self.wrap_pending = false; }
            'G' | '`' => {
                self.cur_col = if self.origin { (self.left + n1 - 1).min(self.right) } else { (n1 - 1).min(self.cols - 1) };
                self.wrap_pending = false;
            }
            'H' | 'f' => self.goto(n1 - 1, arg(params, 1, 1) - 1),
            'I' => self.tab_forward(n1),
            'Z' => self.tab_back(n1),
            // TBC: 0 clears the stop at the cursor, 3 clears all of them.
            'g' => match arg(params, 0, 0) {
                0 => if self.cur_col < self.tabs.len() { self.tabs[self.cur_col] = false; },
                3 => self.tabs.iter_mut().for_each(|t| *t = false),
                _ => {}
            },
            'd' => {
                let (r0, r1) = if self.origin { (self.top, self.bot) } else { (0, self.rows - 1) };
                self.cur_row = (r0 + n1 - 1).min(r1);
                self.wrap_pending = false;
            }
            'J' => {
                let (r, c) = (self.cur_row, self.cur_col);
                match arg(params, 0, 0).min(3) {
                    0 => { self.erase_cells(r, c, self.cols); for i in r + 1..self.rows { self.erase_cells(i, 0, self.cols); } }
                    1 => { for i in 0..r { self.erase_cells(i, 0, self.cols); } self.erase_cells(r, 0, c + 1); }
                    2 => for i in 0..self.rows { self.erase_cells(i, 0, self.cols); },
                    _ => { self.scrollback.clear(); self.scrollback_wrapped.clear(); }
                }
            }
            'K' => {
                let (r, c) = (self.cur_row, self.cur_col);
                match p0.unwrap_or(0) {
                    0 => self.erase_cells(r, c, self.cols),
                    1 => self.erase_cells(r, 0, c + 1),
                    _ => self.erase_cells(r, 0, self.cols),
                }
            }
            'L' | 'M' if self.cur_row >= self.top && self.cur_row <= self.bot && self.in_lr() => {
                let (saved_top, n) = (self.top, n1.min(self.bot - self.cur_row + 1));
                self.top = self.cur_row;
                if action == 'L' { self.scroll_down(n) } else { self.scroll_up(n) }
                self.top = saved_top;
                self.cur_col = self.left; self.wrap_pending = false;
            }
            '@' if self.in_lr() => { let (r, c, e) = (self.cur_row, self.cur_col, self.right); self.insert_blanks(r, c, e, n1); }
            'P' if self.in_lr() => { let (r, c, e) = (self.cur_row, self.cur_col, self.right); self.delete_cells(r, c, e, n1); }
            'X' => { let (r, c) = (self.cur_row, self.cur_col); self.erase_cells(r, c, c + n1); self.fix_pairs(r); }
            'S' => self.scroll_up(n1),
            'T' => self.scroll_down(n1),
            'm' => self.sgr(params),
            'h' => self.set_mode(params, private, true),
            'l' => self.set_mode(params, private, false),
            'r' => {
                let top = arg(params, 0, 1) - 1;
                let bot = arg(params, 1, self.rows).min(self.rows) - 1;
                if top < bot { self.top = top; self.bot = bot; self.goto(0, 0); }
            }
            // CSI s: DECSLRM while left/right margins are on, otherwise save cursor (SCOSC).
            // Private forms (CSI ? u kitty-keyboard query, CSI ? s XTSAVE) are not save/restore cursor.
            's' if !private => {
                if self.left_right_margins {
                    let left = arg(params, 0, 1) - 1;
                    let right = arg(params, 1, self.cols).min(self.cols) - 1;
                    if left < right { self.left = left; self.right = right; self.goto(0, 0); }
                } else {
                    self.saved = self.save_cursor();
                }
            }
            'u' if !private => self.restore_cursor(self.saved),
            'n' => match arg(params, 0, 0) {
                5 => self.reply.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let (r, c) = if self.origin { (self.cur_row.saturating_sub(self.top), self.cur_col.saturating_sub(self.left)) }
                                 else { (self.cur_row, self.cur_col) };
                    self.reply.extend_from_slice(format!("\x1b[{};{}R", r + 1, c + 1).as_bytes());
                }
                _ => {}
            },
            'c' if !private => self.reply.extend_from_slice(b"\x1b[?62;21;22;28c"),
            // Window manipulation.
            't' if !private => match p0.unwrap_or(0) {
                14 => { let (w, h) = (self.cols * self.cell_px.0, self.rows * self.cell_px.1);
                        self.reply.extend_from_slice(format!("\x1b[4;{h};{w}t").as_bytes()); }
                16 => self.reply.extend_from_slice(format!("\x1b[6;{};{}t", self.cell_px.1, self.cell_px.0).as_bytes()),
                18 => self.reply.extend_from_slice(format!("\x1b[8;{};{}t", self.rows, self.cols).as_bytes()),
                // Title stack; a second parameter of 1 means "icon only", which we don't have.
                22 | 23 if matches!(param_at(params, 1), None | Some(0) | Some(2)) => {
                    if p0 == Some(22) {
                        if self.title_stack.len() >= 16 { self.title_stack.remove(0); }
                        self.title_stack.push(self.title.clone());
                    } else if let Some(saved) = self.title_stack.pop() {
                        self.title = saved;
                        self.title_dirty = true;
                    }
                }
                _ => {}
            },
            'b' => if let Some(ch) = self.last_printed { for _ in 0..n1.min(4096) { self.print(ch); } },
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, inter: &[u8], _ignore: bool, byte: u8) {
        // Character set designation: ESC ( 0 / ESC ( B and the same for G1 with `)`.
        if inter == b"(" { self.g0_acs = byte == b'0'; return; }
        if inter == b")" { self.g1_acs = byte == b'0'; return; }
        if !inter.is_empty() { return; }
        match byte {
            b'7' => self.saved = self.save_cursor(),
            b'8' => self.restore_cursor(self.saved),
            b'=' => self.app_keypad = true,
            b'>' => self.app_keypad = false,
            b'D' => self.linefeed(),
            b'E' => { self.carriage_return(); self.linefeed(); }
            b'M' => self.reverse_index(),
            b'H' => { if self.cur_col < self.tabs.len() { self.tabs[self.cur_col] = true; } }
            b'c' => {
                let (c, r, sb) = (self.cols, self.rows, self.scrollback_max);
                let reply = std::mem::take(&mut self.reply);
                let (cell_px, had_progress, had_title) = (self.cell_px, self.progress != ProgressState::None, self.title.is_some());
                // The profile look and the view's pending profile / cwd events outlive a reset, so
                // `SetProfile` + `ESC c` in one read behaves like the two in separate reads.
                let fresh = Term::new(c, r, sb);
                let old = std::mem::replace(self, fresh);
                self.theme = old.theme;
                self.base_palette = old.base_palette;
                self.profile_request = old.profile_request;
                self.cwd = old.cwd;
                self.cwd_dirty = old.cwd_dirty;
                self.reply = reply;
                self.cell_px = cell_px;
                // The view must drop the keep-awake claim and the window title the old state had.
                self.progress_dirty = had_progress;
                self.title_dirty = had_title;
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell: bool) {
        let theme_before = self.theme_code();
        self.osc_dispatch_inner(params, bell);
        // DECSET 2031: tell the program when the background flips between dark and light.
        let theme = self.theme_code();
        if self.theme_events && theme != theme_before {
            self.reply.extend_from_slice(format!("\x1b[?997;{theme}n").as_bytes());
        }
    }
}

/// Text from an OSC payload for a notification: control characters (C0, DEL, C1) removed, cut to
/// at most `cap` bytes on a character boundary.
fn clean_text(bytes: &[u8], cap: usize) -> String {
    let mut out = String::new();
    for c in String::from_utf8_lossy(bytes).chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > cap { break; }
        out.push(c);
    }
    out
}

/// The parameters of an OSC after the first `skip`, joined back with `;`.
fn join_params(params: &[&[u8]], skip: usize) -> Vec<u8> {
    params[skip.min(params.len())..].join(&b';')
}

impl Term {
    fn osc_dispatch_inner(&mut self, params: &[&[u8]], bell: bool) {
        match params.first().map(|p| &p[..]) {
            // OSC 9 ; 4 ; state ; progress (ConEmu / Windows Terminal), or OSC 9 ; message.
            Some(b"9") => {
                if params.get(1) == Some(&&b"4"[..]) {
                    let num = |i: usize| params.get(i).and_then(|p| std::str::from_utf8(p).ok()).and_then(|v| v.parse::<u32>().ok());
                    let pct = num(3).unwrap_or(0).min(100) as u8;
                    // An omitted or empty state means "remove"; a state that is not a number is ignored.
                    let bad = params.get(2).is_some_and(|p| !p.is_empty() && num(2).is_none());
                    let state = match if bad { u32::MAX } else { num(2).unwrap_or(0) } {
                        0 => Some(ProgressState::None),
                        1 => Some(ProgressState::Normal(pct)),
                        2 => Some(ProgressState::Error(pct)),
                        3 => Some(ProgressState::Indeterminate),
                        4 => Some(ProgressState::Paused(pct)),
                        _ => None,
                    };
                    if let Some(st) = state { self.set_progress(st); }
                    return;
                }
                // Other ConEmu sub-commands (9;9;cwd and friends) carry a parameter and are not messages.
                let conemu = params.len() >= 3 && params.get(1).is_some_and(|p| {
                    !p.is_empty() && p.iter().all(u8::is_ascii_digit)
                        && std::str::from_utf8(p).ok().and_then(|v| v.parse::<u32>().ok()).is_some_and(|n| (1..=12).contains(&n))
                });
                if params.len() >= 2 && !conemu {
                    let body = clean_text(&join_params(params, 1), 512);
                    if !body.is_empty() { self.notification = Some(("mTerm".into(), body)); }
                }
                return;
            }
            // rxvt-style notification: OSC 777 ; notify ; title ; body.
            Some(b"777") => {
                if params.get(1) == Some(&&b"notify"[..]) && params.len() >= 4 {
                    let title = clean_text(params[2], 256);
                    let body = clean_text(&join_params(params, 3), 512);
                    if !title.is_empty() && !body.is_empty() { self.notification = Some((title, body)); }
                }
                return;
            }
            // Dynamic colors: 10 foreground, 11 background, 12 cursor. "?" answers with the current
            // color, anything else sets it. Several values may follow (10;?;?), one per color.
            Some(b"10" | b"11" | b"12") => {
                let base = if params[0] == b"10" { 10 } else if params[0] == b"11" { 11 } else { 12 };
                for (i, p) in params[1..].iter().enumerate() {
                    let which = base + i;
                    if which > 12 { break; }
                    if *p == b"?" {
                        let rgb = match which {
                            10 => self.dyn_fg.unwrap_or(self.theme.foreground),
                            11 => self.dyn_bg.unwrap_or(self.theme.background),
                            _ => self.dyn_cursor.or(self.theme.cursor_color).unwrap_or(self.dyn_fg.unwrap_or(self.theme.foreground)),
                        };
                        self.reply_osc(&format!("{which};{}", xterm_rgb(rgb)), bell);
                    } else if let Some(c) = parse_color(p) {
                        match which { 10 => self.dyn_fg = Some(c), 11 => self.dyn_bg = Some(c), _ => self.dyn_cursor = Some(c) }
                        self.colors_changed();
                    }
                }
                return;
            }
            // Reset dynamic colors: 110 foreground, 111 background, 112 cursor.
            Some(b"110" | b"111" | b"112") => {
                match params[0] { b"110" => self.dyn_fg = None, b"111" => self.dyn_bg = None, _ => self.dyn_cursor = None }
                self.colors_changed();
                return;
            }
            // Palette: 4 ; index ; spec|? [; index ; spec|?]...
            Some(b"4") => {
                for pair in params[1..].chunks(2) {
                    let (Some(i), Some(q)) = (pair.first(), pair.get(1)) else { break };
                    let Some(idx) = std::str::from_utf8(i).ok().and_then(|v| v.parse::<usize>().ok()).filter(|&i| i < 256) else { continue };
                    if *q == b"?" {
                        let rgb = self.pal_override.as_deref().unwrap_or(&self.base_palette)[idx];
                        self.reply_osc(&format!("4;{idx};{}", xterm_rgb(rgb)), bell);
                    } else if let Some(c) = parse_color(q) {
                        let base = &self.base_palette;
                        self.pal_override.get_or_insert_with(|| base.clone())[idx] = c;
                        self.pal_set[idx >> 6] |= 1u64 << (idx & 63);
                        self.colors_changed();
                    }
                }
                return;
            }
            // Reset palette entries: 104 alone resets all, 104 ; n ; m resets those.
            Some(b"104") => {
                if params.len() <= 1 { self.pal_override = None; self.pal_set = [0; 4]; }
                else if let Some(p) = self.pal_override.as_mut() {
                    for i in &params[1..] {
                        if let Some(n) = std::str::from_utf8(i).ok().and_then(|v| v.parse::<usize>().ok()).filter(|&n| n < 256) {
                            self.pal_set[n >> 6] &= !(1u64 << (n & 63));
                            p[n] = self.base_palette[n];
                        }
                    }
                }
                self.colors_changed();
                return;
            }
            Some(b"7") => {
                if let Some(path) = params.get(1).and_then(|u| parse_osc7(u)) {
                    if self.cwd.as_ref() != Some(&path) { self.cwd = Some(path); self.cwd_dirty = true; }
                }
                return;
            }
            // iTerm2-compatible `OSC 1337 ; SetProfile=<name>`; other 1337 keys are ignored.
            Some(b"1337") => {
                const KEY: &[u8] = b"SetProfile=";
                if let Some(rest) = params[1..].iter().find_map(|p| p.strip_prefix(KEY)) {
                    let cleaned = clean_text(rest, 64);
                    let val = cleaned.trim();
                    self.profile_request = Some(if val.is_empty() || val.eq_ignore_ascii_case("auto") {
                        ProfileRequest::Auto
                    } else if val.eq_ignore_ascii_case("default") {
                        ProfileRequest::Default
                    } else {
                        ProfileRequest::Named(val.to_string())
                    });
                }
                return;
            }
            _ => {}
        }
        if params.first() == Some(&&b"133"[..]) {
            // Semantic prompt marks: A = prompt start, B = input start, C = command output
            // start, D = command finished. A program on the alternate screen (tmux, vim) has its own
            // idea of prompts; they must not move ours.
            if self.on_alt { return; }
            self.integrated = true;
            match params.get(1).and_then(|p| p.first()) {
                Some(b'A') => {
                    self.at_prompt = true;
                    self.prompt_start = self.scrolled_total + self.cur_row as u64;
                    self.record_prompt(self.prompt_start);
                    self.set_progress(ProgressState::None);
                }
                Some(b'C') => self.at_prompt = false,
                Some(b'D') => {
                    self.at_prompt = false;
                    // The command is over: a program that died without resetting its keyboard
                    // protocol or progress must not leave them behind.
                    self.modify_other_keys = 0;
                    self.kitty_stack.clear();
                    self.set_progress(ProgressState::None);
                }
                _ => {}
            }
            return;
        }
        if params.first() == Some(&&b"52"[..]) {
            // Clipboard write: 52 ; <targets> ; <base64>. Queries ("?") are never answered, so a
            // program can't read what the user copied.
            if let Some(data) = params.get(2).filter(|d| d.as_ref() != b"?") {
                if let Some(bytes) = base64_decode(data, OSC52_MAX) {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if !text.is_empty() { self.clipboard = Some(text); }
                }
            }
            return;
        }
        if let (Some(&[b'0' | b'2']), Some(t)) = (params.first().map(|p| &p[..]), params.get(1)) {
            self.title = Some(String::from_utf8_lossy(t).into_owned());
            self.title_dirty = true;
        }
    }
}

impl Term {
    fn colors_changed(&mut self) {
        self.colors_gen = self.colors_gen.wrapping_add(1);
        self.mark_all_dirty();
    }

    /// Queue an OSC reply, ended the way the query was (BEL or ST).
    fn reply_osc(&mut self, body: &str, bell: bool) {
        self.reply.extend_from_slice(b"\x1b]");
        self.reply.extend_from_slice(body.as_bytes());
        self.reply.extend_from_slice(if bell { b"\x07" } else { b"\x1b\\" });
    }
}

/// An extended color after SGR 38/48/58. `g` is the group holding the code; `rest` the groups
/// after it. Colon form (`38:5:n`, `38:2:r:g:b`, `38:2:cs:r:g:b`) lives entirely in `g`; the
/// semicolon form (`38;5;n`, `38;2;r;g;b`) spreads over `rest`. Returns the color and how many
/// groups of `rest` it used.
fn ext_color(g: &[u16], rest: &[&[u16]]) -> (Option<Color>, usize) {
    let b = |v: u16| v.min(255) as u8;
    if g.len() > 1 {
        return match g[1] {
            5 => (g.get(2).map(|&n| Color::idx(b(n))), 0),
            2 => {
                let v = &g[2..];
                let v = if v.len() >= 4 { &v[v.len() - 3..] } else if v.len() == 3 { v } else { return (None, 0) };
                (Some(Color::rgb(b(v[0]), b(v[1]), b(v[2]))), 0)
            }
            _ => (None, 0),
        };
    }
    match rest.first().map(|g| g[0]) {
        Some(5) => (rest.get(1).map(|g| Color::idx(b(g[0]))), rest.len().min(2)),
        Some(2) if rest.len() >= 4 => (Some(Color::rgb(b(rest[1][0]), b(rest[2][0]), b(rest[3][0]))), 4),
        Some(2) => (None, rest.len()),
        _ => (None, 0),
    }
}

/// An X11-style color spec as sent with OSC 4/10/11/12: `rgb:r/g/b` (1-4 hex digits per channel)
/// or `#rgb`, `#rrggbb`, `#rrrgggbbb`, `#rrrrggggbbbb`.
fn parse_color(spec: &[u8]) -> Option<u32> {
    let s = std::str::from_utf8(spec).ok()?;
    let scale = |h: &str| -> Option<u32> {
        if h.is_empty() || h.len() > 4 { return None; }
        let v = u32::from_str_radix(h, 16).ok()?;
        let max = (1u32 << (4 * h.len())) - 1;
        Some((v * 255 + max / 2) / max)
    };
    let (r, g, b) = if let Some(rest) = s.strip_prefix("rgb:") {
        let mut it = rest.split('/');
        let (r, g, b) = (it.next()?, it.next()?, it.next()?);
        if it.next().is_some() { return None; }
        (scale(r)?, scale(g)?, scale(b)?)
    } else if let Some(h) = s.strip_prefix('#') {
        if h.is_empty() || h.len() % 3 != 0 || h.len() > 12 || !h.is_ascii() { return None; }
        let n = h.len() / 3;
        (scale(&h[..n])?, scale(&h[n..2 * n])?, scale(&h[2 * n..])?)
    } else { return None };
    Some(r << 16 | g << 8 | b)
}

/// `0xRRGGBB` as xterm's `rgb:rrrr/gggg/bbbb` (16 bits per channel).
fn xterm_rgb(c: u32) -> String {
    let ch = |v: u32| (v & 255) * 257;
    format!("rgb:{:04x}/{:04x}/{:04x}", ch(c >> 16), ch(c >> 8), ch(c))
}

/// The local path from an OSC 7 `file://host/path` URI. Other hosts (an ssh session) give a path
/// that doesn't exist here, so they are ignored.
fn parse_osc7(uri: &[u8]) -> Option<std::path::PathBuf> {
    let rest = uri.strip_prefix(b"file://")?;
    let slash = rest.iter().position(|&b| b == b'/')?;
    let (host, path) = rest.split_at(slash);
    if !host.is_empty() && !host.eq_ignore_ascii_case(b"localhost") {
        let mut buf = [0u8; 256];
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0;
        let local = buf.split(|&b| b == 0).next().unwrap_or(&[]);
        let short = local.split(|&b| b == b'.').next().unwrap_or(&[]);
        if !ok || !(host.eq_ignore_ascii_case(local) || host.eq_ignore_ascii_case(short)) { return None; }
    }
    let mut out = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        if path[i] == b'%' && i + 2 < path.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&path[i + 1..i + 3]).ok()?, 16) {
                out.push(v); i += 3; continue;
            }
        }
        out.push(path[i]); i += 1;
    }
    if out.contains(&0) { return None; }
    Some(std::path::PathBuf::from(<std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(out)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(t: &mut Term, s: &str) {
        let mut p = vte::Parser::new();
        p.advance(t, s.as_bytes());
    }
    fn line(t: &Term, r: usize) -> String {
        t.grid[r].cells.iter().filter(|c| c.attrs & WIDE_CONT == 0).map(|c| {
            let mut s = c.ch.to_string();
            s.extend(t.cluster(c.ext));
            s
        }).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn focus_and_sync_modes_and_decrqm() {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b[?1004h\x1b[?2026h");
        assert!(t.focus_events && t.sync_since.is_some());
        feed(&mut t, "\x1b[?1004$p\x1b[?2026$p\x1b[?9999$p");
        assert_eq!(String::from_utf8_lossy(&t.reply), "\x1b[?1004;1$y\x1b[?2026;1$y\x1b[?9999;0$y");
        t.reply.clear();
        feed(&mut t, "\x1b[?1004l\x1b[?2026l\x1b[?2026$p");
        assert!(!t.focus_events && t.sync_since.is_none());
        assert_eq!(String::from_utf8_lossy(&t.reply), "\x1b[?2026;2$y");
    }

    #[test]
    fn da2_and_xtversion_reply() {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b[>c\x1b[>0q");
        let r = String::from_utf8_lossy(&t.reply).into_owned();
        assert!(r.starts_with("\x1b[>1;10;0c\x1bP>|mTerm ") && r.ends_with("\x1b\\"), "{r:?}");
    }

    fn style(t: &mut Term, seq: &str) -> (u16, Color, Color) {
        t.attrs = 0; t.fg = Color::DEFAULT; t.bg = Color::DEFAULT;
        feed(t, seq);
        (t.attrs, t.fg, t.bg)
    }

    #[test]
    fn sgr_underline_styles_and_colon_forms() {
        let mut t = Term::new(20, 4, 100);
        let ul = |a: u16| (a & UNDERLINE != 0, (a & UL_MASK) >> UL_SHIFT);
        assert_eq!(ul(style(&mut t, "\x1b[4m").0), (true, UL_SINGLE));
        assert_eq!(ul(style(&mut t, "\x1b[4:3m").0), (true, UL_CURLY));
        assert_eq!(ul(style(&mut t, "\x1b[4:2m").0), (true, UL_DOUBLE));
        assert_eq!(ul(style(&mut t, "\x1b[21m").0), (true, UL_DOUBLE));
        let (a, _, _) = style(&mut t, "\x1b[4:3m\x1b[4:0m");
        assert_eq!(a, 0, "4:0 removes only the underline");
        let (a, _, _) = style(&mut t, "\x1b[1;4:3m\x1b[4:0m");
        assert_eq!(a, BOLD, "4:0 keeps other attributes");
        let (a, _, _) = style(&mut t, "\x1b[4:3;24m");
        assert_eq!(a, 0);
        // The sub-parameter must not be read as its own SGR code (3 = italic).
        assert_eq!(style(&mut t, "\x1b[4:3m").0 & ITALIC, 0);
    }

    #[test]
    fn sgr_blink_conceal_and_their_resets() {
        let mut t = Term::new(20, 4, 100);
        assert_eq!(style(&mut t, "\x1b[5m").0, BLINK);
        assert_eq!(style(&mut t, "\x1b[5;25m").0, 0);
        assert_eq!(style(&mut t, "\x1b[8m").0, CONCEAL);
        assert_eq!(style(&mut t, "\x1b[8;28m").0, 0);
    }

    #[test]
    fn sgr_underline_color_is_consumed_not_misread() {
        let mut t = Term::new(20, 4, 100);
        // 58 must not leak its numbers (2, r, g, b) into other codes: no DIM, no colors.
        for seq in ["\x1b[58:2::255:0:0m", "\x1b[58:2:255:0:0m", "\x1b[58;2;255;0;0m", "\x1b[58:5:9m", "\x1b[58;5;9m", "\x1b[59m"] {
            let (a, fg, bg) = style(&mut t, seq);
            assert_eq!((a, fg, bg), (0, Color::DEFAULT, Color::DEFAULT), "{seq:?}");
        }
        let (a, fg, _) = style(&mut t, "\x1b[58;2;1;2;3;1;38;5;4m");
        assert_eq!((a, fg), (BOLD, Color::idx(4)));
    }

    #[test]
    fn sgr_colon_color_does_not_shift_a_later_semicolon_color() {
        let mut t = Term::new(20, 4, 100);
        let (_, fg, bg) = style(&mut t, "\x1b[38:2::1:2:3;48;2;4;5;6m");
        assert_eq!((fg, bg), (Color::rgb(1, 2, 3), Color::rgb(4, 5, 6)));
        let (_, fg, bg) = style(&mut t, "\x1b[38:2:1:2:3;48:2::4:5:6m");
        assert_eq!((fg, bg), (Color::rgb(1, 2, 3), Color::rgb(4, 5, 6)));
        let (_, fg, bg) = style(&mut t, "\x1b[38;2;1;2;3;48:2::4:5:6m");
        assert_eq!((fg, bg), (Color::rgb(1, 2, 3), Color::rgb(4, 5, 6)));
        let (_, fg, bg) = style(&mut t, "\x1b[38:5:200;48;5;100m");
        assert_eq!((fg, bg), (Color::idx(200), Color::idx(100)));
        // Out-of-range values clamp instead of wrapping.
        assert_eq!(style(&mut t, "\x1b[38;5;300m").1, Color::idx(255));
    }

    #[test]
    fn tab_forward_back_and_clear() {
        let mut t = Term::new(30, 4, 100);
        feed(&mut t, "\x1b[2I");
        assert_eq!(t.cur_col, 16);
        feed(&mut t, "\x1b[Z");
        assert_eq!(t.cur_col, 8);
        feed(&mut t, "\x1b[5Z");
        assert_eq!(t.cur_col, 0);
        feed(&mut t, "\x1b[9I");
        assert_eq!(t.cur_col, 29, "no stop left: last column");
        feed(&mut t, "\x1b[1;9H\x1b[g\x1b[1;1H\t");
        assert_eq!(t.cur_col, 16, "stop at 8 cleared");
        feed(&mut t, "\x1b[3g\x1b[1;1H\t");
        assert_eq!(t.cur_col, 29, "all stops cleared");
        feed(&mut t, "\x1b[1;5H\x1bH\x1b[1;1H\t");
        assert_eq!(t.cur_col, 4, "HTS sets a stop");
    }

    #[test]
    fn bel_sets_the_flag_but_osc_terminator_does_not() {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b]0;title\x07");
        assert!(!t.bell);
        feed(&mut t, "a\x07");
        assert!(t.bell);
    }

    #[test]
    fn parse_color_forms() {
        assert_eq!(parse_color(b"rgb:ff/80/00"), Some(0xff8000));
        assert_eq!(parse_color(b"rgb:ffff/8080/0000"), Some(0xff8000));
        assert_eq!(parse_color(b"rgb:f/0/0"), Some(0xff0000));
        assert_eq!(parse_color(b"#ff8000"), Some(0xff8000));
        assert_eq!(parse_color(b"#f80"), Some(0xff8800));
        assert_eq!(parse_color(b"#ffff80800000"), Some(0xff8000));
        for bad in [&b"?"[..], b"rgb:zz/00/00", b"rgb:ff/00", b"#ff", b"#", b"red", b"rgb:fffff/0/0"] {
            assert_eq!(parse_color(bad), None, "{:?}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn osc_sets_and_resets_colors() {
        let mut t = Term::new(20, 4, 100);
        let g0 = t.colors_gen;
        feed(&mut t, "\x1b]11;#102030\x07\x1b]10;rgb:ff/ff/ff\x1b\\\x1b]12;#abcdef\x07");
        assert_eq!((t.dyn_bg, t.dyn_fg, t.dyn_cursor), (Some(0x102030), Some(0xffffff), Some(0xabcdef)));
        assert_ne!(t.colors_gen, g0);
        feed(&mut t, "\x1b]11;?\x07");
        assert_eq!(String::from_utf8_lossy(&t.reply), format!("\x1b]11;{}\x07", xterm_rgb(0x102030)));
        t.reply.clear();
        feed(&mut t, "\x1b]4;1;#ff0000;300;#00ff00;2;?\x07");
        assert_eq!(t.pal_override.as_ref().unwrap()[1], 0xff0000);
        assert!(String::from_utf8_lossy(&t.reply).starts_with("\x1b]4;2;rgb:"));
        feed(&mut t, "\x1b]104;1\x07");
        assert_eq!(t.pal_override.as_ref().unwrap()[1], crate::gpu::build_palette()[1]);
        feed(&mut t, "\x1b]104\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07");
        assert!(t.pal_override.is_none() && t.dyn_fg.is_none() && t.dyn_bg.is_none() && t.dyn_cursor.is_none());
        // A bad spec changes nothing.
        let g = t.colors_gen;
        feed(&mut t, "\x1b]11;notacolor\x07");
        assert!(t.dyn_bg.is_none() && t.colors_gen == g);
    }

    #[test]
    fn color_queries_answer_with_the_configured_colors() {
        let mut t = Term::new(20, 4, 100);
        let cfg = crate::config::get();
        feed(&mut t, "\x1b]11;?\x07");
        assert_eq!(String::from_utf8_lossy(&t.reply), format!("\x1b]11;{}\x07", xterm_rgb(cfg.background)));
        t.reply.clear();
        feed(&mut t, "\x1b]10;?\x1b\\\x1b]4;1;?\x07");
        let r = String::from_utf8_lossy(&t.reply).into_owned();
        assert!(r.starts_with(&format!("\x1b]10;{}\x1b\\", xterm_rgb(cfg.foreground))), "{r:?}");
        assert!(r.ends_with(&format!("\x1b]4;1;{}\x07", xterm_rgb(cfg.ansi[1]))), "{r:?}");
        assert_eq!(xterm_rgb(0xff8000), "rgb:ffff/8080/0000");
    }

    #[test]
    fn osc7_sets_the_local_cwd_only() {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b]7;file://localhost/Users/me/my%20dir\x07");
        assert_eq!(t.cwd.as_deref(), Some(std::path::Path::new("/Users/me/my dir")));
        feed(&mut t, "\x1b]7;file:///tmp\x07");
        assert_eq!(t.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
        feed(&mut t, "\x1b]7;file://some.remote.example/home/x\x07");
        assert_eq!(t.cwd.as_deref(), Some(std::path::Path::new("/tmp")), "remote host ignored");
        feed(&mut t, "\x1b]7;not-a-uri\x07");
        assert_eq!(t.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
    }

    #[test]
    fn private_csi_u_does_not_restore_cursor() {
        let mut t = Term::new(80, 24, 100);
        feed(&mut t, "\x1b[10;5H\x1b[?u\x1b[?s");
        assert_eq!((t.cur_row, t.cur_col), (9, 4));
        feed(&mut t, "\x1b[3;3H\x1b[s\x1b[10;10H\x1b[u");
        assert_eq!((t.cur_row, t.cur_col), (2, 2));
    }

    #[test]
    fn prompt_marks_are_recorded_and_navigable() {
        let mut t = Term::new(20, 4, 100);
        for i in 0..6 { feed(&mut t, &format!("\x1b]133;A\x07$ cmd{i}\r\nout\r\n")); }
        // Prompts at rows 0,2,4,... (ids are stable across scrolling).
        assert_eq!(t.prompts, vec![0, 2, 4, 6, 8, 10]);
        assert_eq!(t.prompt_from(5, -1), Some(4));
        assert_eq!(t.prompt_from(4, -1), Some(2));
        assert_eq!(t.prompt_from(5, 1), Some(6));
        assert_eq!(t.prompt_from(10, 1), None);
        assert_eq!(t.prompt_from(0, -1), None);
        // Re-marking the same row (shell redraw) does not duplicate.
        feed(&mut t, "\x1b]133;A\x07");
        let n = t.prompts.len();
        feed(&mut t, "\x1b]133;A\x07");
        assert_eq!(t.prompts.len(), n);
        t.resize(30, 4);
        assert!(t.prompts.is_empty());
    }

    #[test]
    fn clear_buffer_keeps_only_the_prompt() {
        let mut t = Term::new(20, 5, 100);
        for i in 0..8 { feed(&mut t, &format!("line{i}\r\n")); }
        feed(&mut t, "\x1b]133;A\x07$ ");
        t.clear_buffer();
        assert!(t.scrollback.is_empty());
        assert_eq!(line(&t, 0), "$");
        assert_eq!((t.cur_row, t.cur_col), (0, 2));
        for r in 1..5 { assert_eq!(line(&t, r), ""); }
        // The shell keeps working from the new position.
        feed(&mut t, "ls\r\nout\r\n");
        assert_eq!(line(&t, 0), "$ ls");
        assert_eq!(line(&t, 1), "out");
        let ((a, _), (b, _)) = t.content_range();
        assert_eq!(b - a, 2);
    }

    #[test]
    fn osc52_writes_clipboard_but_never_reads() {
        let mut t = Term::new(20, 4, 10);
        feed(&mut t, "\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
        assert_eq!(t.clipboard.take().as_deref(), Some("hello world"));
        feed(&mut t, "\x1b]52;c;?\x07");
        assert!(t.clipboard.is_none() && t.reply.is_empty());
        feed(&mut t, "\x1b]52;;4pyT\x1b\\"); // empty target, UTF-8 check mark, ST terminator
        assert_eq!(t.clipboard.take().as_deref(), Some("\u{2713}"));
        feed(&mut t, "\x1b]52;c;!!!\x07");
        assert!(t.clipboard.is_none());
        // Large payloads (beyond vte's old 1 KiB OSC limit) arrive intact.
        let big = "QUJD".repeat(5000);
        feed(&mut t, &format!("\x1b]52;c;{big}\x07"));
        assert_eq!(t.clipboard.take().map(|s| s.len()), Some(15000));
    }

    #[test]
    fn decscusr_sets_and_resets_cursor_style() {
        use crate::config::CursorShape::*;
        let mut t = Term::new(20, 4, 10);
        feed(&mut t, "\x1b[5 q");
        assert_eq!(t.cursor_override, Some((Bar, true)));
        feed(&mut t, "\x1b[4 q");
        assert_eq!(t.cursor_override, Some((Underline, false)));
        feed(&mut t, "\x1b[2 q");
        assert_eq!(t.cursor_override, Some((Block, false)));
        feed(&mut t, "\x1b[0 q");
        assert_eq!(t.cursor_override, None);
        feed(&mut t, "\x1b[ q");
        assert_eq!(t.cursor_override, None);
    }

    #[test]
    fn text_rect_copies_a_column_block() {
        let mut t = Term::new(20, 4, 10);
        feed(&mut t, "ab 12 cd\r\nef 345 gh\r\nij 6\r\n");
        assert_eq!(t.text_rect((0, 2), (3, 4)), "12\n34\n6");
        // Wide chars are copied whole; a cut half is skipped.
        feed(&mut t, "\x1b[2J\x1b[H\u{4e2d}\u{6587}x");
        assert_eq!(t.text_rect((0, 0), (0, 3)), "\u{4e2d}\u{6587}");
    }

    #[test]
    fn ascii_and_newline() {
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "hi\r\nyo");
        assert_eq!(line(&t, 0), "hi");
        assert_eq!(line(&t, 1), "yo");
    }

    #[test]
    fn sara_am_stays_intact_for_erase_copy_and_search() {
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "น\u{0E49}\u{0E33}x");
        let c = &t.grid[0].cells;
        assert_eq!(c[0].ch, 'น');
        assert_eq!(t.cluster(c[0].ext), &['\u{0E49}']);
        assert_eq!(c[1].ch, '\u{0E33}');
        assert_eq!(c[2].ch, 'x');
        assert_eq!(t.text_range((0, 0), (0, 2)), "น้ำx");
        assert_eq!(t.find_all("น้ำ"), vec![(0, 0, 1)]);

        // Erasing ำ with bash (\b\x1b[K) or cooked-mode cat (\b \b) leaves plain ช with no stale ring.
        for erase in ["\x08\x1b[K", "\x08 \x08"] {
            let mut t = Term::new(10, 2, 0);
            feed(&mut t, &format!("ช\u{0E33}{erase}"));
            assert_eq!(t.grid[0].cells[0].ch, 'ช');
            assert_eq!(t.grid[0].cells[0].ext, 0, "erasing ำ with {erase:?} must not leave ํ on ช");
            assert_eq!(t.grid[0].cells[1].ch, ' ');
        }

        // Lao ຳ behaves the same way.
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "ກ\u{0EB3}x");
        assert_eq!(cells0(&t, 3), ["ກ", "\u{0EB3}", "x"]);
        assert_eq!(t.text_range((0, 0), (0, 2)), "ກຳx");
        assert_eq!(t.find_all("ກຳ"), vec![(0, 0, 1)]);
    }

    fn cells0(t: &Term, n: usize) -> Vec<String> {
        (0..n).map(|c| { let x = t.grid[0].cells[c];
            let mut s = String::from(x.ch); s.extend(t.cluster(x.ext));
            format!("{s}{}{}", if x.attrs & WIDE != 0 { "[W]" } else { "" }, if x.attrs & WIDE_CONT != 0 { "[c]" } else { "" }) }).collect()
    }

    #[test]
    fn emoji_sequences_stay_in_one_cell() {
        let mut t = Term::new(12, 2, 0);
        feed(&mut t, "👨\u{200D}👩\u{200D}👧x");
        assert_eq!(t.cur_col, 3);
        assert_eq!(cells0(&t, 3)[2], "x");
        let mut t = Term::new(12, 2, 0);
        feed(&mut t, "👍🏽x");
        assert_eq!((t.cur_col, cells0(&t, 3)[2].as_str()), (3, "x"));
        let mut t = Term::new(12, 2, 0);
        feed(&mut t, "🇹🇭🇯🇵x");
        assert_eq!(t.cur_col, 5);
        assert_eq!(cells0(&t, 5), ["🇹🇭[W]", " [c]", "🇯🇵[W]", " [c]", "x"]);
        let mut t = Term::new(12, 2, 0);
        feed(&mut t, "❤\u{FE0F}x1\u{FE0F}");
        assert_eq!(cells0(&t, 4), ["❤\u{FE0F}[W]", " [c]", "x", "1\u{FE0F}"]);
    }

    #[test]
    fn flag_at_the_last_column_does_not_widen() {
        let mut t = Term::new(5, 2, 0);
        feed(&mut t, "abcd🇹🇭");
        assert_eq!(t.grid[1].cells[0].ch, '🇭');
    }

    #[test]
    fn cjk_is_double_width() {
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "日本語a");
        assert_eq!(t.cur_col, 7);
        assert!(t.grid[0].cells[0].attrs & WIDE != 0);
        assert!(t.grid[0].cells[1].attrs & WIDE_CONT != 0);
        assert_eq!(line(&t, 0), "日本語a");
    }

    #[test]
    fn wide_char_wraps_at_edge() {
        let mut t = Term::new(5, 3, 0);
        feed(&mut t, "abcd日");
        assert_eq!(line(&t, 0), "abcd");
        assert_eq!(line(&t, 1), "日");
    }

    #[test]
    fn thai_marks_attach_to_base() {
        let mut t = Term::new(20, 2, 0);
        feed(&mut t, "ที่นี่"); // ท ี ่ น ี ่
        assert_eq!(t.cur_col, 2, "two base consonants only");
        assert_eq!(line(&t, 0), "ที่นี่");
        assert_eq!(t.cluster(t.grid[0].cells[0].ext), &['\u{0E35}', '\u{0E48}']);
    }

    #[test]
    fn sgr_truecolor_and_reset() {
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "\x1b[38;2;1;2;3mA\x1b[0mB");
        assert_eq!(t.grid[0].cells[0].fg, Color::rgb(1, 2, 3));
        assert_eq!(t.grid[0].cells[1].fg, Color::DEFAULT);
    }

    #[test]
    fn scrollback_and_alt_screen() {
        let mut t = Term::new(5, 2, 10);
        feed(&mut t, "a\r\nb\r\nc");
        assert_eq!(t.scrollback.len(), 1);
        feed(&mut t, "\x1b[?1049hZ");
        assert_eq!(line(&t, 1), " Z");
        feed(&mut t, "\x1b[?1049l");
        assert_eq!(line(&t, 1), "c");
    }

    #[test]
    fn cursor_position_report() {
        let mut t = Term::new(10, 5, 0);
        feed(&mut t, "\x1b[3;4H\x1b[6n");
        assert_eq!(t.reply, b"\x1b[3;4R");
    }

    #[test]
    fn bracketed_paste_and_mouse_modes() {
        let mut t = Term::new(10, 5, 0);
        feed(&mut t, "\x1b[?2004h\x1b[?1002h\x1b[?1006h");
        assert!(t.bracketed_paste && t.mouse_sgr);
        assert_eq!(t.mouse, MouseMode::Drag);
    }

    #[test]
    fn stable_ids_text_and_words() {
        let mut t = Term::new(12, 2, 10);
        feed(&mut t, "hello world\r\nline two\r\nthree");
        assert_eq!(t.scrolled_total, 1);
        // "hello world" scrolled into scrollback; its id is 0, live rows are 1 and 2.
        assert_eq!(t.text_range((0, 0), (0, 4)), "hello");
        assert_eq!(t.text_range((0, 6), (1, 3)), "world\nline");
        assert_eq!(t.word_bounds(0, 7), (6, 10));
        assert_eq!(t.word_bounds(2, 1), (0, 4));
    }

    #[test]
    fn preedit_cells_thai_and_cjk() {
        let mut t = Term::new(10, 2, 0);
        let cells = t.make_cells("ก็日", UNDERLINE);
        assert_eq!(cells.len(), 3, "ก+mark is one cell, 日 is two");
        assert_eq!(t.cluster(cells[0].ext), &['\u{0E47}']);
        assert!(cells[1].attrs & WIDE != 0 && cells[2].attrs & WIDE_CONT != 0);
    }

    #[test]
    fn scrollback_rows_are_trimmed() {
        let mut t = Term::new(200, 5, 1000);
        for i in 0..2000 { feed(&mut t, &format!("line {i}\r\n")); }
        assert_eq!(t.scrollback.len(), 1000);
        let per_row = t.scrollback_bytes() / 1000;
        assert!(per_row < 16 * 16, "rows should be ~10 cells, not 200: {per_row} bytes");
        // Text extraction still works on trimmed rows.
        let first = t.scrolled_total - t.scrollback.len() as u64;
        assert!(t.text_range((first, 0), (first, 199)).starts_with("line "));
    }

    /// Throughput of the parser+grid on mixed ASCII/Thai/CJK output. Run: cargo test --release bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_parser_throughput() {
        let line = "drwxr-xr-x  5 user staff 160 Nov 27 11:00 \x1b[1;34mmac_terminal\x1b[0m  ที่นี่ 日本語 中文\r\n";
        let data: Vec<u8> = line.as_bytes().iter().copied().cycle().take(line.len() * 200_000).collect();
        let mut t = Term::new(120, 40, 5000);
        let mut p = vte::Parser::new();
        let start = std::time::Instant::now();
        for chunk in data.chunks(65536) { p.advance(&mut t, chunk); }
        let secs = start.elapsed().as_secs_f64();
        println!("{:.1} MB in {:.3}s = {:.0} MB/s", data.len() as f64 / 1e6, secs, data.len() as f64 / 1e6 / secs);
    }

    #[test]
    fn copy_joins_soft_wrapped_lines() {
        let mut t = Term::new(5, 4, 10);
        feed(&mut t, "abcdefghijkl\r\nnext");
        // rows: "abcde"(wrapped) "fghij"(wrapped) "kl" "next"
        assert_eq!(t.text_range((0, 0), (3, 3)), "abcdefghijkl\nnext");
        // A hard newline is preserved even when both rows are short.
        let mut t = Term::new(5, 3, 10);
        feed(&mut t, "ab\r\ncd");
        assert_eq!(t.text_range((0, 0), (1, 4)), "ab\ncd");
    }

    #[test]
    fn wrapped_flag_survives_scrollback_and_wide_pad() {
        let mut t = Term::new(5, 2, 10);
        feed(&mut t, "abcdefghij\r\nxyz\r\nlast"); // first two rows scroll off
        assert!(t.scrollback.len() >= 2);
        let first = t.scrolled_total - t.scrollback.len() as u64;
        assert_eq!(t.text_range((first, 0), (first + 2, 4)), "abcdefghij\nxyz");
        // Wide char that doesn't fit leaves a pad cell that must not become a space.
        let mut t = Term::new(5, 3, 10);
        feed(&mut t, "abcd日本");
        assert_eq!(t.text_range((0, 0), (1, 4)), "abcd日本");
    }

    #[test]
    fn erase_to_eol_clears_wrap_link() {
        let mut t = Term::new(5, 3, 10);
        feed(&mut t, "abcdefg\x1b[1;1H\x1b[K"); // erase row 0 from col 0 to end
        assert!(!t.row_wrapped(0));
    }

    fn screen_text(t: &Term) -> Vec<String> {
        (0..t.rows).map(|r| line(t, r)).collect()
    }
    fn all_text(t: &Term) -> String {
        let first = t.scrolled_total - t.scrollback.len() as u64;
        t.text_range((first, 0), (t.scrolled_total + t.rows as u64 - 1, t.cols - 1))
    }

    #[test]
    fn reflow_narrower_and_wider_roundtrip() {
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "hello world foo\r\nxyz");
        t.resize(5, 3);
        assert_eq!(all_text(&t).trim_end(), "hello world foo\nxyz");
        // top row pushed into scrollback, nothing lost
        assert_eq!(t.scrollback.len(), 1);
        assert_eq!(screen_text(&t), [" worl", "d foo", "xyz"].map(String::from));
        t.resize(20, 3);
        assert_eq!(screen_text(&t)[..2], ["hello world foo", "xyz"].map(String::from));
        assert_eq!(t.scrollback.len(), 0, "wider window pulls history back");
    }

    #[test]
    fn reflow_keeps_cursor_on_same_char() {
        let mut t = Term::new(10, 3, 10);
        feed(&mut t, "abc");
        t.resize(2, 3);
        assert_eq!((t.cur_row, t.cur_col), (1, 1)); // "ab" / "c|"
        // Widening keeps the cursor line's rows (so a shell redraw lands right); same character.
        t.resize(10, 3);
        assert_eq!((t.cur_row, t.cur_col), (1, 1));
        assert_eq!(all_text(&t).trim_end(), "abc");
        // A line that isn't the cursor's does rejoin when widening.
        let mut t = Term::new(10, 4, 10);
        feed(&mut t, "abc def ghi jkl\r\n$ ");
        t.resize(5, 4);
        t.resize(30, 4);
        assert_eq!(screen_text(&t)[0], "abc def ghi jkl");
    }

    #[test]
    fn reflow_wide_chars_never_split() {
        let mut t = Term::new(6, 4, 10);
        feed(&mut t, "ab日本c");
        t.resize(3, 4); // "ab"+pad / "日"+pad / "本c"
        assert_eq!(all_text(&t).trim_end(), "ab日本c");
        for r in 0..t.rows {
            for (c, cell) in t.grid[r].cells.iter().enumerate() {
                if cell.attrs & WIDE != 0 { assert!(t.grid[r].cells[c + 1].attrs & WIDE_CONT != 0); }
            }
        }
    }

    #[test]
    fn reflow_keeps_thai_clusters_and_hard_newlines() {
        let mut t = Term::new(8, 5, 10);
        feed(&mut t, "ที่นี่ผ่านไป\r\nok");
        t.resize(4, 5);
        assert_eq!(all_text(&t).trim_end(), "ที่นี่ผ่านไป\nok");
        assert!(t.cluster(t.grid[0].cells[0].ext).len() <= 2);
    }

    /// Reflow cost with a full scrollback. Run: cargo test --release bench_reflow -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_reflow() {
        let mut t = Term::new(120, 40, 5000);
        let mut p = vte::Parser::new();
        for i in 0..8000 {
            p.advance(&mut t, format!("line {i} ที่นี่ 日本語 /usr/local/some/long/path/that/goes/on/and/on/for/a/while/{i}\r\n").as_bytes());
        }
        let start = std::time::Instant::now();
        let widths = [100, 90, 80, 70, 60, 70, 80, 90, 100, 120];
        for w in widths { t.resize(w, 40); }
        let per = start.elapsed().as_secs_f64() * 1000.0 / widths.len() as f64;
        println!("{} lines in history, {per:.2} ms per resize step", t.scrollback.len());
    }

    /// Random resize sequences must never lose or duplicate text.
    #[test]
    fn reflow_fuzz_never_loses_text() {
        let mut seed = 0x2545F4914F6CDD1Du64;
        let mut rnd = |n: usize| { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed % n as u64) as usize };
        for case in 0..200 {
            let (c0, r0) = (5 + rnd(40), 2 + rnd(12));
            let mut t = Term::new(c0, r0, 100_000);
            let mut p = vte::Parser::new();
            let n = 1 + rnd(30);
            let words = ["ab", "hello", "ที่นี่", "日本語", "x", "/usr/local/bin", "ก็"];
            for i in 0..n {
                let mut l = format!("{i}:");
                for _ in 0..rnd(12) { l.push_str(words[rnd(words.len())]); l.push(' '); }
                p.advance(&mut t, format!("{}\r\n", l.trim_end()).as_bytes());
            }
            let before = all_text(&t).trim_end().to_string();
            for step in 0..8 {
                let (c, r) = (2 + rnd(60), 1 + rnd(20));
                t.resize(c, r);
                let after = all_text(&t).trim_end().to_string();
                assert_eq!(after, before, "case {case} step {step}: resize to {c}x{r} changed text");
                assert!(t.cur_row < t.rows && t.cur_col < t.cols);
            }
        }
    }

    #[test]
    fn reflow_cursor_past_end_of_text() {
        // Prompt "$ " leaves the cursor after a trailing (trimmed) space.
        let mut t = Term::new(40, 10, 100);
        feed(&mut t, "a\r\nb\r\n$ ");
        assert_eq!((t.cur_row, t.cur_col), (2, 2));
        t.resize(30, 10);
        assert_eq!((t.cur_row, t.cur_col), (2, 2), "cursor must not jump to the top-left");
        t.resize(2, 10); // narrower than the cursor offset
        assert_eq!(all_text(&t).trim_end(), "a\nb\n$");
        let (r, c) = (t.cur_row, t.cur_col);
        assert!(r >= 2 && c <= 1, "cursor stays after the prompt: {r},{c}");
        // Cursor far to the right of the text.
        let mut t = Term::new(20, 5, 10);
        feed(&mut t, "x\x1b[1;15H");
        t.resize(8, 5);
        assert_eq!((t.cur_row, t.cur_col), (1, 6));
    }

    #[test]
    fn widening_keeps_cursor_line_rows_for_shell_redraw() {
        // Prompt wrapped over 3 rows at 15 cols; cursor on its last row.
        let mut t = Term::new(15, 8, 100);
        feed(&mut t, "out1\r\nout2\r\n0123456789abcdefghijklmnopqrst> ");
        let (r0, c0) = (t.cur_row, t.cur_col);
        t.resize(60, 8);
        // Same rows as before (not joined), so a shell moving up 2 rows lands on the prompt's first row.
        assert_eq!((t.cur_row, t.cur_col), (r0, c0));
        assert!(t.row_wrapped(t.scrolled_total + (r0 - 1) as u64));
        // Older output still reflows normally and nothing is lost.
        assert!(all_text(&t).starts_with("out1\nout2\n0123456789abcdefghijklmnopqrst>"));
        // Simulate zsh: up 2, clear below, redraw -> out1/out2 intact.
        feed(&mut t, "\r\r\x1b[A\x1b[A\x1b[J0123456789abcdefghijklmnopqrst> "); // exact bytes zsh sent in our capture
        assert_eq!(&screen_text(&t)[..3], ["out1", "out2", "0123456789abcdefghijklmnopqrst>"].map(String::from));
    }

    const A: &str = "\x1b]133;A\x07";
    const B: &str = "\x1b]133;B\x07";
    const C: &str = "\x1b]133;C\x07";

    #[test]
    fn osc133_marks_track_prompt_state() {
        let mut t = Term::new(20, 5, 10);
        assert!(!t.integrated && !t.at_prompt);
        feed(&mut t, &format!("{A}$ {B}"));
        assert!(t.integrated && t.at_prompt);
        feed(&mut t, &format!("ls\r\n{C}out\r\n"));
        assert!(!t.at_prompt, "command running: not at a prompt");
        feed(&mut t, "\x1b]133;D\x07");
        assert!(!t.at_prompt);
    }

    #[test]
    fn shrink_at_marked_prompt_leaves_no_ghost_prompt() {
        let prompt = "0123456789abcdefghij> "; // 22 cells: wraps at 20 cols
        let mut t = Term::new(20, 8, 100);
        feed(&mut t, &format!("one two three four five\r\n{A}{prompt}{B}"));
        let (r0, c0) = (t.cur_row, t.cur_col);
        t.resize(10, 8);
        // Output above reflows from 2 to 3 rows (+1); the prompt block keeps its 2 rows (cropped),
        // so the cursor is still on the prompt's last row.
        assert_eq!((t.cur_row, t.cur_col), (r0 + 1, c0.min(9)));
        // zsh redraw after SIGWINCH: \r\r, up (rows-1 = 1), clear below, repaint at the new width.
        feed(&mut t, &format!("\r\r\x1b[A\x1b[J{A}{prompt}{B}"));
        let txt = all_text(&t);
        assert_eq!(txt.matches("0123456789").count(), 1, "ghost prompt left behind:\n{txt}");
        assert!(txt.starts_with("one two three four five\n0123456789abcdefghij>"), "{txt}");
    }

    #[test]
    fn widen_at_marked_prompt_and_running_command() {
        let prompt = "0123456789abcdefghij> ";
        let mut t = Term::new(10, 8, 100);
        feed(&mut t, &format!("one two three\r\n{A}{prompt}{B}"));
        t.resize(40, 8);
        feed(&mut t, &format!("\r\r\x1b[A\x1b[A\x1b[J{A}{prompt}{B}"));
        let txt = all_text(&t);
        assert_eq!(txt.matches("0123456789").count(), 1, "{txt}");
        assert!(txt.starts_with("one two three\n0123456789abcdefghij>"), "{txt}");

        // While a command runs (after mark C) there is no prompt block: output reflows, nothing cropped.
        let mut t = Term::new(20, 8, 100);
        feed(&mut t, &format!("{A}$ {B}cat\r\n{C}0123456789abcdefghijKLMNOP"));
        assert!(!t.at_prompt);
        t.resize(10, 8);
        assert_eq!(all_text(&t).trim_end(), "$ cat\n0123456789abcdefghijKLMNOP");
    }

    #[test]
    fn find_is_case_insensitive_and_covers_scrollback() {
        let mut t = Term::new(20, 3, 100);
        feed(&mut t, "Hello World\r\nfoo\r\nbar\r\nHELLO again\r\nx");
        let hits = t.find_all("hello");
        assert_eq!(hits.len(), 2);
        assert!(hits[0].0 < hits[1].0);
        assert_eq!((hits[0].1, hits[0].2), (0, 4));
        assert!(t.row_by_id(hits[0].0).is_some(), "hit in scrollback resolves");
        assert!(t.find_all("").is_empty());
        assert!(t.find_all("zzz").is_empty());
    }

    #[test]
    fn find_columns_with_wide_chars_and_clusters() {
        let mut t = Term::new(20, 3, 100);
        feed(&mut t, "日本語 Thai ที่นี่ end");
        assert_eq!(t.find_all("本語"), vec![(t.scrolled_total, 2, 5)]);
        let h = t.find_all("ที่นี่");
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].1, 12);
    }

    #[test]
    fn combining_mark_redraw_after_codepoint_backspace() {
        let all = |t: &Term| t.text_range((t.scrolled_total, 0), (t.scrolled_total, t.cols - 1));
        // ใช่ + backspace: zsh redraws "ช" over the cluster.
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "ใช่\x08ช");
        assert_eq!(t.grid[0].cells[0].ch, 'ใ');
        assert_eq!(t.grid[0].cells[1].ch, 'ช');
        assert_eq!(t.grid[0].cells[1].ext, 0);
        assert_eq!(t.cur_col, 2);
        assert_eq!(all(&t).trim_end(), "ใช");

        // ที่ + backspace x3
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "ที่\x08ที");
        assert_eq!(t.grid[0].cells[0].ch, 'ท');
        assert_eq!(t.cluster(t.grid[0].cells[0].ext), &['ี']);
        assert_eq!(t.cur_col, 1);
        assert_eq!(all(&t).trim_end(), "ที");
        feed(&mut t, "\x08ท");
        assert_eq!(t.grid[0].cells[0].ext, 0);
        assert_eq!(t.cur_col, 1);
        assert_eq!(all(&t).trim_end(), "ท");
        feed(&mut t, "\x08 \x08");
        assert_eq!(t.grid[0].cells[0].ch, ' ');
        assert_eq!(t.cur_col, 0);

        // น้ำ + backspace x2
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "น้ำ\x08\x08น้ \x08");
        assert_eq!(t.grid[0].cells[0].ch, 'น');
        assert_eq!(t.cluster(t.grid[0].cells[0].ext), &['้']);
        assert_eq!(t.grid[0].cells[1].ch, ' ');
        assert_eq!(t.cur_col, 1);
        assert_eq!(all(&t).trim_end(), "น้");
        feed(&mut t, "\x08น");
        assert_eq!(t.grid[0].cells[0].ch, 'น');
        assert_eq!(t.grid[0].cells[0].ext, 0);
        assert_eq!(t.cur_col, 1);
        assert_eq!(all(&t).trim_end(), "น");
    }
}


/// Phase 2 (RED) tests for first-class tmux support: `.workflow/spec.md` §3, §4, §6.1.
/// Every test asserts exact spec behavior; the features are stubbed, so most fail until Phase 3.
#[cfg(test)]
mod tmux_tests {
    use super::*;
    use crate::config::CursorShape;

    // ---------------------------------------------------------------- helpers

    fn feed(t: &mut Term, s: &str) { feed_bytes(t, s.as_bytes()); }
    fn feed_bytes(t: &mut Term, b: &[u8]) {
        let mut p = vte::Parser::new();
        p.advance(t, b);
    }
    /// Feed `s` and return exactly the bytes the terminal answered with (clears `reply` first).
    fn ask(t: &mut Term, s: &str) -> String {
        t.reply.clear();
        feed(t, s);
        String::from_utf8_lossy(&std::mem::take(&mut t.reply)).into_owned()
    }
    fn hex(s: &str) -> String { s.bytes().map(|b| format!("{b:02x}")).collect() }

    /// Text of one row, wide-continuation cells skipped, trailing blanks trimmed.
    fn line(t: &Term, r: usize) -> String {
        t.grid[r].cells.iter().filter(|c| c.attrs & WIDE_CONT == 0).map(|c| {
            let mut s = c.ch.to_string();
            s.extend(t.cluster(c.ext));
            s
        }).collect::<String>().trim_end().to_string()
    }
    /// Every cell's char (wide continuation shows as ' '), untrimmed: for column-exact asserts.
    fn raw(t: &Term, r: usize) -> String { t.grid[r].cells.iter().map(|c| c.ch).collect() }
    fn chars(t: &Term) -> Vec<Vec<char>> {
        t.grid.iter().map(|r| r.cells.iter().map(|c| c.ch).collect()).collect()
    }
    fn all_text(t: &Term) -> String {
        let first = t.scrolled_total - t.scrollback.len() as u64;
        t.text_range((first, 0), (t.scrolled_total + t.rows as u64 - 1, t.cols - 1))
    }

    /// Every WIDE has a WIDE_CONT right after it and every WIDE_CONT a WIDE right before it.
    fn assert_wide_pairing(t: &Term, ctx: &str) {
        assert_eq!(t.grid.len(), t.rows, "grid height != rows: {ctx}");
        for (r, row) in t.grid.iter().enumerate() {
            assert_eq!(row.cells.len(), t.cols, "row {r} width != cols: {ctx}");
            for (c, cell) in row.cells.iter().enumerate() {
                if cell.attrs & WIDE != 0 {
                    assert!(c + 1 < t.cols && row.cells[c + 1].attrs & WIDE_CONT != 0, "orphan WIDE at ({r},{c}): {ctx}");
                }
                if cell.attrs & WIDE_CONT != 0 {
                    assert!(c > 0 && row.cells[c - 1].attrs & WIDE != 0, "orphan WIDE_CONT at ({r},{c}): {ctx}");
                }
            }
        }
    }
    fn assert_cursor_in_bounds(t: &Term, ctx: &str) {
        assert!(t.cur_row < t.rows && t.cur_col < t.cols, "cursor ({},{}) outside {}x{}: {ctx}", t.cur_row, t.cur_col, t.cols, t.rows);
        assert!(t.top <= t.bot && t.bot < t.rows, "scroll region {}..={} outside {} rows: {ctx}", t.top, t.bot, t.rows);
        assert!(t.left <= t.right && t.right < t.cols, "margins {}..={} outside {} cols: {ctx}", t.left, t.right, t.cols);
    }

    /// Small deterministic xorshift RNG (no dependencies).
    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Rng { Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1) }
        fn n(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Fill row r with distinct letters, then home the cursor. Call before enabling any mode.
    fn fill(t: &mut Term) {
        for r in 0..t.rows {
            let row: String = (0..t.cols).map(|c| (b'a' + ((r * 5 + c) % 26) as u8) as char).collect();
            feed(t, &format!("\x1b[{};1H{row}", r + 1));
        }
        feed(t, "\x1b[1;1H");
    }
    // Reference model for margin-bounded scrolling (rows top..=bot, columns l..=r).
    fn model_up(m: &mut [Vec<char>], top: usize, bot: usize, l: usize, r: usize, n: usize) {
        let n = n.min(bot - top + 1);
        for _ in 0..n {
            for row in top..bot { for c in l..=r { m[row][c] = m[row + 1][c]; } }
            for c in l..=r { m[bot][c] = ' '; }
        }
    }
    fn model_down(m: &mut [Vec<char>], top: usize, bot: usize, l: usize, r: usize, n: usize) {
        let n = n.min(bot - top + 1);
        for _ in 0..n {
            for row in (top + 1..=bot).rev() { for c in l..=r { m[row][c] = m[row - 1][c]; } }
            for c in l..=r { m[top][c] = ' '; }
        }
    }
    fn model_ich(m: &mut [Vec<char>], row: usize, col: usize, edge: usize, n: usize) {
        let n = n.min(edge - col + 1);
        for c in (col + n..=edge).rev() { m[row][c] = m[row][c - n]; }
        for c in col..col + n { m[row][c] = ' '; }
    }
    fn model_dch(m: &mut [Vec<char>], row: usize, col: usize, edge: usize, n: usize) {
        let n = n.min(edge - col + 1);
        for c in col..=edge - n { m[row][c] = m[row][c + n]; }
        for c in edge + 1 - n..=edge { m[row][c] = ' '; }
    }

    // ---------------------------------------------------------------- §4.1 / §3.2.1 / §4.2

    #[test]
    fn cell_is_16_bytes() {
        assert_eq!(std::mem::size_of::<Cell>(), 16);
    }

    #[test]
    fn sgr_double_colon_underline_styles() {
        let ul = |t: &Term| (t.attrs & UNDERLINE != 0, (t.attrs & UL_MASK) >> UL_SHIFT);
        for (seq, want) in [
            ("\x1b[4::3m", UL_CURLY), ("\x1b[4::2m", UL_DOUBLE), ("\x1b[4::4m", UL_DOTTED),
            ("\x1b[4::5m", UL_DASHED), ("\x1b[4::1m", UL_SINGLE),
            // The single-colon forms tmux emits keep working.
            ("\x1b[4:3m", UL_CURLY), ("\x1b[4:2m", UL_DOUBLE), ("\x1b[4:4m", UL_DOTTED), ("\x1b[4:5m", UL_DASHED),
        ] {
            let mut t = Term::new(20, 4, 100);
            feed(&mut t, seq);
            assert_eq!(ul(&t), (true, want), "{seq:?}");
            // The sub-parameters must not leak out as their own SGR codes (3 = italic, 2 = dim ...).
            assert_eq!(t.attrs & (ITALIC | DIM | BOLD), 0, "{seq:?} leaked a sub-parameter");
            assert_eq!((t.fg, t.bg), (Color::DEFAULT, Color::DEFAULT), "{seq:?}");
        }
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b[1;4::3m");
        assert_eq!((t.attrs & BOLD != 0, ul(&t)), (true, (true, UL_CURLY)));
        feed(&mut t, "\x1b[4::0m");
        assert_eq!(t.attrs, BOLD, "4::0 clears the underline and keeps BOLD");
        feed(&mut t, "\x1b[4:3m\x1b[4:0m");
        assert_eq!(t.attrs, BOLD, "4:0 behaves the same");
        // A following code in the same sequence is not swallowed by the double-colon group.
        feed(&mut t, "\x1b[0;4::3;31m");
        assert_eq!((ul(&t), t.fg), ((true, UL_CURLY), Color::idx(1)));
    }

    #[test]
    fn mouse_mode_xterm_reset_semantics() {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b[?1003h");
        assert_eq!(t.mouse, MouseMode::Motion);
        feed(&mut t, "\x1b[?1000l");
        assert_eq!(t.mouse, MouseMode::Off, "xterm: resetting 1000 turns every tracking mode off");
        // tmux detach + attach.
        feed(&mut t, "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        assert_eq!(t.mouse, MouseMode::Drag);
        assert!(t.mouse_sgr);
        feed(&mut t, "\x1b[?1002l");
        assert_eq!(t.mouse, MouseMode::Off);
        feed(&mut t, "\x1b[?1003h\x1b[?1002l");
        assert_eq!(t.mouse, MouseMode::Off);
    }

    // ---------------------------------------------------------------- §3.2.2 DECLRMM / DECSLRM

    #[test]
    fn declrmm_decsrm_scroll_and_edit() {
        // --- Independent scrolling of the two halves; siblings untouched; no scrollback.
        let mut t = Term::new(20, 6, 100);
        fill(&mut t);
        let mut m = chars(&t);
        feed(&mut t, "\x1b[?69h\x1b[1;10s");
        assert!(t.left_right_margins);
        assert_eq!((t.left, t.right), (0, 9));
        assert_eq!((t.cur_row, t.cur_col), (0, 0), "DECSLRM homes the cursor");
        feed(&mut t, "\x1b[6;1H\n"); // LF at the bottom margin, inside [left, right]
        model_up(&mut m, 0, 5, 0, 9, 1);
        assert_eq!(chars(&t), m, "left half scrolled up, right half untouched");
        assert!(t.scrollback.is_empty() && t.scrolled_total == 0, "margin scrolls never reach scrollback");
        assert_eq!(t.cur_row, 5);

        feed(&mut t, "\x1b[11;20s\x1b[1;11H\x1bM"); // RI at the top margin inside the right half
        assert_eq!((t.left, t.right), (10, 19));
        model_down(&mut m, 0, 5, 10, 19, 1);
        assert_eq!(chars(&t), m, "right half scrolled down, left half untouched");
        assert!(t.scrollback.is_empty() && t.scrolled_total == 0);
        assert_eq!((t.cur_row, t.cur_col), (0, 10));

        feed(&mut t, "\x1b[2S");
        model_up(&mut m, 0, 5, 10, 19, 2);
        assert_eq!(chars(&t), m, "SU is bounded by the margins");
        feed(&mut t, "\x1b[1T");
        model_down(&mut m, 0, 5, 10, 19, 1);
        assert_eq!(chars(&t), m, "SD is bounded by the margins");
        assert!(t.scrollback.is_empty() && t.scrolled_total == 0);

        // --- Bare CSI s resets the margins while mode 69 is on, then full-width scrolling feeds scrollback.
        feed(&mut t, "\x1b[3;3H\x1b[s");
        assert_eq!((t.left, t.right), (0, 19));
        assert_eq!((t.cur_row, t.cur_col), (0, 0));
        feed(&mut t, "\x1b[6;1H\n");
        assert_eq!(t.scrollback.len(), 1, "full-width scroll still pushes the row to scrollback");

        // --- Mode 69 off: CSI s is SCOSC (save cursor) and CSI Pl;Pr s changes nothing.
        feed(&mut t, "\x1b[?69l");
        assert!(!t.left_right_margins);
        assert_eq!((t.left, t.right), (0, 19));
        feed(&mut t, "\x1b[4;5H\x1b[s\x1b[1;1H\x1b[u");
        assert_eq!((t.cur_row, t.cur_col), (3, 4), "CSI s saved the cursor");
        feed(&mut t, "\x1b[2;10H\x1b[2;10s");
        assert_eq!((t.left, t.right), (0, 19), "mode 69 is off: no margins");
        feed(&mut t, "\x1b[1;1H\x1b[u");
        assert_eq!((t.cur_row, t.cur_col), (1, 9), "CSI 2;10 s was a plain save-cursor at the cursor position");
        // Turning 69 off drops margins that were set.
        feed(&mut t, "\x1b[?69h\x1b[5;15s\x1b[?69l");
        assert_eq!((t.left, t.right), (0, 19));

        // --- Invalid and partial DECSLRM.
        feed(&mut t, "\x1b[?69h\x1b[5;15s");
        assert_eq!((t.left, t.right), (4, 14));
        feed(&mut t, "\x1b[3;7H");
        for bad in ["\x1b[15;10s", "\x1b[5;5s", "\x1b[10;10s", "\x1b[40;10s"] {
            feed(&mut t, bad);
            assert_eq!((t.left, t.right), (4, 14), "{bad:?} must be ignored");
            assert_eq!((t.cur_row, t.cur_col), (2, 6), "{bad:?} must not home the cursor");
        }
        feed(&mut t, "\x1b[;5s");
        assert_eq!((t.left, t.right), (0, 4), "omitted left defaults to 1");
        feed(&mut t, "\x1b[3s");
        assert_eq!((t.left, t.right), (2, 19), "omitted right defaults to the last column");
        feed(&mut t, "\x1b[3;99s");
        assert_eq!((t.left, t.right), (2, 19), "right is clamped to the last column");
        feed(&mut t, "\x1b[?6h\x1b[5;10s");
        assert_eq!((t.cur_row, t.cur_col), (0, 4), "with origin mode on DECSLRM homes to the margin corner");
    }

    #[test]
    fn declrmm_cursor_outside_margins_does_not_scroll_or_edit() {
        let mut t = Term::new(20, 6, 100);
        fill(&mut t);
        feed(&mut t, "\x1b[?69h\x1b[1;10s\x1b[2;5r"); // columns 0..=9, rows 1..=4
        assert_eq!((t.left, t.right, t.top, t.bot), (0, 9, 1, 4));
        let before = chars(&t);
        // LF at the bottom margin with the cursor right of the margins: no scroll.
        feed(&mut t, "\x1b[5;15H\n");
        assert_eq!(chars(&t), before, "LF outside the margins must not scroll");
        assert_eq!(t.cur_row, 4);
        assert!(t.scrollback.is_empty() && t.scrolled_total == 0);
        // RI at the top margin: no scroll either.
        feed(&mut t, "\x1b[2;15H\x1bM");
        assert_eq!(chars(&t), before, "RI outside the margins must not scroll");
        assert_eq!(t.cur_row, 1);
        // Away from the margins' rows the cursor still moves normally.
        feed(&mut t, "\x1b[3;15H\n");
        assert_eq!(t.cur_row, 3);
        feed(&mut t, "\x1bM");
        assert_eq!(t.cur_row, 2);
        // ICH / DCH / IL / DL are ignored while the cursor is outside [left, right].
        feed(&mut t, "\x1b[3;15H\x1b[2@\x1b[2P\x1b[2L\x1b[2M");
        assert_eq!(chars(&t), before, "edits outside the margins are ignored");
        assert_eq!((t.cur_row, t.cur_col), (2, 14), "IL/DL ignored: the cursor is not moved to the margin");
        // A column left of `left` is outside as well.
        feed(&mut t, "\x1b[?69h\x1b[5;10s\x1b[3;2H\x1b[@\x1b[P\x1b[L\x1b[M");
        assert_eq!(chars(&t), before);
        assert_eq!((t.cur_row, t.cur_col), (2, 1));
    }

    #[test]
    fn declrmm_ich_dch_il_dl_inside_margins() {
        let mut t = Term::new(20, 6, 100);
        fill(&mut t);
        let mut m = chars(&t);
        feed(&mut t, "\x1b[?69h\x1b[5;10s\x1b[2;5r"); // columns 4..=9, rows 1..=4
        assert_eq!((t.left, t.right, t.top, t.bot), (4, 9, 1, 4));
        // ICH: shift within cur_col..=right only.
        feed(&mut t, "\x1b[3;6H\x1b[2@");
        model_ich(&mut m, 2, 5, 9, 2);
        assert_eq!(chars(&t), m);
        assert_eq!(raw(&t, 2)[10..], m[2][10..].iter().collect::<String>(), "columns past right untouched");
        feed(&mut t, "\x1b[3;6H\x1b[100@");
        model_ich(&mut m, 2, 5, 9, 100);
        assert_eq!(chars(&t), m, "huge ICH blanks cur_col..=right only");
        // DCH.
        feed(&mut t, "\x1b[4;6H\x1b[2P");
        model_dch(&mut m, 3, 5, 9, 2);
        assert_eq!(chars(&t), m);
        feed(&mut t, "\x1b[4;5H\x1b[100P");
        model_dch(&mut m, 3, 4, 9, 100);
        assert_eq!(chars(&t), m);
        // IL: rows cur_row..=bot, columns left..=right; cursor goes to the left margin.
        feed(&mut t, "\x1b[3;7H\x1b[L");
        model_down(&mut m, 2, 4, 4, 9, 1);
        assert_eq!(chars(&t), m);
        assert_eq!((t.cur_row, t.cur_col), (2, 4));
        // DL.
        feed(&mut t, "\x1b[3;7H\x1b[2M");
        model_up(&mut m, 2, 4, 4, 9, 2);
        assert_eq!(chars(&t), m);
        assert_eq!((t.cur_row, t.cur_col), (2, 4));
        // IL/DL outside the vertical region are ignored.
        let before = chars(&t);
        feed(&mut t, "\x1b[1;6H\x1b[L\x1b[M\x1b[6;6H\x1b[L\x1b[M");
        assert_eq!(chars(&t), before);
        assert!(t.scrollback.is_empty() && t.scrolled_total == 0);
    }

    #[test]
    fn declrmm_put_wraps_inside_margins_and_at_screen_edge_outside() {
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, "\x1b[?69h\x1b[5;10s");
        // Inside: wrap at `right` back to `left` of the next row.
        feed(&mut t, "\x1b[3;9HXYZ");
        assert_eq!(&raw(&t, 2)[8..10], "XY");
        assert_eq!(t.grid[3].cells[4].ch, 'Z', "wrapped to the left margin of the next row");
        assert_eq!((t.cur_row, t.cur_col), (3, 5));
        assert!(!t.grid[2].wrapped, "a margin wrap is not a soft wrap");
        // Writing at `right` leaves the cursor there with a pending wrap.
        feed(&mut t, "\x1b[5;10Hq");
        assert_eq!((t.cur_row, t.cur_col), (4, 9));
        assert!(t.wrap_pending);
        // Outside (right of `right`): wrap at the screen edge to column 0.
        feed(&mut t, "\x1b[1;18HABCD");
        assert_eq!(&raw(&t, 0)[17..], "ABC");
        assert_eq!(t.grid[1].cells[0].ch, 'D', "wraps at the screen edge to column 0, not to `left`");
        assert_eq!((t.cur_row, t.cur_col), (1, 1));
        assert!(!t.grid[0].wrapped);
        // Full-width margins keep the old behavior: a soft wrap.
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "\x1b[?69h\x1b[1;10s\x1b[1;9HABC");
        assert!(t.grid[0].wrapped);
        assert_eq!(t.grid[1].cells[0].ch, 'C');
    }

    #[test]
    fn declrmm_cursor_motion_and_origin() {
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, "\x1b[?69h\x1b[5;10s"); // columns 4..=9
        let at = |t: &mut Term, s: &str| { feed(t, s); (t.cur_row, t.cur_col) };
        // CR goes to the left margin when the cursor is at or right of it.
        assert_eq!(at(&mut t, "\x1b[1;8H\r"), (0, 4));
        assert_eq!(at(&mut t, "\x1b[1;16H\r"), (0, 4));
        assert_eq!(at(&mut t, "\x1b[1;3H\r"), (0, 0), "left of the margin: column 0");
        // BS stops at the left margin.
        assert_eq!(at(&mut t, "\x1b[1;5H\x08"), (0, 4));
        assert_eq!(at(&mut t, "\x1b[1;7H\x08"), (0, 5));
        assert_eq!(at(&mut t, "\x1b[1;3H\x08"), (0, 1));
        assert_eq!(at(&mut t, "\x1b[1;1H\x08"), (0, 0));
        // HT / CHT stop at `right` inside the margins, run on outside them.
        assert_eq!(at(&mut t, "\x1b[1;6H\t"), (0, 8));
        assert_eq!(at(&mut t, "\t"), (0, 9), "the next stop (16) is past `right`");
        assert_eq!(at(&mut t, "\x1b[1;5H\x1b[2I"), (0, 9));
        assert_eq!(at(&mut t, "\x1b[1;13H\t"), (0, 16), "outside the margins tabs are not clamped");
        // CBT stops at `left` inside the margins.
        assert_eq!(at(&mut t, "\x1b[1;10H\x1b[Z"), (0, 8));
        assert_eq!(at(&mut t, "\x1b[Z"), (0, 4), "the previous stop (0) is left of `left`");
        assert_eq!(at(&mut t, "\x1b[1;10H\x1b[2Z"), (0, 4));
        assert_eq!(at(&mut t, "\x1b[1;13H\x1b[Z"), (0, 8));
        assert_eq!(at(&mut t, "\x1b[1;3H\x1b[Z"), (0, 0), "outside: not clamped to `left`");
        // CUF / CUB are clamped by the margins when the cursor starts inside them.
        assert_eq!(at(&mut t, "\x1b[1;5H\x1b[100C"), (0, 9));
        assert_eq!(at(&mut t, "\x1b[1;8H\x1b[100D"), (0, 4));
        assert_eq!(at(&mut t, "\x1b[1;13H\x1b[100C"), (0, 19));
        assert_eq!(at(&mut t, "\x1b[1;13H\x1b[100D"), (0, 0));
        assert_eq!(at(&mut t, "\x1b[1;3H\x1b[100C"), (0, 19), "starting left of `left` is outside the margins");

        // Origin mode on: coordinates are relative to the margin corner.
        assert_eq!(at(&mut t, "\x1b[?6h"), (0, 4));
        assert_eq!(at(&mut t, "\x1b[2;3H"), (1, 6));
        assert_eq!(at(&mut t, "\x1b[99;99H"), (5, 9));
        assert_eq!(at(&mut t, "\x1b[3G"), (5, 6), "CHA is relative to `left`");
        assert_eq!(at(&mut t, "\x1b[99G"), (5, 9));
        assert_eq!(at(&mut t, "\x1b[1G"), (5, 4));
        assert_eq!(at(&mut t, "\x1b[3`"), (5, 6), "HPA the same");
        assert_eq!(at(&mut t, "\x1b[2;3H"), (1, 6));
        assert_eq!(ask(&mut t, "\x1b[6n"), "\x1b[2;3R", "DSR is relative to the margin corner");
        // Origin mode with a vertical region as well.
        feed(&mut t, "\x1b[2;5r");
        assert_eq!((t.cur_row, t.cur_col), (1, 4), "DECSTBM homes to (top, left) in origin mode");
        assert_eq!(at(&mut t, "\x1b[99;99H"), (4, 9));
        assert_eq!(ask(&mut t, "\x1b[6n"), "\x1b[4;6R");

        // Origin mode off: absolute coordinates, no margin clamping.
        assert_eq!(at(&mut t, "\x1b[?6l"), (0, 0));
        assert_eq!(at(&mut t, "\x1b[3;12H"), (2, 11));
        assert_eq!(ask(&mut t, "\x1b[6n"), "\x1b[3;12R");
        assert_eq!(at(&mut t, "\x1b[3G"), (2, 2));
        assert_eq!(at(&mut t, "\x1b[99G"), (2, 19));
        assert_eq!(at(&mut t, "\x1b[99;99H"), (5, 19));
    }

    #[test]
    fn declrmm_wide_char_boundary_cleanup() {
        let wide = |t: &Term, r: usize, c: usize| t.grid[r].cells[c].attrs & (WIDE | WIDE_CONT);
        let setup = || {
            let mut t = Term::new(20, 4, 100);
            for r in 1..4 { feed(&mut t, &format!("\x1b[{};1H{}", r + 1, "x".repeat(20))); }
            // Two wide chars straddling the margin edges 4 and 9: columns (3,4) and (9,10).
            feed(&mut t, "\x1b[1;4H日\x1b[1;10H日");
            assert_eq!((wide(&t, 0, 3), wide(&t, 0, 4), wide(&t, 0, 9), wide(&t, 0, 10)), (WIDE, WIDE_CONT, WIDE, WIDE_CONT));
            feed(&mut t, "\x1b[?69h\x1b[5;10s");
            t
        };
        let blank = |t: &Term, r: usize, c: usize| t.grid[r].cells[c].ch == ' ' && wide(t, r, c) == 0;

        let mut t = setup();
        feed(&mut t, "\x1b[S");
        assert_wide_pairing(&t, "SU");
        assert!(blank(&t, 0, 3), "WIDE at left-1 lost its partner: blanked");
        assert!(blank(&t, 0, 10), "WIDE_CONT at right+1 lost its partner: blanked");
        assert_eq!(&raw(&t, 0)[4..10], "xxxxxx");

        let mut t = setup();
        feed(&mut t, "\x1b[T");
        assert_wide_pairing(&t, "SD");
        assert!(blank(&t, 0, 3) && blank(&t, 0, 10), "row 0 halves outside the margins");
        assert!(blank(&t, 1, 4), "WIDE_CONT scrolled in at `left` without its WIDE");
        assert!(blank(&t, 1, 9), "WIDE scrolled in at `right` without its WIDE_CONT");

        let mut t = setup();
        feed(&mut t, "\x1b[1;5H\x1b[P"); // DCH at the WIDE_CONT half sitting at `left`
        assert_wide_pairing(&t, "DCH at left");
        assert!(blank(&t, 0, 3));

        let mut t = setup();
        feed(&mut t, "\x1b[1;5H\x1b[@"); // ICH at the WIDE_CONT half sitting at `left`
        assert_wide_pairing(&t, "ICH at left");
        assert!(blank(&t, 0, 3));

        let mut t = setup();
        feed(&mut t, "\x1b[1;6H\x1b[@"); // ICH pushes the WIDE at `right` out of the margins
        assert_wide_pairing(&t, "ICH to right");
        assert!(blank(&t, 0, 10), "its WIDE_CONT outside the margins is blanked");

        let mut t = setup();
        feed(&mut t, "\x1b[1;6H\x1b[P"); // DCH moves the WIDE at `right` away from its WIDE_CONT
        assert_wide_pairing(&t, "DCH to left");
        assert!(blank(&t, 0, 10));

        let mut t = setup();
        feed(&mut t, "\x1b[1;5H\x1b[2L");
        assert_wide_pairing(&t, "IL");
        assert!(blank(&t, 0, 3) && blank(&t, 0, 10), "IL blanks the halves it separates");
        let mut t = setup();
        feed(&mut t, "\x1b[1;5H\x1b[2M");
        assert_wide_pairing(&t, "DL");
        assert!(blank(&t, 0, 3) && blank(&t, 0, 10), "DL blanks the halves it separates");
    }

    /// Margin / scroll / edit / resize fuzz: pairing, bounds and "never touch outside [left, right]".
    #[test]
    fn declrmm_fuzz_pairing_bounds_and_untouched_outside_margins() {
        for seed in 0..40u64 {
            let mut rng = Rng::new(seed + 1);
            let (c0, r0) = (6 + rng.n(30), 3 + rng.n(10));
            let mut t = Term::new(c0, r0, 50);
            // Deterministic prologue: the feature must exist at all.
            feed(&mut t, "\x1b[?69h\x1b[3;5s");
            assert!(t.left_right_margins && (t.left, t.right) == (2, 4), "seed {seed}: DECSLRM not applied");
            let words = ["ab", "hello", "日本語", "x", "ก็", "😀", "████"];
            for step in 0..400 {
                let (rows, cols) = (t.rows, t.cols);
                let before: Vec<Vec<Cell>> = t.grid.iter().map(|r| r.cells.clone()).collect();
                let (m_on, ml, mr, mtop, mbot) = (t.left_right_margins, t.left, t.right, t.top, t.bot);
                let sb_before = (t.scrollback.len(), t.scrolled_total);
                let n = 1 + rng.n(4);
                // `kind`: 1 = margin-bounded scroll/edit, 2 = anything else
                let (seq, kind): (String, u8) = match rng.n(26) {
                    0 | 1 => (words[rng.n(words.len())].to_string(), 2),
                    2 => ("\n".into(), 1),
                    3 => ("\x1bM".into(), 1),
                    4 | 5 => (format!("\x1b[{};{}H", 1 + rng.n(rows + 1), 1 + rng.n(cols + 1)), 2),
                    6 => (format!("\x1b[{n}S"), 1),
                    7 => (format!("\x1b[{n}T"), 1),
                    8 => (format!("\x1b[{n}L"), 1),
                    9 => (format!("\x1b[{n}M"), 1),
                    10 => (format!("\x1b[{n}@"), 1),
                    11 => (format!("\x1b[{n}P"), 1),
                    12 | 13 => (format!("\x1b[{};{}s", rng.n(cols + 3), rng.n(cols + 3)), 2),
                    14 => (if rng.n(4) == 0 { "\x1b[?69l".into() } else { "\x1b[?69h".into() }, 2),
                    15 => (format!("\x1b[{};{}r", rng.n(rows + 2), rng.n(rows + 2)), 2),
                    16 => (format!("\x1b[{}t", 1), 2), // unrelated CSI: must be harmless
                    17 => (if rng.n(2) == 0 { "\x1b[4h".into() } else { "\x1b[4l".into() }, 2),
                    18 => (format!("\x1b[{};{};{};{};{}$x", [0, 65, 42, 32][rng.n(4)], rng.n(rows + 2), rng.n(cols + 2), rng.n(rows + 2), rng.n(cols + 2)), 2),
                    19 => (format!("\x1b[{};{};{};{}$z", rng.n(rows + 2), rng.n(cols + 2), rng.n(rows + 2), rng.n(cols + 2)), 2),
                    20 => (["\r", "\x08", "\t", "\x1b[Z", "\x1b[3I"][rng.n(5)].into(), 2),
                    21 => (if rng.n(2) == 0 { "\x1b[?6h".into() } else { "\x1b[?6l".into() }, 2),
                    22 => (if rng.n(2) == 0 { "\x1b7".into() } else { "\x1b8".into() }, 2),
                    23 => (format!("\x1b[{}C\x1b[{}D", rng.n(10), rng.n(10)), 2),
                    24 => ("\x1b[s".into(), 2),
                    _ => ("__resize__".into(), 3),
                };
                let ctx = format!("seed {seed} step {step} op {seq:?} (state: {cols}x{rows} margins {m_on}:{ml}..={mr} region {mtop}..={mbot})");
                if kind == 3 {
                    t.resize(2 + rng.n(40), 1 + rng.n(14));
                } else {
                    feed(&mut t, &seq);
                }
                assert_wide_pairing(&t, &ctx);
                assert_cursor_in_bounds(&t, &ctx);
                let restricted = kind == 1 && m_on && (ml > 0 || mr < cols - 1) && (t.cols, t.rows) == (cols, rows)
                    && t.left_right_margins && (t.left, t.right) == (ml, mr);
                if restricted {
                    assert_eq!((t.scrollback.len(), t.scrolled_total), sb_before, "margin-bounded op reached scrollback: {ctx}");
                    for r in 0..rows {
                        for c in 0..cols {
                            let (old, new) = (before[r][c], t.grid[r].cells[c]);
                            if old == new { continue; }
                            let edge = (ml > 0 && c + 1 == ml) || (mr + 1 < cols && c == mr + 1);
                            let inside = c >= ml && c <= mr;
                            let partner_blanked = edge && old.attrs & (WIDE | WIDE_CONT) != 0
                                && new.ch == ' ' && new.attrs & (WIDE | WIDE_CONT) == 0;
                            assert!(inside || partner_blanked, "({r},{c}) outside [{ml},{mr}] changed {old:?} -> {new:?}: {ctx}");
                        }
                    }
                }
            }
        }
    }

    /// Pre-existing bug surfaced by the pairing invariant (not new in the spec): a wide char that
    /// does not fit on the last column erases from a WIDE_CONT cell without blanking its WIDE half.
    #[test]
    fn wide_char_that_does_not_fit_leaves_no_orphan_wide() {
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "日日日日日\x1b[1;10H日"); // cursor on the WIDE_CONT at the last column
        assert_wide_pairing(&t, "wide char printed over the last column's continuation cell");
        assert_eq!(t.grid[1].cells[0].ch, '日', "the char wrapped to the next row");
        assert_eq!(t.grid[0].cells[8].ch, ' ', "the half-erased wide char is blanked");
    }

    // ---------------------------------------------------------------- §3.2.3 ACS and DECSC/DECRC

    #[test]
    fn dec_special_graphics_acs_and_saved_cursor() {
        // --- G0 line drawing.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b(0lqqk\r\nx  x\r\nmqqj\x1b(B");
        assert_eq!((line(&t, 0), line(&t, 1), line(&t, 2)), ("┌──┐".to_string(), "│  │".to_string(), "└──┘".to_string()));
        assert!(!t.g0_acs);
        feed(&mut t, "\r\nq");
        assert_eq!(line(&t, 3), "q", "ESC ( B restores ASCII");
        // --- G1 + SO / SI.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b)0q\x0eq\x0fq");
        assert_eq!(line(&t, 0), "q─q", "G1 is only used between SO and SI");
        assert!(t.g1_acs && !t.gl_is_g1);
        feed(&mut t, "\r\n\x0e\x1b)Bq");
        assert_eq!(line(&t, 1), "q", "G1 switched back to ASCII");
        feed(&mut t, "\r\n\x0f\x1b(0\x0eq\x0fq");
        assert_eq!(line(&t, 2), "q─", "G0 is not used while SO selects G1");
        // --- Complete table.
        let table = [
            ('j', '┘'), ('k', '┐'), ('l', '┌'), ('m', '└'), ('n', '┼'), ('q', '─'), ('t', '├'), ('u', '┤'),
            ('v', '┴'), ('w', '┬'), ('x', '│'), ('`', '◆'), ('a', '▒'), ('f', '°'), ('g', '±'), ('o', '⎺'),
            ('p', '⎻'), ('r', '⎼'), ('s', '⎽'), ('y', '≤'), ('z', '≥'), ('{', 'π'), ('|', '≠'), ('}', '£'),
            ('~', '·'), ('_', ' '),
        ];
        let mut t = Term::new(40, 3, 100);
        feed(&mut t, "\x1b(0");
        for (from, to) in table { feed(&mut t, &from.to_string()); assert_eq!(t.grid[0].cells[t.cur_col - 1].ch, to, "{from:?}"); }
        feed(&mut t, "bcdeAZ09");
        let tail: String = t.grid[0].cells[table.len()..table.len() + 8].iter().map(|c| c.ch).collect();
        assert_eq!(tail, "bcdeAZ09", "other chars pass through unchanged");

        // --- DECSC / DECRC save and restore the whole set, but not autowrap.
        let mut t = Term::new(20, 10, 100);
        feed(&mut t, "\x1b[3;10r\x1b[?6h\x1b(0\x1b)0\x0e\x1b[1;31m\x1b[2;4H\x1b7");
        assert_eq!((t.cur_row, t.cur_col), (3, 3));
        feed(&mut t, "\x1b[?6l\x1b(B\x1b)B\x0f\x1b[0m\x1b[1;1H\x1b[?7l");
        assert!(!t.origin && !t.g0_acs && !t.g1_acs && !t.gl_is_g1 && !t.autowrap);
        feed(&mut t, "\x1b8");
        assert!(t.origin && t.g0_acs && t.g1_acs && t.gl_is_g1, "origin and charsets restored");
        assert_eq!((t.cur_row, t.cur_col), (3, 3));
        assert_eq!((t.attrs, t.fg), (BOLD, Color::idx(1)), "SGR restored");
        assert!(!t.autowrap, "DECRC does not touch autowrap (it was switched off after DECSC)");
        // Pending wrap is saved too.
        let mut t = Term::new(10, 4, 100);
        feed(&mut t, "\x1b[1;10Hx");
        assert!(t.wrap_pending);
        feed(&mut t, "\x1b7\x1b[3;3H");
        assert!(!t.wrap_pending);
        feed(&mut t, "\x1b8y");
        assert_eq!(t.grid[0].cells[9].ch, 'x');
        assert_eq!(t.grid[1].cells[0].ch, 'y', "the restored pending wrap applies to the next char");
        // --- The resize regression: Saved::default() must never turn autowrap off.
        let mut t = Term::new(20, 5, 100);
        assert!(t.autowrap);
        t.resize(30, 6);
        feed(&mut t, "\x1b8");
        assert!(t.autowrap, "resize + ESC 8 keeps autowrap == true");
        assert!(!t.origin && !t.g0_acs && !t.g1_acs && !t.gl_is_g1);
        assert_eq!((t.cur_row, t.cur_col, t.attrs), (0, 0, 0));
        feed(&mut t, "x".repeat(30).as_str());
        feed(&mut t, "y");
        assert_eq!(t.grid[1].cells[0].ch, 'y', "autowrap still wraps");
    }

    #[test]
    fn alt_screen_1049_saves_charset_and_origin_before_resetting_them() {
        let mut t = Term::new(20, 10, 100);
        feed(&mut t, "main\x1b[3;8r\x1b[?6h\x1b(0\x1b)0\x0e\x1b[2;3H");
        let pos = (t.cur_row, t.cur_col);
        feed(&mut t, "\x1b[?1049h");
        assert!(t.on_alt);
        assert!(!t.origin && !t.wrap_pending, "the alt screen starts with origin mode off");
        assert_eq!((t.left, t.right), (0, 19));
        feed(&mut t, "\x1b[?1049l");
        assert!(t.origin && t.g0_acs && t.g1_acs && t.gl_is_g1, "saved before the alt-screen reset: origin/charsets come back");
        assert_eq!((t.cur_row, t.cur_col), pos);
    }

    // ---------------------------------------------------------------- §3.2.4 IRM

    #[test]
    fn insert_mode_irm() {
        // Shift right, dropping what falls off the edge.
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "abcdefghij\x1b[1;3H\x1b[4hX");
        assert_eq!(line(&t, 0), "abXcdefghi");
        assert_eq!(t.cur_col, 3);
        feed(&mut t, "YZ");
        assert_eq!(line(&t, 0), "abXYZcdefg");
        // CSI 4 l restores overwrite.
        feed(&mut t, "\x1b[4l\x1b[1;3HQ");
        assert_eq!(line(&t, 0), "abQYZcdefg");
        // A wide char shifts by two.
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "abcdefghij\x1b[1;3H\x1b[4h日");
        assert_eq!(line(&t, 0), "ab日cdefgh");
        assert_wide_pairing(&t, "IRM wide insert");
        // A wide char pushed over the right edge is blanked, not cut in half.
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "abcdefgh日\x1b[1;1H\x1b[4hX");
        assert_eq!(raw(&t, 0), "Xabcdefgh ");
        assert_wide_pairing(&t, "IRM pushes WIDE off the edge");
        // Inserting in the middle of a wide char blanks both halves.
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "ab日cdef\x1b[1;4H\x1b[4hX"); // cursor on the WIDE_CONT half
        assert_wide_pairing(&t, "IRM inside a wide char");
        assert_eq!(line(&t, 0), "ab X cdef");
        // Bounded by the right margin; columns past it stay put.
        let mut t = Term::new(20, 3, 100);
        feed(&mut t, "abcdefghijklmnopqrst\x1b[?69h\x1b[1;10s\x1b[1;3H\x1b[4hX");
        assert_eq!(line(&t, 0), "abXcdefghiklmnopqrst");
        // Cursor outside the margins: shift to the screen edge.
        let mut t = Term::new(20, 3, 100);
        feed(&mut t, "abcdefghijklmnopqrst\x1b[?69h\x1b[1;10s\x1b[1;13H\x1b[4hX");
        assert_eq!(line(&t, 0), "abcdefghijklXmnopqrs");
        // Zero-width marks attach in place and are never shifted on their own.
        let mut t = Term::new(10, 3, 100);
        feed(&mut t, "xyz\x1b[1;2H\x1b[4hก\u{0E34}");
        assert_eq!(line(&t, 0), "xกิyz");
        // DECRQM for ANSI mode 4.
        let mut t = Term::new(10, 3, 100);
        assert_eq!(ask(&mut t, "\x1b[4$p"), "\x1b[4;2$y");
        feed(&mut t, "\x1b[4h");
        assert!(t.insert_mode);
        assert_eq!(ask(&mut t, "\x1b[4$p"), "\x1b[4;1$y");
        feed(&mut t, "\x1b[4l");
        assert_eq!(ask(&mut t, "\x1b[4$p"), "\x1b[4;2$y");
        assert_eq!(ask(&mut t, "\x1b[20$p\x1b[12$p"), "\x1b[20;0$y\x1b[12;0$y");
    }

    // ---------------------------------------------------------------- §3.2.5 DECFRA / DECERA

    fn full(t: &mut Term, ch: char) {
        for r in 0..t.rows { feed(t, &format!("\x1b[{};1H{}", r + 1, ch.to_string().repeat(t.cols))); }
        feed(t, "\x1b[1;1H");
    }
    /// The set of cells that differ from `base` as (row, col).
    fn changed(t: &Term, base: char) -> Vec<(usize, usize)> {
        let mut v = Vec::new();
        for (r, row) in t.grid.iter().enumerate() { for (c, cell) in row.cells.iter().enumerate() { if cell.ch != base { v.push((r, c)); } } }
        v
    }
    fn rect(r0: usize, r1: usize, c0: usize, c1: usize) -> Vec<(usize, usize)> {
        (r0..=r1).flat_map(|r| (c0..=c1).map(move |c| (r, c))).collect()
    }

    #[test]
    fn decfra_and_decera_rectangles() {
        // --- Default Pch is a space; the fill uses the current SGR; the cursor does not move.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[44;1m\x1b[5;7H");
        feed(&mut t, "\x1b[;2;3;4;6$x");
        assert_eq!(changed(&t, 'x'), rect(1, 3, 2, 5), "rows 2..=4, columns 3..=6 (1-based)");
        let c = t.grid[1].cells[2];
        assert_eq!((c.ch, c.bg, c.fg), (' ', Color::idx(4), Color::DEFAULT));
        assert!(c.attrs & BOLD != 0 && c.attrs & (WIDE | WIDE_CONT | WRAP_PAD) == 0);
        assert_eq!((t.cur_row, t.cur_col), (4, 6), "DECFRA does not move the cursor");
        assert!(t.grid[1].dirty);
        // --- Explicit Pch.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[32;2;3;4;6$x");
        assert_eq!(changed(&t, 'x'), rect(1, 3, 2, 5));
        assert_eq!(t.grid[2].cells[3].ch, ' ');
        feed(&mut t, "\x1b[42;1;1;1;1$x\x1b[65;24;20;24;20$x\x1b[126;1;20;1;20$x\x1b[160;24;1;24;1$x\x1b[255;24;2;24;2$x");
        assert_eq!(t.grid[0].cells[0].ch, '*');
        assert_eq!(t.grid[23].cells[19].ch, 'A');
        assert_eq!(t.grid[0].cells[19].ch, '~');
        assert_eq!(t.grid[23].cells[0].ch, '\u{a0}');
        assert_eq!(t.grid[23].cells[1].ch, 'ÿ');
        // --- Invalid Pch rejects the whole sequence.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        for bad in [1, 31, 127, 128, 159, 256, 1000] {
            feed(&mut t, &format!("\x1b[{bad};1;1;3;3$x"));
            assert!(changed(&t, 'x').is_empty(), "Pch {bad} must be rejected");
        }
        // --- ACS-mapped Pch.
        feed(&mut t, "\x1b(0\x1b[113;1;1;1;5$x");
        assert_eq!(line(&t, 0).chars().take(10).collect::<String>(), "─────xxxxx", "q maps to the horizontal line");
        feed(&mut t, "\x1b(B\x1b[113;2;1;2;3$x");
        assert_eq!(line(&t, 1).chars().take(4).collect::<String>(), "qqqx");
        // --- Defaults: no parameters at all = the whole screen.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[42$x");
        assert!(t.grid.iter().all(|r| r.cells.iter().all(|c| c.ch == '*')));
        // --- Clamp pb / pr; ignore off-screen starts and inverted rectangles.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[42;23;15;99;99$x");
        assert_eq!(changed(&t, 'x'), rect(22, 23, 14, 19));
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        for bad in ["\x1b[32;30;1;40;10$x", "\x1b[32;1;30;24;40$x", "\x1b[32;25;1;30;5$x", "\x1b[32;1;21;5;30$x",
                    "\x1b[32;5;1;3;10$x", "\x1b[32;1;8;3;3$x"] {
            feed(&mut t, bad);
            assert!(changed(&t, 'x').is_empty(), "{bad:?} must be ignored (no fill of the last row/col)");
        }
        // --- Origin mode: coordinates relative to the margin corner, bounded by it.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[3;8r\x1b[?6h\x1b[42;1;1;2;3$x");
        assert_eq!(changed(&t, 'x'), rect(2, 3, 0, 2));
        feed(&mut t, "\x1b[43;1;1;99;99$x");
        assert_eq!(changed(&t, 'x'), rect(2, 7, 0, 19), "clamped to the scroll region's rows");
        feed(&mut t, "\x1b[44;7;1;9;9$x");
        assert_eq!(t.grid[7].cells[0].ch, '+', "a start below the region is ignored (the last row is not filled)");
        assert_eq!(t.grid[8].cells[0].ch, 'x');
        feed(&mut t, "\x1b[?69h\x1b[5;15s\x1b[45;1;1;2;3$x");
        assert_eq!(t.grid[2].cells[4].ch, '-');
        assert_eq!(t.grid[3].cells[6].ch, '-');
        assert_eq!(t.grid[2].cells[3].ch, '+', "left margin untouched (previous fill)");
        assert_eq!(t.grid[2].cells[7].ch, '+', "beyond the rectangle untouched");
        feed(&mut t, "\x1b[46;1;1;99;99$x");
        assert_eq!(t.grid[7].cells[14].ch, '.');
        assert_eq!(t.grid[7].cells[15].ch, '+', "right edge clamps at the right margin");
        assert_eq!(t.grid[7].cells[3].ch, '+', "left edge starts at the left margin");

        // --- DECERA erases with the current background only.
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[1;31;44m\x1b[2;3;4;6$z");
        assert_eq!(changed(&t, 'x'), rect(1, 3, 2, 5));
        assert_eq!(t.grid[2].cells[3], Cell { bg: Color::idx(4), ..Cell::BLANK });
        feed(&mut t, "\x1b[0m");
        let before = changed(&t, 'x');
        for bad in ["\x1b[30;1;40;10$z", "\x1b[1;30;5;40$z", "\x1b[5;1;3;10$z", "\x1b[1;8;3;3$z"] {
            feed(&mut t, bad);
            assert_eq!(changed(&t, 'x'), before, "{bad:?} must be ignored");
        }
        feed(&mut t, "\x1b[23;15;99;99$z");
        let mut want = before.clone();
        want.extend(rect(22, 23, 14, 19));
        want.sort();
        assert_eq!(changed(&t, 'x'), want);
        let mut t = Term::new(20, 24, 100);
        full(&mut t, 'x');
        feed(&mut t, "\x1b[3;8r\x1b[?6h\x1b[?69h\x1b[5;15s\x1b[$z");
        assert_eq!(changed(&t, 'x'), rect(2, 7, 4, 14), "DECERA with no parameters erases the whole origin rectangle");

        // --- Wide chars cut at the rectangle edges: partners at pl-1 / pr+1 are blanked.
        for (seq, name) in [("\x1b[42;1;4;1;7$x", "DECFRA"), ("\x1b[1;4;1;7$z", "DECERA")] {
            let mut t = Term::new(20, 3, 100);
            feed(&mut t, "\x1b[1;3H日\x1b[1;7H日"); // WIDE at columns 2 and 6
            assert_eq!((t.grid[0].cells[2].attrs & WIDE, t.grid[0].cells[7].attrs & WIDE_CONT), (WIDE, WIDE_CONT));
            feed(&mut t, seq);
            assert_wide_pairing(&t, name);
            let r = &t.grid[0].cells;
            assert!(r[2].ch == ' ' && r[2].attrs & WIDE == 0, "{name}: WIDE at pl-1 blanked");
            assert!(r[7].ch == ' ' && r[7].attrs & WIDE_CONT == 0, "{name}: WIDE_CONT at pr+1 blanked");
            let want = if name == "DECFRA" { '*' } else { ' ' };
            assert!((3..=6).all(|c| r[c].ch == want && r[c].attrs & (WIDE | WIDE_CONT) == 0), "{name}: filled cells");
        }
    }

    // ---------------------------------------------------------------- §3.2.6 DECSTR / RIS / DECNKM / DECSET 12 / 1007

    #[test]
    fn decstr_and_ris_preserve_invariants() {
        let mut t = Term::new(20, 10, 100);
        for i in 0..14 { feed(&mut t, &format!("line{i}\r\n")); }
        feed(&mut t, "\x1b]2;hello\x07");
        t.title_dirty = false;
        t.cell_px = (9, 19);
        t.progress = ProgressState::Normal(5);
        t.progress_dirty = false;
        feed(&mut t, "\x1b[?25l\x1b[?6h\x1b[?7l\x1b[4h\x1b[?1h\x1b=\x1b[?69h\x1b[3;8r\x1b[5;10s");
        feed(&mut t, "\x1b[1;4;31;44m\x1b(0\x1b)0\x0e\x1b[>4;2m\x1b[>1u\x1b[3 q\x1b[2;2H\x1b7");
        assert!(!t.cursor_visible && t.origin && !t.autowrap && t.insert_mode && t.app_cursor && t.app_keypad);
        assert!(t.left_right_margins && t.modify_other_keys == 2 && t.kitty_flags() == 1 && t.cursor_override.is_some());
        let (grid, sb, total) = (chars(&t), t.scrollback.len(), t.scrolled_total);
        feed(&mut t, "\x1b[!p");
        assert!(t.cursor_visible && !t.origin && t.autowrap && !t.insert_mode && !t.app_cursor && !t.app_keypad);
        assert!(!t.left_right_margins);
        assert_eq!((t.top, t.bot, t.left, t.right), (0, 9, 0, 19));
        assert_eq!((t.attrs, t.fg, t.bg), (0, Color::DEFAULT, Color::DEFAULT));
        assert!(!t.g0_acs && !t.g1_acs && !t.gl_is_g1 && !t.wrap_pending);
        assert_eq!(t.modify_other_keys, 0);
        assert!(t.kitty_stack.is_empty() && t.kitty_flags() == 0);
        assert_eq!(t.cursor_override, None);
        // Nothing the user can see or the view owns is thrown away.
        assert_eq!(chars(&t), grid, "DECSTR does not erase the screen");
        assert_eq!((t.scrollback.len(), t.scrolled_total), (sb, total));
        assert_eq!(t.title.as_deref(), Some("hello"));
        assert_eq!(t.cell_px, (9, 19));
        assert_eq!(t.progress, ProgressState::Normal(5));
        assert!(!t.progress_dirty && !t.title_dirty);
        // The saved cursor was reset too: DECRC goes home with plain attributes.
        feed(&mut t, "\x1b8");
        assert_eq!((t.cur_row, t.cur_col, t.attrs, t.g0_acs, t.origin), (0, 0, 0, false, false));
        assert!(t.autowrap);

        // --- RIS keeps reply and cell_px; releases progress and title through the dirty flags.
        let mut t = Term::new(20, 10, 100);
        feed(&mut t, "\x1b]2;hello\x07");
        t.title_dirty = false;
        t.cell_px = (9, 19);
        t.progress = ProgressState::Indeterminate;
        t.progress_dirty = false;
        feed(&mut t, "\x1b[5n"); // queues "\x1b[0n"
        feed(&mut t, "abc\x1b[?1049h\x1b[?1h\x1b[1m\x1bc");
        assert_eq!(String::from_utf8_lossy(&t.reply), "\x1b[0n", "RIS keeps the pending reply");
        assert_eq!(t.cell_px, (9, 19));
        assert_eq!(t.progress, ProgressState::None);
        assert!(t.progress_dirty, "the view must release keep-awake and clear the tab dot");
        assert_eq!(t.title, None);
        assert!(t.title_dirty, "the view must reset the window title");
        assert!(!t.on_alt && !t.app_cursor && t.attrs == 0 && line(&t, 0).is_empty());
        // Nothing to release: no dirty flags.
        let mut t = Term::new(20, 10, 100);
        t.cell_px = (7, 14);
        feed(&mut t, "abc\x1bc");
        assert!(!t.progress_dirty && !t.title_dirty);
        assert_eq!(t.cell_px, (7, 14));
        // A title that was already reported (title_dirty false) still needs the reset.
        let mut t = Term::new(20, 10, 100);
        feed(&mut t, "\x1b]0;x\x07");
        t.title_dirty = false;
        feed(&mut t, "\x1bc");
        assert!(t.title_dirty && t.title.is_none());
    }

    #[test]
    fn decnkm_decset12_and_decset1007_toggles() {
        let mut t = Term::new(20, 5, 100);
        assert!(!t.app_keypad);
        feed(&mut t, "\x1b=");
        assert!(t.app_keypad);
        feed(&mut t, "\x1b>");
        assert!(!t.app_keypad);
        assert!(t.alt_scroll, "alternate scroll defaults to on");
        feed(&mut t, "\x1b[?1007l");
        assert!(!t.alt_scroll);
        feed(&mut t, "\x1b[?1007h");
        assert!(t.alt_scroll);
        // DECSET 12 only edits the blink bit of an existing override.
        assert_eq!(t.cursor_override, None);
        feed(&mut t, "\x1b[?12l");
        assert_eq!(t.cursor_override, None, "tmux's cnorm must not clobber a configured cursor_blink");
        feed(&mut t, "\x1b[?12h");
        assert_eq!(t.cursor_override, None);
        feed(&mut t, "\x1b[5 q");
        assert_eq!(t.cursor_override, Some((CursorShape::Bar, true)));
        feed(&mut t, "\x1b[?12l");
        assert_eq!(t.cursor_override, Some((CursorShape::Bar, false)));
        feed(&mut t, "\x1b[?12h");
        assert_eq!(t.cursor_override, Some((CursorShape::Bar, true)));
        feed(&mut t, "\x1b[4 q\x1b[?12h");
        assert_eq!(t.cursor_override, Some((CursorShape::Underline, true)));
    }

    // ---------------------------------------------------------------- §3.1.5 XTGETTCAP / DECRQSS

    fn xtgettcap(t: &mut Term, payload: &str) -> String { ask(t, &format!("\x1bP+q{payload}\x1b\\")) }
    fn decrqss(t: &mut Term, pt: &str) -> String { ask(t, &format!("\x1bP$q{pt}\x1b\\")) }

    #[test]
    fn xtgettcap_replies_exact_bytes() {
        let mut t = Term::new(20, 5, 100);
        // Literal wire bytes from the spec.
        assert_eq!(xtgettcap(&mut t, "5463"), "\x1bP1+r5463\x1b\\", "Tc is a boolean: no '='");
        assert_eq!(xtgettcap(&mut t, "524742"), "\x1bP1+r524742=382f382f38\x1b\\");
        assert_eq!(xtgettcap(&mut t, &hex("Se")), "\x1bP1+r5365=1b5b302071\x1b\\");
        // The whole capability table.
        let term_name = crate::config::get().term.clone();
        assert!(!term_name.is_empty());
        let table: Vec<(&str, String)> = vec![
            ("TN", term_name), ("RGB", "8/8/8".into()), ("colors", "256".into()),
            ("Ms", "\x1b]52;%p1%s;%p2%s\x07".into()), ("Smulx", "\x1b[4:%p1%dm".into()),
            ("Sync", "\x1b[?2026%?%p1%{1}%-%tl%eh%;".into()), ("Ss", "\x1b[%p1%d q".into()),
            ("Se", "\x1b[0 q".into()), ("Cs", "\x1b]12;%p1%s\x07".into()), ("Cr", "\x1b]112\x07".into()),
            ("smxx", "\x1b[9m".into()), ("rmxx", "\x1b[29m".into()), ("sitm", "\x1b[3m".into()), ("ritm", "\x1b[23m".into()),
            ("Eneks", "\x1b[>4;2m".into()), ("Dseks", "\x1b[>4m".into()), ("Enmg", "\x1b[?69h".into()),
            ("Dsmg", "\x1b[?69l".into()), ("Clmg", "\x1b[s".into()), ("Swd", "\x1b]7;".into()),
            ("Spb", "\x1b]9;4;%p1%d;%p2%d\x1b\\".into()), ("Enfcs", "\x1b[?1004h".into()), ("Dsfcs", "\x1b[?1004l".into()),
            ("Enbp", "\x1b[?2004h".into()), ("Dsbp", "\x1b[?2004l".into()),
        ];
        for (name, val) in &table {
            assert_eq!(xtgettcap(&mut t, &hex(name)), format!("\x1bP1+r{}={}\x1b\\", hex(name), hex(val)), "capability {name}");
        }
        assert_eq!(xtgettcap(&mut t, &hex("Tc")), format!("\x1bP1+r{}\x1b\\", hex("Tc")));
        // Original hex casing is echoed; values stay lowercase.
        assert_eq!(xtgettcap(&mut t, "536D756C78"), format!("\x1bP1+r536D756C78={}\x1b\\", hex("\x1b[4:%p1%dm")));
        assert_eq!(xtgettcap(&mut t, "636F6C6F7273"), "\x1bP1+r636F6C6F7273=323536\x1b\\");
        // Unknown capabilities (and case-sensitivity).
        for name in ["Setulc", "Hls", "Smol", "tc", "rgb", "Tcc", "Ss2"] {
            assert_eq!(xtgettcap(&mut t, &hex(name)), format!("\x1bP0+r{}\x1b\\", hex(name)), "{name}");
        }
        assert_eq!(xtgettcap(&mut t, "ff"), "\x1bP0+rff\x1b\\", "not UTF-8: still just unknown");
        // Several items: one DCS each, in query order, original casing kept.
        assert_eq!(xtgettcap(&mut t, "5463;524742;536574756C63;5365"),
            "\x1bP1+r5463\x1b\\\x1bP1+r524742=382f382f38\x1b\\\x1bP0+r536574756C63\x1b\\\x1bP1+r5365=1b5b302071\x1b\\");
        // Odd length, non-hex, empty: refused with the original text; the next items still answer.
        assert_eq!(xtgettcap(&mut t, "546"), "\x1bP0+r546\x1b\\");
        assert_eq!(xtgettcap(&mut t, "54zz"), "\x1bP0+r54zz\x1b\\");
        assert_eq!(xtgettcap(&mut t, "5g"), "\x1bP0+r5g\x1b\\");
        assert_eq!(xtgettcap(&mut t, ""), "\x1bP0+r\x1b\\");
        assert_eq!(xtgettcap(&mut t, "5463;;524742"), "\x1bP1+r5463\x1b\\\x1bP0+r\x1b\\\x1bP1+r524742=382f382f38\x1b\\");
        assert_eq!(xtgettcap(&mut t, "546;5463;54zz;524742"),
            "\x1bP0+r546\x1b\\\x1bP1+r5463\x1b\\\x1bP0+r54zz\x1b\\\x1bP1+r524742=382f382f38\x1b\\");
        // Payload limit: exactly 4096 bytes are answered, one more drops the whole query silently.
        let ok = "41".repeat(2048);
        assert_eq!(xtgettcap(&mut t, &ok), format!("\x1bP0+r{ok}\x1b\\"));
        assert_eq!(xtgettcap(&mut t, &format!("{ok}4")), "", "4097 bytes: nothing at all");
        assert_eq!(xtgettcap(&mut t, &"41".repeat(5000)), "");
        // ... and the parser is clean afterwards.
        feed(&mut t, "\x1b[Hok");
        assert_eq!(line(&t, 0), "ok");
        assert_eq!(xtgettcap(&mut t, "5463"), "\x1bP1+r5463\x1b\\");
        // DCS that is not a plain `+q` query is ignored.
        assert_eq!(ask(&mut t, "\x1bP1+q5463\x1b\\"), "", "a parameter makes it a different DCS");
        assert_eq!(ask(&mut t, "\x1bPq#0;2;0;0;0#0~~\x1b\\"), "", "sixel is ignored");
        assert_eq!(ask(&mut t, "\x1bP+p5463=6162\x1b\\"), "");
        feed(&mut t, "\x1b[2;1Hstill fine");
        assert_eq!(line(&t, 1), "still fine");
    }

    #[test]
    fn decrqss_exact_formats() {
        let cfg = crate::config::get();
        let mut t = Term::new(20, 10, 100);
        // --- DECSCUSR: always 1..=6, never 0.
        for ps in 1..=6 {
            feed(&mut t, &format!("\x1b[{ps} q"));
            assert_eq!(decrqss(&mut t, " q"), format!("\x1bP1$r{ps} q\x1b\\"));
        }
        feed(&mut t, "\x1b[0 q");
        assert_eq!(t.cursor_override, None);
        let want = match (cfg.cursor_style, cfg.cursor_blink) {
            (CursorShape::Block, true) => 1, (CursorShape::Block, false) => 2,
            (CursorShape::Underline, true) => 3, (CursorShape::Underline, false) => 4,
            (CursorShape::Bar, true) => 5, (CursorShape::Bar, false) => 6,
        };
        assert_eq!(decrqss(&mut t, " q"), format!("\x1bP1$r{want} q\x1b\\"), "the configured look, not 0");
        // --- DECSTBM.
        assert_eq!(decrqss(&mut t, "r"), "\x1bP1$r1;10r\x1b\\");
        feed(&mut t, "\x1b[3;8r");
        assert_eq!(decrqss(&mut t, "r"), "\x1bP1$r3;8r\x1b\\");
        // --- DECSLRM only while mode 69 is on.
        assert_eq!(decrqss(&mut t, "s"), "\x1bP0$r\x1b\\");
        feed(&mut t, "\x1b[?69h");
        assert_eq!(decrqss(&mut t, "s"), "\x1bP1$r1;20s\x1b\\");
        feed(&mut t, "\x1b[5;10s");
        assert_eq!(decrqss(&mut t, "s"), "\x1bP1$r5;10s\x1b\\");
        feed(&mut t, "\x1b[?69l");
        assert_eq!(decrqss(&mut t, "s"), "\x1bP0$r\x1b\\");
        // --- SGR: canonical semicolon order, defaults omitted.
        let sgr = |t: &mut Term, set: &str| { feed(t, "\x1b[0m"); feed(t, set); decrqss(t, "m") };
        assert_eq!(sgr(&mut t, ""), "\x1bP1$r0m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[1;4:3;38;5;196m"), "\x1bP1$r0;1;4:3;38;5;196m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[1;2;3;4;5;7;8;9;31;42m"), "\x1bP1$r0;1;2;3;4;5;7;8;9;31;42m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[9;7;5;3;1m"), "\x1bP1$r0;1;3;5;7;9m\x1b\\", "attribute order is fixed");
        assert_eq!(sgr(&mut t, "\x1b[4m"), "\x1bP1$r0;4m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[4:2m"), "\x1bP1$r0;4:2m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[21m"), "\x1bP1$r0;4:2m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[4:4m"), "\x1bP1$r0;4:4m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[4:5m"), "\x1bP1$r0;4:5m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[31m"), "\x1bP1$r0;31m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[37;40m"), "\x1bP1$r0;37;40m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[90;100m"), "\x1bP1$r0;90;100m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[97;107m"), "\x1bP1$r0;97;107m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[38;5;3;48;5;12m"), "\x1bP1$r0;33;104m\x1b\\", "palette 0..8 / 8..16 use the short forms");
        assert_eq!(sgr(&mut t, "\x1b[38;5;16;48;5;255m"), "\x1bP1$r0;38;5;16;48;5;255m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[38;2;1;2;3;48;2;4;5;6m"), "\x1bP1$r0;38;2;1;2;3;48;2;4;5;6m\x1b\\");
        assert_eq!(sgr(&mut t, "\x1b[9;48;5;17;38;2;9;8;7m"), "\x1bP1$r0;9;38;2;9;8;7;48;5;17m\x1b\\", "fg before bg, after attributes");
        assert_eq!(sgr(&mut t, "\x1b[1;31m\x1b[39;22m"), "\x1bP1$r0m\x1b\\");
        // --- Anything else.
        for pt in ["", "z", "\"p", "\"q", "$|", "t", "*x", "mm", "rr"] {
            assert_eq!(decrqss(&mut t, pt), "\x1bP0$r\x1b\\", "{pt:?}");
        }
        // Oversized and malformed requests never panic and leave the parser usable.
        assert_eq!(ask(&mut t, &format!("\x1bP$q{}\x1b\\", "m".repeat(5000))), "");
        feed(&mut t, "\x1b[Hok");
        assert_eq!(line(&t, 0), "ok");
    }

    // ---------------------------------------------------------------- §3.1.3/4 DA, theme, DECRQM

    #[test]
    fn da1_da3_theme_and_decrqm() {
        let mut t = Term::new(20, 5, 100);
        // --- Device attributes.
        assert_eq!(ask(&mut t, "\x1b[c"), "\x1b[?62;21;22;28c");
        assert_eq!(ask(&mut t, "\x1b[0c"), "\x1b[?62;21;22;28c");
        let da1 = ask(&mut t, "\x1b[c");
        for need in ["21", "22", "28"] { assert!(da1.contains(need), "{da1:?}"); }
        assert!(!da1.contains(";4;") && !da1.contains(";4c"), "no sixel: {da1:?}");
        assert_eq!(ask(&mut t, "\x1b[=c"), "\x1bP!|00000000\x1b\\");
        assert_eq!(ask(&mut t, "\x1b[=0c"), "\x1bP!|00000000\x1b\\");
        assert_eq!(ask(&mut t, "\x1b[>c"), "\x1b[>1;10;0c");
        assert_eq!(ask(&mut t, "\x1b[>0c"), "\x1b[>1;10;0c");
        let xv = ask(&mut t, "\x1b[>0q");
        assert!(xv.starts_with("\x1bP>|mTerm ") && xv.ends_with("\x1b\\"), "{xv:?}");

        // --- CSI ? 996 n follows the OSC 11 background's luminance.
        for (bg, code) in [("#000000", 1), ("#ffffff", 2), ("#7f7f7f", 1), ("#808080", 2), ("#ff0000", 1),
                           ("#00ff00", 2), ("#0000ff", 1), ("rgb:ff/ff/ff", 2), ("rgb:00/00/00", 1)] {
            feed(&mut t, &format!("\x1b]11;{bg}\x07"));
            assert_eq!(ask(&mut t, "\x1b[?996n"), format!("\x1b[?997;{code}n"), "background {bg}");
        }
        // OSC 111 returns to the configured background.
        let cfg_bg = crate::config::get().background;
        let (r, g, b) = (cfg_bg >> 16 & 255, cfg_bg >> 8 & 255, cfg_bg & 255);
        let cfg_code = if (299 * r + 587 * g + 114 * b) / 1000 < 128 { 1 } else { 2 };
        feed(&mut t, "\x1b]11;#123456\x07\x1b]111\x07");
        assert_eq!(ask(&mut t, "\x1b[?996n"), format!("\x1b[?997;{cfg_code}n"));
        // The query must not leak into SGR or anything else.
        assert_eq!((t.attrs, t.fg, t.bg), (0, Color::DEFAULT, Color::DEFAULT));

        // --- DECSET 2031 pushes a report whenever the polarity flips.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b]11;#000000\x07");
        assert_eq!(ask(&mut t, "\x1b[?2031$p"), "\x1b[?2031;2$y");
        assert_eq!(ask(&mut t, "\x1b[?2031h"), "", "enabling reports nothing by itself");
        assert!(t.theme_events);
        assert_eq!(ask(&mut t, "\x1b[?2031$p"), "\x1b[?2031;1$y");
        assert_eq!(ask(&mut t, "\x1b]11;#ffffff\x07"), "\x1b[?997;2n");
        assert_eq!(ask(&mut t, "\x1b]11;#eeeeee\x07"), "", "still light: no push");
        assert_eq!(ask(&mut t, "\x1b]11;#101010\x07"), "\x1b[?997;1n");
        assert_eq!(ask(&mut t, "\x1b]11;#202020\x07"), "", "still dark: no push");
        assert_eq!(ask(&mut t, "\x1b]10;#ffffff\x07"), "", "foreground changes never report");
        let flipped = if cfg_code == 1 { 2 } else { 1 };
        assert_eq!(ask(&mut t, "\x1b]11;#ffffff\x07"), "\x1b[?997;2n");
        let back = ask(&mut t, "\x1b]111\x07");
        assert_eq!(back, if cfg_code == 2 { String::new() } else { "\x1b[?997;1n".to_string() }, "OSC 111 reports iff the configured polarity differs (cfg {cfg_code}, flipped {flipped})");
        feed(&mut t, "\x1b[?2031l\x1b]11;#000000\x07");
        assert_eq!(ask(&mut t, "\x1b]11;#ffffff\x07"), "", "events off: nothing pushed");

        // --- DECRQM.
        let mut t = Term::new(20, 5, 100);
        let blink = crate::config::get().cursor_blink;
        let v = |on: bool| if on { 1 } else { 2 };
        assert_eq!(ask(&mut t, "\x1b[?12$p"), format!("\x1b[?12;{}$y", v(blink)));
        feed(&mut t, "\x1b[5 q");
        assert_eq!(ask(&mut t, "\x1b[?12$p"), "\x1b[?12;1$y");
        feed(&mut t, "\x1b[6 q");
        assert_eq!(ask(&mut t, "\x1b[?12$p"), "\x1b[?12;2$y");
        assert_eq!(ask(&mut t, "\x1b[?69$p"), "\x1b[?69;2$y");
        feed(&mut t, "\x1b[?69h");
        assert_eq!(ask(&mut t, "\x1b[?69$p"), "\x1b[?69;1$y");
        assert_eq!(ask(&mut t, "\x1b[?1007$p"), "\x1b[?1007;1$y");
        feed(&mut t, "\x1b[?1007l");
        assert_eq!(ask(&mut t, "\x1b[?1007$p"), "\x1b[?1007;2$y");
        assert_eq!(ask(&mut t, "\x1b[?2031$p"), "\x1b[?2031;2$y");
        assert_eq!(ask(&mut t, "\x1b[?2027$p"), "\x1b[?2027;0$y");
        feed(&mut t, "\x1b[?2027h");
        assert_eq!(ask(&mut t, "\x1b[?2027$p"), "\x1b[?2027;0$y", "2027 is never advertised, even after DECSET");
        // Existing answers are unchanged.
        assert_eq!(ask(&mut t, "\x1b[?2004$p\x1b[?25$p\x1b[?1049$p\x1b[?9999$p"),
            "\x1b[?2004;2$y\x1b[?25;1$y\x1b[?1049;2$y\x1b[?9999;0$y");
        // ANSI mode 4 is covered by `insert_mode_irm`; unknown ANSI modes answer 0.
        assert_eq!(ask(&mut t, "\x1b[2$p"), "\x1b[2;0$y");
    }

    // ---------------------------------------------------------------- §3.1.2 window ops, title stack

    #[test]
    fn window_size_queries_and_title_stack() {
        let mut t = Term::new(30, 10, 100);
        assert_eq!(t.cell_px, (8, 16), "default cell size");
        assert_eq!(ask(&mut t, "\x1b[14t"), "\x1b[4;160;240t");
        t.cell_px = (9, 19);
        assert_eq!(ask(&mut t, "\x1b[14t"), "\x1b[4;190;270t", "height then width of the text area");
        assert_eq!(ask(&mut t, "\x1b[16t"), "\x1b[6;19;9t", "cell height then width");
        assert_eq!(ask(&mut t, "\x1b[18t"), "\x1b[8;10;30t", "rows then columns");
        assert_eq!(ask(&mut t, "\x1b[14t\x1b[16t\x1b[18t"), "\x1b[4;190;270t\x1b[6;19;9t\x1b[8;10;30t");
        t.resize(40, 12);
        assert_eq!(ask(&mut t, "\x1b[14t"), "\x1b[4;228;360t");
        assert_eq!(ask(&mut t, "\x1b[19t\x1b[20t\x1b[21t"), "", "other window ops stay silent");
        assert_eq!(ask(&mut t, "\x1b[8;24;80t"), "", "resize requests are not honored");

        // --- Title stack: push/pop with the 3-parameter forms tmux sends.
        let mut t = Term::new(30, 10, 100);
        feed(&mut t, "\x1b]2;one\x07\x1b[22;0;0t\x1b]2;two\x07");
        t.title_dirty = false;
        feed(&mut t, "\x1b[23;0;0t");
        assert_eq!(t.title.as_deref(), Some("one"));
        assert!(t.title_dirty);
        // Pop on an empty stack changes nothing and does not mark the title dirty.
        t.title_dirty = false;
        feed(&mut t, "\x1b[23;0;0t\x1b[23t");
        assert_eq!(t.title.as_deref(), Some("one"));
        assert!(!t.title_dirty);
        // Ps2 absent / 0 / 2 act; Ps2 == 1 (icon only) is ignored; Ps3 is ignored.
        feed(&mut t, "\x1b[22t\x1b]2;a\x07\x1b[23t");
        assert_eq!(t.title.as_deref(), Some("one"));
        feed(&mut t, "\x1b[22;2t\x1b]2;b\x07\x1b[23;2t");
        assert_eq!(t.title.as_deref(), Some("one"));
        feed(&mut t, "\x1b[22;0t\x1b]2;c\x07\x1b[23;0t");
        assert_eq!(t.title.as_deref(), Some("one"));
        feed(&mut t, "\x1b[22;2;7t\x1b]2;d\x07\x1b[23;2;9t");
        assert_eq!(t.title.as_deref(), Some("one"));
        feed(&mut t, "\x1b[22;1t\x1b]2;e\x07\x1b[23t");
        assert_eq!(t.title.as_deref(), Some("e"), "22;1 pushed nothing, so 23 has nothing to pop");
        feed(&mut t, "\x1b[22t\x1b]2;f\x07\x1b[23;1t");
        assert_eq!(t.title.as_deref(), Some("f"), "23;1 does not pop");
        feed(&mut t, "\x1b[23t");
        assert_eq!(t.title.as_deref(), Some("e"));
        // Restoring a title that was None.
        let mut t = Term::new(30, 10, 100);
        assert_eq!(t.title, None);
        feed(&mut t, "\x1b[22;0;0t\x1b]0;x\x07");
        t.title_dirty = false;
        feed(&mut t, "\x1b[23;0;0t");
        assert_eq!(t.title, None, "popping a saved None clears the title");
        assert!(t.title_dirty, "so the view resets the window title");
        // Depth is capped at 16: the oldest entry is dropped.
        let mut t = Term::new(30, 10, 100);
        for i in 0..17 { feed(&mut t, &format!("\x1b]2;t{i}\x07\x1b[22;0;0t")); }
        feed(&mut t, "\x1b]2;final\x07");
        for i in (1..=16).rev() {
            feed(&mut t, "\x1b[23;0;0t");
            assert_eq!(t.title.as_deref(), Some(format!("t{i}").as_str()));
        }
        t.title_dirty = false;
        feed(&mut t, "\x1b[23;0;0t");
        assert_eq!(t.title.as_deref(), Some("t1"), "t0 was dropped; the 17th pop finds the stack empty");
        assert!(!t.title_dirty);
    }

    // ---------------------------------------------------------------- §3.2.7 alt-screen lifecycle

    const MARK_A: &str = "\x1b]133;A\x07";
    const MARK_B: &str = "\x1b]133;B\x07";

    #[test]
    fn alt_screen_resize_deferred_reflow_and_osc133() {
        // --- Resizing on the alt screen: no orphan wide chars, main screen intact.
        let mut t = Term::new(20, 6, 100);
        for i in 0..8 { feed(&mut t, &format!("main-line-{i}\r\n")); }
        feed(&mut t, "prompt$ ");
        let before_text = all_text(&t);
        let sb = (t.scrollback.len(), t.scrolled_total);
        feed(&mut t, "\x1b[?1049h");
        assert!(t.on_alt);
        assert_eq!(t.main_dims, Some((20, 6)));
        feed(&mut t, &"日".repeat(10));
        feed(&mut t, "\x1b[2;1H日本語日本語日本語日本語日本語");
        for (c, r) in [(11, 4), (7, 9), (20, 6), (3, 2), (25, 3)] {
            t.resize(c, r);
            assert_eq!((t.cols, t.rows), (c, r));
            assert_wide_pairing(&t, &format!("alt screen resized to {c}x{r}"));
            assert!(t.grid.iter().all(|row| row.cells.last().is_some_and(|x| x.attrs & WIDE == 0)), "no WIDE in the last column");
            assert_cursor_in_bounds(&t, "alt resize");
            assert_eq!((t.top, t.bot, t.left, t.right), (0, r - 1, 0, c - 1));
            assert_eq!(t.main_dims, Some((20, 6)), "main_dims stays at the entry size");
            assert_eq!(t.alt_grid.len(), 6, "the main grid is not truncated");
            assert!(t.alt_grid.iter().all(|row| row.cells.len() == 20));
            assert_eq!((t.scrollback.len(), t.scrolled_total), sb, "scrollback untouched while on the alt screen");
            assert_eq!(t.tabs.len(), c);
        }
        t.resize(7, 9);
        feed(&mut t, "\x1b[?1049l");
        assert!(!t.on_alt);
        assert_eq!(t.main_dims, None);
        assert_eq!((t.cols, t.rows), (7, 9));
        assert_eq!(all_text(&t).trim_end(), before_text.trim_end(), "main content reflowed, nothing lost");
        assert_wide_pairing(&t, "after leaving the alt screen");
        assert_cursor_in_bounds(&t, "after leaving the alt screen");
        assert_eq!((t.top, t.bot, t.left, t.right), (0, 8, 0, 6));
        assert_eq!(t.tabs.len(), 7);
        assert!(!t.wrap_pending);
        assert!(t.grid.iter().all(|r| r.dirty), "everything is redrawn");

        // --- OSC 133 is ignored on the alt screen; the main prompt state survives entering it.
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, &format!("{MARK_A}$ {MARK_B}"));
        assert!(t.at_prompt && t.integrated);
        let (ps, prompts) = (t.prompt_start, t.prompts.clone());
        feed(&mut t, "\x1b[?1049h");
        assert!(t.at_prompt, "entering the alt screen keeps the saved prompt block alive for the later reflow");
        feed(&mut t, &format!("\x1b[3;1H{MARK_A}\x1b]133;C\x07\x1b]133;D;0\x07{MARK_B}"));
        assert!(t.at_prompt);
        assert_eq!(t.prompt_start, ps);
        assert_eq!(t.prompts, prompts);
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, &format!("\x1b[?1049h{MARK_A}{MARK_B}"));
        assert!(!t.integrated && !t.at_prompt && t.prompts.is_empty(), "marks seen only on the alt screen mean nothing");

        // --- Leaving: margins, progress, and exactly one Kitty swap.
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, "text\x1b[>1u\x1b[>1u\x1b[?1049h\x1b[?69h\x1b[3;8s");
        assert!(t.left_right_margins);
        t.progress = ProgressState::Normal(40);
        t.progress_dirty = false;
        t.resize(25, 8);
        feed(&mut t, "\x1b[?1049l");
        assert!(!t.left_right_margins, "a SIGKILLed tmux must not leave margins behind");
        assert_eq!((t.left, t.right), (0, 24));
        assert_eq!(t.progress, ProgressState::None, "a crashed alt-screen app must not leak keep-awake");
        assert!(t.progress_dirty);
        assert_eq!(ask(&mut t, "\x1b[?u"), "\x1b[?1u");
        feed(&mut t, "\x1b[<u");
        assert_eq!(ask(&mut t, "\x1b[?u"), "\x1b[?1u", "the main stack kept both entries (swapped once, not cleared)");
        feed(&mut t, "\x1b[<u");
        assert_eq!(ask(&mut t, "\x1b[?u"), "\x1b[?0u");
        // Nothing to release: no dirty flag.
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, "\x1b[?1049h\x1b[?1049l");
        assert!(!t.progress_dirty);
        // A 1049 round trip at the same size restores the cursor and the grid exactly.
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, "one\r\ntwo\x1b[2;2H");
        let (cells, cur) = (chars(&t), (t.cur_row, t.cur_col));
        feed(&mut t, "\x1b[?1049h\x1b[2J\x1b[3;3Halt\x1b[?1049l");
        assert_eq!((chars(&t), (t.cur_row, t.cur_col)), (cells, cur));
    }

    /// Alt screen + resize + exit must equal resizing the main screen directly (spec §3.2.7 "deferred reflow").
    #[test]
    fn alt_screen_exit_reflow_equals_direct_resize() {
        let prompt = "0123456789abcdefghij> "; // wraps at 20 columns
        let build = || {
            let mut t = Term::new(20, 8, 100);
            feed(&mut t, &format!("one two three four five\r\nsix seven 日本語 ก็\r\n{MARK_A}{prompt}{MARK_B}"));
            t
        };
        assert!(build().at_prompt);
        for (c, r) in [(10, 8), (40, 8), (20, 4), (13, 12), (2, 3), (30, 2), (20, 8)] {
            let mut direct = build();
            direct.resize(c, r);
            let mut via = build();
            feed(&mut via, "\x1b[?1049h");
            via.resize(14, 5);
            feed(&mut via, "ALT TEXT");
            via.resize(c, r);
            feed(&mut via, "\x1b[?1049l");
            let ctx = format!("{c}x{r}");
            assert_eq!(all_text(&via), all_text(&direct), "{ctx}");
            assert_eq!((via.cur_row, via.cur_col), (direct.cur_row, direct.cur_col), "{ctx}");
            assert_eq!((via.scrollback.len(), via.scrolled_total), (direct.scrollback.len(), direct.scrolled_total), "{ctx}");
            assert_eq!(via.at_prompt, direct.at_prompt, "{ctx}");
            for (i, (a, b)) in via.grid.iter().zip(&direct.grid).enumerate() {
                assert_eq!((&a.cells, a.wrapped), (&b.cells, b.wrapped), "{ctx}: row {i}");
            }
        }
    }

    #[test]
    fn alt_screen_47_and_1047_resize_and_exit_without_saved_cursor() {
        for mode in [47, 1047] {
            let mut t = Term::new(20, 6, 100);
            for i in 0..8 { feed(&mut t, &format!("main-line-{i}\r\n")); }
            feed(&mut t, "tail");
            let before = all_text(&t);
            feed(&mut t, &format!("\x1b[?{mode}h"));
            assert!(t.on_alt, "{mode}");
            assert_eq!(t.main_dims, Some((20, 6)), "{mode}");
            feed(&mut t, "\x1b[3;3H日日日日日日日日日日日日");
            t.resize(9, 6);
            assert_wide_pairing(&t, &format!("{mode}: alt resize"));
            assert_eq!(t.alt_grid.len(), 6, "{mode}: main grid intact");
            // 47/1047 keep the cursor the alt screen left: put it back where the shell had it so the
            // reflow below sees the same state a direct resize would (rows below the cursor that
            // do not fit are dropped by reflow, as they always were).
            feed(&mut t, "\x1b[6;5H");
            feed(&mut t, &format!("\x1b[?{mode}l"));
            assert!(!t.on_alt, "{mode}");
            assert_eq!((t.cols, t.rows), (9, 6), "{mode}");
            // Reflow may pad the cursor's line with blanks: ignore whitespace.
            let norm = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
            assert_eq!(norm(&all_text(&t)), norm(&before), "{mode}");
            assert_wide_pairing(&t, &format!("{mode}: after exit"));
            assert_cursor_in_bounds(&t, &format!("{mode}: after exit"));
        }
        // 1047 / 47 do not save the cursor: whatever the alt screen left stays (clamped).
        let mut t = Term::new(20, 6, 100);
        feed(&mut t, "abc\x1b[?47h\x1b[4;9H\x1b[?47l");
        assert_eq!((t.cur_row, t.cur_col), (3, 8));
    }

    /// Random enter / write / resize / exit sequences on the alt screen.
    #[test]
    fn alt_screen_fuzz_no_orphans_main_content_preserved() {
        let words = ["ab", "hello", "日本語", "x", "ก็", "😀", "/usr/local/bin", "████"];
        for seed in 0..60u64 {
            let mut rng = Rng::new(seed + 100);
            // Alternate between "keep everything" and a small scrollback (then only a suffix survives).
            let sb_max = if seed % 3 == 2 { 4 + rng.n(8) } else { 100_000 };
            let mut t = Term::new(6 + rng.n(30), 3 + rng.n(10), sb_max);
            for round in 0..6 {
                for i in 0..(1 + rng.n(14)) {
                    let mut l = format!("{round}.{i}:");
                    for _ in 0..rng.n(8) { l.push_str(words[rng.n(words.len())]); l.push(' '); }
                    feed(&mut t, &format!("{}\r\n", l.trim_end()));
                }
                if rng.n(2) == 0 { feed(&mut t, "no newline at end"); }
                let before = all_text(&t).trim_end().to_string();
                let (entry_dims, entry_cells, entry_cursor) = ((t.cols, t.rows), chars(&t), (t.cur_row, t.cur_col));
                let mode = [1049, 1047, 47][rng.n(3)];
                feed(&mut t, &format!("\x1b[?{mode}h"));
                let sb = (t.scrollback.len(), t.scrolled_total);
                let ctx0 = format!("seed {seed} round {round} mode {mode}");
                assert!(t.on_alt && t.main_dims == Some(entry_dims), "{ctx0}");
                for step in 0..(5 + rng.n(25)) {
                    let (seq, resized): (String, bool) = match rng.n(8) {
                        0 | 1 => (words[rng.n(words.len())].repeat(1 + rng.n(6)), false),
                        2 => (format!("\x1b[{};{}H", 1 + rng.n(t.rows + 1), 1 + rng.n(t.cols + 1)), false),
                        3 => ("\n".repeat(1 + rng.n(4)), false),
                        4 => (format!("\x1b[{}S\x1b[{}T", rng.n(3), rng.n(3)), false),
                        5 => ("\x1b[?69h\x1b[2;5s".into(), false),
                        6 => ("\x1b[H\x1b[2J".into(), false),
                        _ => ("".into(), true),
                    };
                    let ctx = format!("{ctx0} step {step} op {seq:?}");
                    if resized {
                        // 47/1047 keep the alt cursor, and reflow drops rows below a cursor that do not
                        // fit, so for them the screen never gets shorter than it was.
                        let rows = 1 + rng.n(16);
                        t.resize(2 + rng.n(45), if mode == 1049 { rows } else { rows.max(entry_dims.1) });
                    } else { feed(&mut t, &seq); }
                    assert!(t.on_alt, "{ctx}");
                    assert_wide_pairing(&t, &ctx);
                    assert!(t.grid.iter().all(|row| row.cells.last().is_some_and(|x| x.attrs & WIDE == 0)), "orphan WIDE in the last column: {ctx}");
                    assert_cursor_in_bounds(&t, &ctx);
                    assert_eq!((t.scrollback.len(), t.scrolled_total), sb, "alt screen touched scrollback: {ctx}");
                    assert_eq!(t.main_dims, Some(entry_dims), "{ctx}");
                    assert_eq!(t.alt_grid.len(), entry_dims.1, "main grid height changed: {ctx}");
                    assert!(t.alt_grid.iter().all(|row| row.cells.len() == entry_dims.0), "main grid cropped: {ctx}");
                }
                if mode != 1049 { feed(&mut t, &format!("\x1b[{};{}H", entry_cursor.0 + 1, entry_cursor.1 + 1)); }
                feed(&mut t, &format!("\x1b[?{mode}l"));
                let ctx = format!("{ctx0} exit");
                assert!(!t.on_alt && t.main_dims.is_none(), "{ctx}");
                assert_wide_pairing(&t, &ctx);
                assert_cursor_in_bounds(&t, &ctx);
                assert!(!t.left_right_margins && (t.top, t.bot, t.left, t.right) == (0, t.rows - 1, 0, t.cols - 1), "{ctx}");
                assert_eq!(t.tabs.len(), t.cols, "{ctx}");
                let after = all_text(&t).trim_end().to_string();
                // 47 / 1047 keep whatever cursor the alt screen left, so reflow may pad that line with
                // blanks: compare without whitespace there. 1049 restores the cursor: compare exactly.
                let norm = |s: &str| if mode == 1049 { s.to_string() } else { s.chars().filter(|c| !c.is_whitespace()).collect::<String>() };
                if sb_max == 100_000 {
                    assert_eq!(norm(&after), norm(&before), "main content changed: {ctx}");
                } else {
                    assert!(norm(&before).ends_with(&norm(&after)), "only a suffix may be dropped (scrollback_max {sb_max}): {ctx}\nbefore: {before:?}\nafter: {after:?}");
                    assert!(t.scrollback.len() <= sb_max, "{ctx}");
                }
                if (t.cols, t.rows) == entry_dims && mode == 1049 {
                    assert_eq!(chars(&t), entry_cells, "same size: the grid comes back untouched: {ctx}");
                    assert_eq!((t.cur_row, t.cur_col), entry_cursor, "same size: the cursor comes back: {ctx}");
                }
                // Occasionally resize the main screen too.
                if rng.n(2) == 0 { t.resize(2 + rng.n(45), 1 + rng.n(16)); assert_wide_pairing(&t, &format!("{ctx} main resize")); }
            }
        }
    }

    // ---------------------------------------------------------------- §3.3.1 keyboard protocol state

    #[test]
    fn kitty_keyboard_stack_and_modify_other_keys() {
        let q = |t: &mut Term| ask(t, "\x1b[?u");
        let mut t = Term::new(20, 5, 100);
        assert_eq!(q(&mut t), "\x1b[?0u");
        // Push masks to bit 0.
        feed(&mut t, "\x1b[>15u");
        assert_eq!(q(&mut t), "\x1b[?1u", "pushing 15 reports 1");
        assert_eq!(t.kitty_flags(), 1);
        feed(&mut t, "\x1b[>2u");
        assert_eq!(q(&mut t), "\x1b[?0u", "pushing 2 reports 0 (bit 1 is not implemented)");
        feed(&mut t, "\x1b[<u");
        assert_eq!(q(&mut t), "\x1b[?1u");
        feed(&mut t, "\x1b[<5u");
        assert_eq!(q(&mut t), "\x1b[?0u", "popping more than the depth just empties it");
        feed(&mut t, "\x1b[<u");
        assert_eq!(q(&mut t), "\x1b[?0u");
        // Set / OR / clear on the top entry (created when the stack is empty).
        feed(&mut t, "\x1b[=1u");
        assert_eq!(q(&mut t), "\x1b[?1u");
        feed(&mut t, "\x1b[=0;1u");
        assert_eq!(q(&mut t), "\x1b[?0u", "mode 1 replaces");
        feed(&mut t, "\x1b[=1;2u");
        assert_eq!(q(&mut t), "\x1b[?1u", "mode 2 ORs");
        feed(&mut t, "\x1b[=1;3u");
        assert_eq!(q(&mut t), "\x1b[?0u", "mode 3 clears");
        feed(&mut t, "\x1b[=2;2u");
        assert_eq!(q(&mut t), "\x1b[?0u", "unsupported bits are masked off");
        feed(&mut t, "\x1b[=15u");
        assert_eq!(q(&mut t), "\x1b[?1u");
        // Depth cap 16: the oldest entry is dropped.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b[>1u");
        for _ in 0..16 { feed(&mut t, "\x1b[>0u"); }
        feed(&mut t, "\x1b[<16u");
        assert_eq!(q(&mut t), "\x1b[?0u", "with a cap of 16 the first push (1) was dropped");
        assert!(t.kitty_stack.is_empty());
        // Alt-screen isolation.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b[>1u\x1b[?1049h");
        assert_eq!(q(&mut t), "\x1b[?0u", "the alt screen starts with an empty stack");
        feed(&mut t, "\x1b[>1u");
        assert_eq!(q(&mut t), "\x1b[?1u");
        feed(&mut t, "\x1b[<u");
        assert_eq!(q(&mut t), "\x1b[?0u");
        feed(&mut t, "\x1b[>1u\x1b[?1049l");
        assert_eq!(q(&mut t), "\x1b[?1u", "the main stack is back");
        feed(&mut t, "\x1b[?1049h");
        assert_eq!(q(&mut t), "\x1b[?0u", "an alt stack left behind is cleared on the next entry");
        feed(&mut t, "\x1b[?1049l");

        // --- modifyOtherKeys.
        let mut t = Term::new(20, 5, 100);
        assert_eq!(t.modify_other_keys, 0);
        feed(&mut t, "\x1b[>4;2m");
        assert_eq!(t.modify_other_keys, 2);
        feed(&mut t, "\x1b[>4;1m");
        assert_eq!(t.modify_other_keys, 1);
        feed(&mut t, "\x1b[>4m");
        assert_eq!(t.modify_other_keys, 0);
        feed(&mut t, "\x1b[>4;2m\x1b[>m");
        assert_eq!(t.modify_other_keys, 0, "CSI > m resets it");
        feed(&mut t, "\x1b[>4;9m");
        assert_eq!(t.modify_other_keys, 2, "levels above 2 are clamped");
        assert_eq!(t.attrs, 0, "none of these may reach SGR");
        // XTQMODKEYS replies and never falls through to SGR (4 = underline).
        feed(&mut t, "\x1b[>4;2m");
        assert_eq!(ask(&mut t, "\x1b[?4m"), "\x1b[>4;2m");
        assert_eq!(t.attrs & UNDERLINE, 0, "CSI ? 4 m must not turn the underline on");
        assert_eq!(t.attrs, 0);
        feed(&mut t, "\x1b[>4;1m");
        assert_eq!(ask(&mut t, "\x1b[?4m"), "\x1b[>4;1m");
        feed(&mut t, "\x1b[>4m");
        assert_eq!(ask(&mut t, "\x1b[?4m"), "\x1b[>4;0m");
        assert_eq!(t.attrs, 0);
        // Reading the kitty flags never touches the cursor save slot or SGR.
        feed(&mut t, "\x1b[3;3H\x1b[s\x1b[?u\x1b[10;10H\x1b[u");
        assert_eq!((t.cur_row, t.cur_col), (2, 2));

        // --- The crashed-CLI safety net: OSC 133;D (not A) on the main screen resets both.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b[>4;2m\x1b[>1u");
        feed(&mut t, MARK_A);
        assert_eq!((t.modify_other_keys, t.kitty_flags()), (2, 1), "prompt start must not clobber shells that push Kitty flags first");
        feed(&mut t, "\x1b]133;D;0\x07");
        assert_eq!(t.modify_other_keys, 0);
        assert!(t.kitty_stack.is_empty());
        assert_eq!(t.kitty_flags(), 0);
        feed(&mut t, "\x1b[>4;2m\x1b[>1u\x1b[?1049h\x1b]133;D\x07");
        assert_eq!(t.modify_other_keys, 2, "ignored on the alt screen");
    }

    // ---------------------------------------------------------------- §3.6.1 / §3.6.3 OSC 9, OSC 777

    #[test]
    fn osc9_progress_and_notifications_and_osc777() {
        let mut t = Term::new(20, 5, 100);
        assert_eq!(t.progress, ProgressState::None);
        let cases = [
            ("\x1b]9;4;1;50\x07", ProgressState::Normal(50)),
            ("\x1b]9;4;1;150\x07", ProgressState::Normal(100)),
            ("\x1b]9;4;1;300\x07", ProgressState::Normal(100)),
            ("\x1b]9;4;2;80\x07", ProgressState::Error(80)),
            ("\x1b]9;4;3;99\x07", ProgressState::Indeterminate),
            ("\x1b]9;4;4;25\x07", ProgressState::Paused(25)),
            ("\x1b]9;4;1;0\x07", ProgressState::Normal(0)),
            ("\x1b]9;4;0\x07", ProgressState::None),
            ("\x1b]9;4;1;30\x1b\\", ProgressState::Normal(30)),
            ("\x1b]9;4;0;0\x07", ProgressState::None),
        ];
        for (seq, want) in cases {
            t.progress_dirty = false;
            let prev = t.progress;
            feed(&mut t, seq);
            assert_eq!(t.progress, want, "{seq:?}");
            if prev != want { assert!(t.progress_dirty, "{seq:?}: progress_dirty must flag a change so the view updates the tab dot and keep-awake"); }
            assert_eq!(t.notification, None, "{seq:?}: OSC 9;4 is never a notification");
        }
        // --- OSC 9;<message>: the whole rest, ';' included.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b]9;Build failed; 3 errors\x07");
        assert_eq!(t.notification, Some(("mTerm".to_string(), "Build failed; 3 errors".to_string())));
        assert_eq!(t.progress, ProgressState::None);
        assert!(!t.progress_dirty);
        t.notification = None;
        feed(&mut t, "\x1b]9;4;3\x07\x1b]9;hello\x07");
        assert_eq!(t.progress, ProgressState::Indeterminate, "a message does not touch the progress");
        assert_eq!(t.notification, Some(("mTerm".to_string(), "hello".to_string())));
        t.notification = None;
        // ConEmu sub-commands 1..=12 with a parameter are ignored.
        for seq in ["\x1b]9;9;/tmp\x07", "\x1b]9;1;100\x07", "\x1b]9;12;x\x07", "\x1b]9;5;hi\x07", "\x1b]9;3;a;b\x07", "\x1b]9;\x07", "\x1b]9\x07"] {
            feed(&mut t, seq);
            assert_eq!(t.notification, None, "{seq:?}");
        }
        assert_eq!(t.progress, ProgressState::Indeterminate);
        // Outside 1..=12 (or without a parameter) it is plain text.
        feed(&mut t, "\x1b]9;13;x\x07");
        assert_eq!(t.notification, Some(("mTerm".to_string(), "13;x".to_string())));
        feed(&mut t, "\x1b]9;5\x07");
        assert_eq!(t.notification, Some(("mTerm".to_string(), "5".to_string())));
        // Long bodies are cut at 512 bytes.
        feed(&mut t, &format!("\x1b]9;{}\x07", "a".repeat(600)));
        assert_eq!(t.notification, Some(("mTerm".to_string(), "a".repeat(512))));
        // --- OSC 777;notify.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b]777;notify;Agent;Step 1; done\x07");
        assert_eq!(t.notification, Some(("Agent".to_string(), "Step 1; done".to_string())));
        t.notification = None;
        for seq in ["\x1b]777;notify;;body\x07", "\x1b]777;notify;Title;\x07", "\x1b]777;notify;Title\x07",
                    "\x1b]777;notify\x07", "\x1b]777;other;a;b\x07", "\x1b]777\x07"] {
            feed(&mut t, seq);
            assert_eq!(t.notification, None, "{seq:?}");
        }
        feed(&mut t, &format!("\x1b]777;notify;{};b\x07", "t".repeat(300)));
        assert_eq!(t.notification, Some(("t".repeat(256), "b".to_string())));
        assert_eq!((t.progress, t.progress_dirty), (ProgressState::None, false));
        // --- Control characters are stripped; truncation never cuts a multi-byte char.
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b]9;hi\x01\r\nthere\x07");
        assert_eq!(t.notification, Some(("mTerm".to_string(), "hithere".to_string())));
        feed(&mut t, &format!("\x1b]9;{}\x07", "日".repeat(200)));
        let (_, body) = t.notification.clone().unwrap();
        assert!(body.len() <= 512 && body.len() >= 510 && body.chars().all(|c| c == '日'), "{} bytes", body.len());
        feed(&mut t, &format!("\x1b]777;notify;{};body\x07", "日".repeat(100)));
        let (title, body) = t.notification.clone().unwrap();
        assert!(title.len() <= 256 && title.len() >= 254 && title.chars().all(|c| c == '日'), "{} bytes", title.len());
        assert_eq!(body, "body");
        feed(&mut t, "\x1b]777;notify;ti\x01tle;bo\x02dy\x07");
        assert_eq!(t.notification, Some(("title".to_string(), "body".to_string())));

        // --- OSC 133 A / D clear progress on the main screen, and are ignored on the alt screen.
        let mut t = Term::new(20, 5, 100);
        for (set, mark) in [("\x1b]9;4;1;50\x07", "\x1b]133;A\x07"), ("\x1b]9;4;3\x07", "\x1b]133;D;0\x07")] {
            feed(&mut t, set);
            t.progress_dirty = false;
            feed(&mut t, mark);
            assert_eq!(t.progress, ProgressState::None, "{mark:?}");
            assert!(t.progress_dirty, "{mark:?}");
            t.progress_dirty = false;
            feed(&mut t, "\x1b]133;A\x07\x1b]133;D;0\x07");
            assert!(!t.progress_dirty, "nothing to clear: no dirty flag");
        }
        let mut t = Term::new(20, 5, 100);
        feed(&mut t, "\x1b[?1049h\x1b]9;4;1;50\x07");
        t.progress_dirty = false;
        feed(&mut t, "\x1b]133;A\x07\x1b]133;D;0\x07");
        assert_eq!(t.progress, ProgressState::Normal(50));
        assert!(!t.progress_dirty, "OSC 133 is ignored on the alt screen");
        // Notifications do not disturb the title or the clipboard.
        assert_eq!((t.title.clone(), t.clipboard.clone()), (None, None));
    }

    // ---------------------------------------------------------------- DCS fuzz

    /// Random / malformed XTGETTCAP and DECRQSS payloads: never panic, one well-formed reply per
    /// item, nothing for oversized payloads, and normal text keeps working afterwards.
    #[test]
    fn dcs_fuzz_malformed_queries_keep_the_parser_clean() {
        let alphabet: Vec<u8> = b"0123456789abcdefABCDEF;;;zZ gG\"$q+r_-~!@#%^&*()[]{}<>?/\\.,'`|=:".to_vec();
        let mut rng = Rng::new(0xD0C5);
        let mut t = Term::new(40, 6, 100);
        for case in 0..600 {
            let kind = rng.n(5);
            let len = match rng.n(12) { 0 => 4096 + rng.n(3) - 1, 1 => 4097 + rng.n(5000), 2 => 0, _ => rng.n(60) };
            let payload: Vec<u8> = (0..len).map(|_| alphabet[rng.n(alphabet.len())]).collect();
            let (intro, name) = match kind {
                0 | 1 => ("\x1bP+q", "xtgettcap"),
                2 | 3 => ("\x1bP$q", "decrqss"),
                _ => (["\x1bP1+q", "\x1bP1$q", "\x1bPq", "\x1bP+p", "\x1bP;+q", "\x1bP>|"][rng.n(6)], "ignored"),
            };
            let mut bytes = intro.as_bytes().to_vec();
            bytes.extend_from_slice(&payload);
            bytes.extend_from_slice(b"\x1b\\");
            t.reply.clear();
            feed_bytes(&mut t, &bytes);
            let reply = String::from_utf8_lossy(&t.reply).into_owned();
            let ctx = format!("case {case} {name} len {len}");
            match name {
                "xtgettcap" if len <= 4096 => {
                    let items = payload.split(|&b| b == b';').count();
                    let dcs = reply.matches("\x1bP").count();
                    assert_eq!(dcs, items, "one reply per item: {ctx}: {reply:?}");
                    assert!(reply.starts_with("\x1bP") && reply.ends_with("\x1b\\"), "{ctx}: {reply:?}");
                    assert_eq!(reply.matches("\x1b\\").count(), items, "{ctx}");
                    for part in reply.split("\x1b\\").filter(|p| !p.is_empty()) {
                        assert!(part.starts_with("\x1bP1+r") || part.starts_with("\x1bP0+r"), "{ctx}: {part:?}");
                    }
                }
                "decrqss" if len <= 4096 => {
                    assert!(reply.starts_with("\x1bP") && reply.ends_with("\x1b\\") && reply.matches("\x1bP").count() == 1, "{ctx}: {reply:?}");
                    assert!(reply.starts_with("\x1bP1$r") || reply.starts_with("\x1bP0$r"), "{ctx}: {reply:?}");
                }
                "xtgettcap" | "decrqss" => assert!(reply.is_empty(), "oversized payload must be dropped silently: {ctx}: {} bytes", reply.len()),
                _ => assert!(reply.is_empty(), "not a query: {ctx}: {reply:?}"),
            }
            // The parser is back in the ground state: text lands where the cursor is, and a fresh
            // query still works.
            feed(&mut t, "\x1b[2J\x1b[H");
            feed(&mut t, &format!("ok{case}"));
            assert_eq!(line(&t, 0), format!("ok{case}"), "{ctx}");
            assert_eq!(xtgettcap(&mut t, "5463"), "\x1bP1+r5463\x1b\\", "{ctx}");
        }
        // Concatenated queries and interleaved normal output.
        let mut t = Term::new(40, 6, 100);
        t.reply.clear();
        feed(&mut t, "a\x1bP+q5463\x1b\\b\x1bP$qr\x1b\\c\x1bP+q54\x1b\\d");
        assert_eq!(line(&t, 0), "abcd");
        assert_eq!(String::from_utf8_lossy(&t.reply), "\x1bP1+r5463\x1b\\\x1bP1$r1;6r\x1b\\\x1bP0+r54\x1b\\");
        // A DCS cut off by a new escape sequence cannot wedge the parser or the buffer.
        // One parser throughout, so the state really carries across chunks.
        t.reply.clear();
        let mut p = vte::Parser::new();
        p.advance(&mut t, format!("\x1bP+q{}", "41".repeat(3000)).as_bytes());
        p.advance(&mut t, b"\x1b\\");
        assert!(t.reply.is_empty(), "oversized DCS split across chunks answers nothing");
        // Aborted by CAN, or by a new escape sequence. vte calls `unhook` on both, so the truncated
        // query ("54" = unknown capability) is answered like any other; what matters is that text
        // lands normally afterwards and a fresh query is then answered exactly once.
        for abort in [&b"\x18"[..], &b"\x1b[H"[..]] {
            t.reply.clear();
            p.advance(&mut t, b"\x1b[2J\x1b[H");
            p.advance(&mut t, b"\x1bP+q54");
            p.advance(&mut t, abort);
            p.advance(&mut t, b"ok");
            assert!(t.reply.is_empty() || t.reply == b"\x1bP0+r54\x1b\\", "{:?}", String::from_utf8_lossy(&t.reply));
            assert_eq!(line(&t, 0), "ok", "{abort:?}");
            t.reply.clear();
            p.advance(&mut t, b"\x1bP+q5463\x1b\\");
            assert_eq!(t.reply, b"\x1bP1+r5463\x1b\\", "{abort:?}: exactly one reply");
        }
    }
}

/// Phase 2 (RED) tests for terminal profiles (`.workflow/spec.md` §3, §6.5, §8.2).
///
/// Themes are built by cloning `Term::new(..).theme` and editing fields, so these tests depend on
/// `Term::apply_theme` and the OSC / mode handling only, not on `Config::resolve_theme`.
#[cfg(test)]
mod profile_tests {
    use super::*;
    use crate::config::{CursorShape, Theme};

    fn feed(t: &mut Term, s: &str) { feed_bytes(t, s.as_bytes()); }
    fn feed_bytes(t: &mut Term, b: &[u8]) {
        let mut p = vte::Parser::new();
        p.advance(t, b);
    }
    /// Feed `s` and return exactly the bytes the terminal answered with.
    fn ask(t: &mut Term, s: &str) -> String {
        t.reply.clear();
        feed(t, s);
        String::from_utf8_lossy(&std::mem::take(&mut t.reply)).into_owned()
    }
    fn osc(n: &str, rgb: u32) -> String { format!("\x1b]{n};{}\x07", xterm_rgb(rgb)) }
    fn decrqss_cursor(t: &mut Term) -> String { ask(t, "\x1bP$q q\x1b\\") }
    fn blink_mode(t: &mut Term) -> String { ask(t, "\x1b[?12$p") }

    fn base_theme() -> Theme { Term::new(10, 3, 10).theme }
    /// A dark profile theme whose every color differs from the usual global defaults.
    fn dark() -> Theme {
        let mut th = base_theme();
        th.profile_name = Some("dark".into());
        th.background = 0x102030;
        th.foreground = 0xe0e1e2;
        th.cursor_color = Some(0xff00aa);
        th.ansi[1] = 0x123456;
        th.ansi[9] = 0x654321;
        th.cursor_style = CursorShape::Bar;
        th.cursor_blink = true;
        th
    }
    fn light() -> Theme {
        let mut th = base_theme();
        th.profile_name = Some("light".into());
        th.background = 0xf5f5f5;
        th.foreground = 0x202122;
        th.cursor_color = None;
        th.ansi[1] = 0xaa1111;
        th.cursor_style = CursorShape::Underline;
        th.cursor_blink = false;
        th
    }

    #[test]
    fn term_theme_drives_osc_queries_palette_cursor_and_theme_events() {
        let cfg = crate::config::get();
        let (dk, lt) = (dark(), light());
        assert!(dk.background != cfg.background && lt.background != cfg.background && dk.foreground != cfg.foreground);

        // --- A fresh Term starts from the global look, with no pending profile state.
        let mut t = Term::new(20, 4, 100);
        assert_eq!((t.theme.profile_name.clone(), t.theme.background, t.theme.foreground), (None, cfg.background, cfg.foreground));
        assert_eq!(*t.base_palette, crate::gpu::build_palette());
        assert!((t.profile_request.clone(), t.cwd_dirty, t.pal_set) == (None, false, [0; 4]));

        // --- apply_theme installs the theme, rebuilds the base palette, and repaints.
        let g0 = t.colors_gen;
        t.apply_theme(dk.clone());
        assert_eq!(t.theme, dk);
        assert_ne!(t.colors_gen, g0, "apply_theme must invalidate the renderer");
        assert_eq!((t.base_palette[1], t.base_palette[9]), (0x123456, 0x654321));
        assert_eq!(t.base_palette[16..], crate::gpu::build_palette()[16..], "the cube and gray ramp do not depend on the theme");

        // --- OSC 10/11/12 queries answer from the profile (cursor_color Some).
        assert_eq!(ask(&mut t, "\x1b]10;?\x07"), osc("10", 0xe0e1e2));
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0x102030));
        assert_eq!(ask(&mut t, "\x1b]12;?\x07"), osc("12", 0xff00aa));
        assert_eq!(ask(&mut t, "\x1b]11;?\x1b\\"), format!("\x1b]11;{}\x1b\\", xterm_rgb(0x102030)), "ST terminator is echoed");
        // Several queries in one OSC: 10;?;? answers 10 then 11.
        assert_eq!(ask(&mut t, "\x1b]10;?;?\x07"), format!("{}{}", osc("10", 0xe0e1e2), osc("11", 0x102030)));

        // --- OSC 4 query returns the profile's color in xterm's 16-bit format.
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), "\x1b]4;1;rgb:1212/3434/5656\x07");
        assert_eq!(ask(&mut t, "\x1b]4;9;?\x07"), osc("4;9", 0x654321));
        assert_eq!(ask(&mut t, "\x1b]4;200;?\x07"), osc("4;200", crate::gpu::build_palette()[200]));

        // --- Program overrides sit above the profile; the reset sequences fall back to the PROFILE, not the global config.
        feed(&mut t, "\x1b]11;#000000\x07\x1b]10;#ffffff\x07\x1b]12;#00ff00\x07");
        assert_eq!((t.dyn_bg, t.dyn_fg, t.dyn_cursor), (Some(0), Some(0xffffff), Some(0x00ff00)));
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0));
        assert_eq!(ask(&mut t, "\x1b]10;?\x07"), osc("10", 0xffffff));
        assert_eq!(ask(&mut t, "\x1b]12;?\x07"), osc("12", 0x00ff00));
        feed(&mut t, "\x1b]111\x07");
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0x102030), "OSC 111 resets to the profile background");
        assert_eq!(ask(&mut t, "\x1b]10;?\x07"), osc("10", 0xffffff), "OSC 10 override is untouched by 111");
        feed(&mut t, "\x1b]110\x07");
        assert_eq!(ask(&mut t, "\x1b]10;?\x07"), osc("10", 0xe0e1e2), "OSC 110 resets to the profile foreground");
        feed(&mut t, "\x1b]112\x07");
        assert_eq!(ask(&mut t, "\x1b]12;?\x07"), osc("12", 0xff00aa), "OSC 112 resets to the profile cursor color");
        // OSC 104;n resets one entry to the profile's color.
        feed(&mut t, "\x1b]4;1;#ff0000\x07");
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), osc("4;1", 0xff0000));
        feed(&mut t, "\x1b]104;1\x07");
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), osc("4;1", 0x123456), "OSC 104;1 resets to the profile's color1");
        feed(&mut t, "\x1b]104\x07");

        // --- apply_theme never clears program overrides.
        feed(&mut t, "\x1b]11;#010101\x07\x1b]10;#fefefe\x07\x1b]12;#020202\x07");
        t.apply_theme(lt.clone());
        assert_eq!((t.dyn_bg, t.dyn_fg, t.dyn_cursor), (Some(0x010101), Some(0xfefefe), Some(0x020202)));
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0x010101));
        feed(&mut t, "\x1b]111\x07\x1b]110\x07\x1b]112\x07");

        // --- cursor_color None falls back to dyn_fg, then the profile foreground.
        assert_eq!(t.theme, lt);
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0xf5f5f5));
        assert_eq!(ask(&mut t, "\x1b]10;?\x07"), osc("10", 0x202122));
        assert_eq!(ask(&mut t, "\x1b]12;?\x07"), osc("12", 0x202122), "no cursor_color: the foreground");
        feed(&mut t, "\x1b]10;#334455\x07");
        assert_eq!(ask(&mut t, "\x1b]12;?\x07"), osc("12", 0x334455), "no cursor_color: the program's foreground");
        feed(&mut t, "\x1b]12;#abcdef\x07");
        assert_eq!(ask(&mut t, "\x1b]12;?\x07"), osc("12", 0xabcdef), "OSC 12 wins over everything");
        feed(&mut t, "\x1b]112\x07\x1b]110\x07");
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), osc("4;1", 0xaa1111));

        // --- DECRQM 12 and DECRQSS " q" follow the theme while the program has not chosen a cursor.
        assert_eq!(t.cursor_override, None);
        assert_eq!(blink_mode(&mut t), "\x1b[?12;2$y");
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r4 q\x1b\\", "underline, steady");
        t.apply_theme(dk.clone());
        assert_eq!(blink_mode(&mut t), "\x1b[?12;1$y");
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r5 q\x1b\\", "bar, blinking");
        let mut blk = dk.clone();
        blk.cursor_style = CursorShape::Block;
        blk.cursor_blink = false;
        t.apply_theme(blk.clone());
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r2 q\x1b\\", "block, steady");
        blk.cursor_blink = true;
        t.apply_theme(blk);
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r1 q\x1b\\", "block, blinking");
        // DECSCUSR still wins, through any theme change.
        feed(&mut t, "\x1b[6 q");
        assert_eq!(t.cursor_override, Some((CursorShape::Bar, false)));
        assert_eq!(blink_mode(&mut t), "\x1b[?12;2$y");
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r6 q\x1b\\");
        t.apply_theme(lt.clone());
        assert_eq!(t.cursor_override, Some((CursorShape::Bar, false)), "apply_theme keeps the program's cursor");
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r6 q\x1b\\");
        feed(&mut t, "\x1b[0 q");
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r4 q\x1b\\", "back to the (light) theme's cursor");

        // --- CSI ? 996 n reflects the profile's background polarity.
        t.apply_theme(dk.clone());
        assert_eq!(ask(&mut t, "\x1b[?996n"), "\x1b[?997;1n");
        t.apply_theme(lt.clone());
        assert_eq!(ask(&mut t, "\x1b[?996n"), "\x1b[?997;2n");
        feed(&mut t, "\x1b]11;#000000\x07");
        assert_eq!(ask(&mut t, "\x1b[?996n"), "\x1b[?997;1n", "a program-set dark background wins over the light profile");
        feed(&mut t, "\x1b]111\x07");

        // --- DECSET 2031: a theme switch that flips polarity pushes one report; the others push nothing.
        let mut t = Term::new(20, 4, 100);
        t.apply_theme(dk.clone());
        feed(&mut t, "\x1b[?2031h");
        t.reply.clear();
        t.apply_theme(lt.clone());
        assert_eq!(t.reply, b"\x1b[?997;2n", "dark -> light");
        t.reply.clear();
        t.apply_theme(lt.clone());
        assert!(t.reply.is_empty(), "no change, no report: {:?}", t.reply);
        let mut lt2 = lt.clone();
        lt2.background = 0xeeeeee;
        t.apply_theme(lt2);
        assert!(t.reply.is_empty(), "light -> another light: {:?}", t.reply);
        t.apply_theme(dk.clone());
        assert_eq!(t.reply, b"\x1b[?997;1n", "light -> dark");
        t.reply.clear();
        // Without the mode, nothing is pushed.
        feed(&mut t, "\x1b[?2031l");
        t.apply_theme(lt.clone());
        assert!(t.reply.is_empty());
        // A program-set background masks the flip: polarity follows dyn_bg, so no 997.
        feed(&mut t, "\x1b[?2031h\x1b]11;#000000\x07");
        t.reply.clear();
        t.apply_theme(dk.clone());
        assert!(t.reply.is_empty(), "dyn_bg masks the profile background: {:?}", t.reply);
        t.apply_theme(lt.clone());
        assert!(t.reply.is_empty(), "still masked: {:?}", t.reply);
        assert_eq!(ask(&mut t, "\x1b[?996n"), "\x1b[?997;1n");
        // Removing the mask exposes the light profile: the existing OSC 111 path reports the flip.
        assert_eq!(ask(&mut t, "\x1b]111\x07"), "\x1b[?997;2n");
        // Each report is exactly one sequence (never doubled when apply_theme and OSC both run).
        t.reply.clear();
        feed(&mut t, "\x1b]11;#ffffff\x07");
        assert!(t.reply.is_empty(), "light -> light");
    }

    #[test]
    fn apply_theme_rebases_unset_pal_override_preserving_osc4() {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b]4;200;#010203\x07");
        assert!(t.pal_override.is_some());
        assert_eq!(t.pal_set, [0, 0, 0, 1 << (200 - 192)], "index 200 is bit 8 of word 3");

        let mut th = base_theme();
        th.ansi[1] = 0x123456;
        t.apply_theme(th.clone());
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), "\x1b]4;1;rgb:1212/3434/5656\x07", "unset entries follow the new profile");
        assert_eq!(ask(&mut t, "\x1b]4;200;?\x07"), "\x1b]4;200;rgb:0101/0202/0303\x07", "the program's entry survives");
        assert_eq!(t.pal_override.as_ref().unwrap()[1], 0x123456, "the override table itself was rebased");
        assert_eq!(t.pal_override.as_ref().unwrap()[200], 0x010203);
        assert_eq!(t.pal_set, [0, 0, 0, 1 << 8], "apply_theme leaves pal_set alone");

        // A program-set ANSI entry also survives a theme change, the others are rebased.
        feed(&mut t, "\x1b]4;5;#aabbcc\x07\x1b]4;64;#111111\x07\x1b]4;255;#222222\x07");
        assert_eq!(t.pal_set, [1 << 5, 1, 0, (1 << 8) | (1 << 63)]);
        th.ansi[5] = 0x555555;
        th.ansi[6] = 0x666666;
        t.apply_theme(th.clone());
        let pal = t.pal_override.as_ref().unwrap();
        assert_eq!((pal[5], pal[6], pal[64], pal[255]), (0xaabbcc, 0x666666, 0x111111, 0x222222));
        for i in 0..16 { if i != 5 { assert_eq!(pal[i], th.ansi[i], "entry {i}"); } }
        assert_eq!(t.base_palette[5], 0x555555, "base_palette is the plain profile palette");

        // Partial reset: index 200 returns to the standard cube color, pal_override stays allocated.
        feed(&mut t, "\x1b]104;200\x07");
        assert!(t.pal_override.is_some(), "partial OSC 104 never drops the table");
        assert_eq!(ask(&mut t, "\x1b]4;200;?\x07"), osc("4;200", crate::gpu::build_palette()[200]));
        assert_eq!(t.pal_set, [1 << 5, 1, 0, 1 << 63], "the bit for 200 is cleared");
        // Resetting an entry resets it to the PROFILE color.
        feed(&mut t, "\x1b]104;5\x07");
        assert_eq!(ask(&mut t, "\x1b]4;5;?\x07"), osc("4;5", 0x555555));
        assert_eq!(t.pal_set, [0, 1, 0, 1 << 63]);
        // Several indices at once, junk ignored.
        feed(&mut t, "\x1b]104;64;255;999;x\x07");
        assert_eq!(t.pal_set, [0; 4]);
        assert!(t.pal_override.is_some(), "still allocated even with nothing set");
        // With nothing set, a later theme rebases everything.
        th.ansi[2] = 0x222222;
        t.apply_theme(th.clone());
        assert_eq!(ask(&mut t, "\x1b]4;2;?\x07"), osc("4;2", 0x222222));
        assert_eq!(t.pal_override.as_ref().unwrap()[2], 0x222222);

        // Bare OSC 104 drops the table and every bit.
        feed(&mut t, "\x1b]4;7;#070707\x07");
        assert_eq!(t.pal_set[0], 1 << 7);
        feed(&mut t, "\x1b]104\x07");
        assert!(t.pal_override.is_none());
        assert_eq!(t.pal_set, [0; 4]);
        th.ansi[7] = 0x777777;
        t.apply_theme(th.clone());
        assert!(t.pal_override.is_none(), "apply_theme never allocates the override table");
        assert_eq!(ask(&mut t, "\x1b]4;7;?\x07"), osc("4;7", 0x777777));

        // Partial reset with no table allocates nothing.
        let mut t2 = Term::new(20, 4, 100);
        feed(&mut t2, "\x1b]104;3\x07");
        assert!(t2.pal_override.is_none() && t2.pal_set == [0; 4]);
        t2.apply_theme(th.clone());
        assert!(t2.pal_override.is_none());
        // A table allocated by OSC 4 starts from the PROFILE palette, not the global one.
        feed(&mut t2, "\x1b]4;250;#fafafa\x07");
        assert_eq!(t2.pal_override.as_ref().unwrap()[7], 0x777777);
        assert_eq!(t2.pal_override.as_ref().unwrap()[2], 0x222222);
        // Several pairs in one OSC 4 set several bits.
        feed(&mut t2, "\x1b]4;0;#000001;1;#000002;70;#000003\x07");
        assert_eq!(t2.pal_set, [0b11, 1 << 6, 0, 1 << (250 - 192)]);
    }

    #[test]
    fn ris_and_decstr_preserve_theme_and_pending_profile_events() {
        let dk = dark();
        let setup = |t: &mut Term| {
            t.apply_theme(dk.clone());
            feed(t, "\x1b]11;#000000\x07\x1b]4;1;#abcdef\x07\x1b[5 q\x1b]1337;SetProfile=api\x07\x1b]7;file:///tmp/proj\x07");
        };
        let saved_palette = Box::new(crate::gpu::build_palette_from(&dk.ansi));

        // --- Precondition: everything is pending.
        let mut t = Term::new(20, 4, 100);
        setup(&mut t);
        assert_eq!((t.dyn_bg, t.cursor_override), (Some(0), Some((CursorShape::Bar, true))));
        assert_eq!(t.profile_request, Some(ProfileRequest::Named("api".into())));
        assert_eq!((t.cwd.as_deref(), t.cwd_dirty), (Some(std::path::Path::new("/tmp/proj")), true));
        assert!(t.pal_override.is_some() && t.pal_set[0] == 2);

        // --- RIS: the profile and pending events survive; program state is cleared.
        t.cell_px = (9, 19);
        feed(&mut t, "\x1bc");
        assert_eq!(t.theme, dk);
        assert_eq!(t.base_palette, saved_palette);
        assert_eq!(t.profile_request, Some(ProfileRequest::Named("api".into())));
        assert_eq!((t.cwd.as_deref(), t.cwd_dirty), (Some(std::path::Path::new("/tmp/proj")), true));
        assert!(t.dyn_bg.is_none() && t.dyn_fg.is_none() && t.dyn_cursor.is_none());
        assert!(t.pal_override.is_none() && t.cursor_override.is_none());
        assert_eq!(t.pal_set, [0; 4]);
        assert_eq!(t.cell_px, (9, 19), "existing RIS behavior is unchanged");
        // The reset terminal still answers from the profile.
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0x102030));
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), osc("4;1", 0x123456));
        assert_eq!(decrqss_cursor(&mut t), "\x1bP1$r5 q\x1b\\");

        // --- SetProfile / OSC 7 and RIS in ONE chunk behave like separate chunks.
        let mut t = Term::new(20, 4, 100);
        t.apply_theme(dk.clone());
        feed(&mut t, "\x1b]1337;SetProfile=api\x07\x1b]7;file:///tmp/proj\x07\x1bc");
        assert_eq!(t.profile_request, Some(ProfileRequest::Named("api".into())));
        assert_eq!((t.cwd.as_deref(), t.cwd_dirty), (Some(std::path::Path::new("/tmp/proj")), true));
        assert_eq!(t.theme, dk);
        // A cleared dirty flag stays cleared across RIS.
        t.cwd_dirty = false;
        t.profile_request = None;
        feed(&mut t, "\x1bc");
        assert!(!t.cwd_dirty && t.profile_request.is_none());
        assert_eq!(t.cwd.as_deref(), Some(std::path::Path::new("/tmp/proj")));
        // After a reset the same OSC 7 is not a change, so it does not re-dirty.
        feed(&mut t, "\x1b]7;file:///tmp/proj\x07");
        assert!(!t.cwd_dirty);

        // --- DECSTR keeps all of it too.
        let mut t = Term::new(20, 4, 100);
        setup(&mut t);
        feed(&mut t, "\x1b[!p");
        assert_eq!(t.theme, dk);
        assert_eq!(t.base_palette, saved_palette);
        assert_eq!(t.profile_request, Some(ProfileRequest::Named("api".into())));
        assert_eq!((t.cwd.as_deref(), t.cwd_dirty), (Some(std::path::Path::new("/tmp/proj")), true));
        assert_eq!(t.cursor_override, None, "DECSTR resets the program's cursor (existing behavior)");
        assert_eq!(ask(&mut t, "\x1b]4;1;?\x07"), osc("4;1", 0xabcdef), "DECSTR does not touch the program's palette");
        assert_eq!(ask(&mut t, "\x1b]11;?\x07"), osc("11", 0));
        // DECSTR twice is harmless.
        feed(&mut t, "\x1b[!p\x1b[!p");
        assert_eq!(t.theme, dk);
        assert_eq!(t.profile_request, Some(ProfileRequest::Named("api".into())));
    }

    #[test]
    fn osc7_sets_cwd_dirty_only_on_change() {
        use std::path::Path;
        let mut t = Term::new(20, 4, 100);
        assert!(!t.cwd_dirty && t.cwd.is_none());
        feed(&mut t, "\x1b]7;file://localhost/Users/me/proj\x07");
        assert_eq!(t.cwd.as_deref(), Some(Path::new("/Users/me/proj")));
        assert!(t.cwd_dirty, "a new directory marks the cwd dirty");

        // The same path again (any host spelling, either terminator) is not a change.
        t.cwd_dirty = false;
        feed(&mut t, "\x1b]7;file://localhost/Users/me/proj\x07");
        assert!(!t.cwd_dirty);
        feed(&mut t, "\x1b]7;file:///Users/me/proj\x1b\\");
        assert!(!t.cwd_dirty, "same path via an empty host");

        // A different path is.
        feed(&mut t, "\x1b]7;file:///Users/me/proj/src\x07");
        assert_eq!(t.cwd.as_deref(), Some(Path::new("/Users/me/proj/src")));
        assert!(t.cwd_dirty);
        // The flag is never cleared by the terminal itself: unrelated output leaves it.
        feed(&mut t, "hello\r\n\x1b[2J\x1b]2;title\x07\x1b]7;file:///Users/me/proj/src\x07");
        assert!(t.cwd_dirty);

        // Percent-escapes decode before the comparison.
        t.cwd_dirty = false;
        feed(&mut t, "\x1b]7;file:///Users/me/my%20dir\x07");
        assert_eq!((t.cwd.as_deref(), t.cwd_dirty), (Some(Path::new("/Users/me/my dir")), true));
        t.cwd_dirty = false;
        feed(&mut t, "\x1b]7;file:///Users/me/my%20dir\x07");
        assert!(!t.cwd_dirty);

        // A remote host is ignored entirely: cwd and the flag stay as they were.
        t.cwd_dirty = false;
        feed(&mut t, "\x1b]7;file://some.remote.example/home/x\x07");
        assert_eq!(t.cwd.as_deref(), Some(Path::new("/Users/me/my dir")));
        assert!(!t.cwd_dirty);
        // So is anything that is not a local file URI.
        feed(&mut t, "\x1b]7;not-a-uri\x07\x1b]7;\x07\x1b]7;file://localhost\x07\x1b]7\x07");
        assert_eq!(t.cwd.as_deref(), Some(Path::new("/Users/me/my dir")));
        assert!(!t.cwd_dirty);

        // Going back to an earlier directory is a change.
        feed(&mut t, "\x1b]7;file:///Users/me/proj\x07");
        assert!(t.cwd_dirty);
        // Two changes in one feed still leave the flag set, with the last path.
        t.cwd_dirty = false;
        feed(&mut t, "\x1b]7;file:///a\x07\x1b]7;file:///b\x07");
        assert_eq!((t.cwd.as_deref(), t.cwd_dirty), (Some(Path::new("/b")), true));
    }

    fn req(s: &str) -> Option<ProfileRequest> {
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, s);
        assert!(t.reply.is_empty(), "OSC 1337 never answers: {:?}", t.reply);
        t.profile_request
    }
    fn named(s: &str) -> Option<ProfileRequest> { Some(ProfileRequest::Named(s.into())) }

    #[test]
    fn osc1337_set_profile_parsing() {
        use ProfileRequest::{Auto, Default as Dflt};
        // --- Named: casing preserved, both terminators.
        assert_eq!(req("\x1b]1337;SetProfile=mTerm\x07"), named("mTerm"));
        assert_eq!(req("\x1b]1337;SetProfile=mTerm\x1b\\"), named("mTerm"));
        assert_eq!(req("\x1b]1337;SetProfile=  api  \x07"), named("api"), "surrounding blanks are trimmed");
        assert_eq!(req("\x1b]1337;SetProfile=my proj\x07"), named("my proj"), "inner blanks stay");
        assert_eq!(req("\x1b]1337;SetProfile=日本語\x07"), named("日本語"));
        assert_eq!(req("\x1b]1337;SetProfile=defaults\x07"), named("defaults"));
        assert_eq!(req("\x1b]1337;SetProfile=autopilot\x07"), named("autopilot"));
        // --- default.
        for d in ["default", "DEFAULT", "Default", " default "] {
            assert_eq!(req(&format!("\x1b]1337;SetProfile={d}\x07")), Some(Dflt), "{d:?}");
        }
        assert_eq!(req("\x1b]1337;SetProfile=DEFAULT\x1b\\"), Some(Dflt));
        // --- auto: empty, blank and the word.
        for a in ["", "   ", "auto", "AUTO", "Auto", "\t"] {
            assert_eq!(req(&format!("\x1b]1337;SetProfile={a}\x07")), Some(Auto), "{a:?}");
        }
        assert_eq!(req("\x1b]1337;SetProfile=\x1b\\"), Some(Auto));

        // --- Control characters are stripped (DEL and C1 reach us; C0 are dropped by the parser).
        assert_eq!(req("\x1b]1337;SetProfile=a\u{7f}b\u{85}c\x07"), named("abc"));
        assert_eq!(req("\x1b]1337;SetProfile=\u{7f}\u{9b}\x07"), Some(Auto), "only controls: empty after cleaning");
        assert_eq!(req("\x1b]1337;SetProfile=de\u{7f}fault\x07"), Some(Dflt), "cleaned before the keyword check");

        // --- 64-byte cap on a character boundary (applied before the trim).
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}\x07", "x".repeat(64))), named(&"x".repeat(64)));
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}\x07", "x".repeat(70))), named(&"x".repeat(64)));
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}\x07", "é".repeat(40))), named(&"é".repeat(32)), "32 x 2 bytes");
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}é\x07", "x".repeat(63))), named(&"x".repeat(63)), "é would end at byte 65");
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}€\x07", "x".repeat(62))), named(&"x".repeat(62)), "€ would end at byte 65");
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}€\x07", "x".repeat(61))), named(&format!("{}€", "x".repeat(61))), "exactly 64 bytes fits");
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}😀\x07", "x".repeat(60))), named(&format!("{}😀", "x".repeat(60))), "4-byte char ending at 64");
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}😀\x07", "x".repeat(61))), named(&"x".repeat(61)));
        assert_eq!(req(&format!("\x1b]1337;SetProfile={}api\x07", " ".repeat(70))), Some(Auto), "cap first, then trim: 64 blanks leave nothing");

        // --- Unrelated OSC 1337 keys never touch a pending request.
        let mut t = Term::new(20, 4, 100);
        for s in ["\x1b]1337;File=name=foo;size=3:AAAA\x07", "\x1b]1337;CurrentDir=/tmp\x07", "\x1b]1337\x07", "\x1b]1337;\x07",
                  "\x1b]1337;SetProfileX=foo\x07", "\x1b]1337;setprofile=foo\x07", "\x1b]1337;SetProfile\x07", "\x1b]1337;SetBadgeFormat=Zm9v\x07"] {
            feed(&mut t, s);
            assert_eq!(t.profile_request, None, "{s:?}");
        }
        t.profile_request = named("keep");
        for s in ["\x1b]1337;File=name=foo\x07", "\x1b]1337;CurrentDir=/tmp\x1b\\", "\x1b]1337\x07", "\x1b]1337;SetProfile\x07", "\x1b]1337;setprofile=x\x07"] {
            feed(&mut t, s);
            assert_eq!(t.profile_request, named("keep"), "{s:?}");
        }
        assert_eq!(req("\x1b]1337;SetProfile=api\x07\x1b]1337;File=x\x07"), named("api"), "a later unrelated OSC leaves it");

        // --- Multi-param: the FIRST SetProfile= in one OSC wins.
        assert_eq!(req("\x1b]1337;Foo=1;SetProfile=api;SetProfile=other\x07"), named("api"));
        assert_eq!(req("\x1b]1337;SetProfile=;SetProfile=api\x07"), Some(Auto), "an empty first one still wins");
        assert_eq!(req("\x1b]1337;SetProfile=default;SetProfile=api\x07"), Some(Dflt));
        assert_eq!(req("\x1b]1337;A=1;B=2;SetProfile=late\x07"), named("late"));

        // --- Across several OSC 1337 in one feed the LAST one wins.
        assert_eq!(req("\x1b]1337;SetProfile=a\x07\x1b]1337;SetProfile=default\x07\x1b]1337;SetProfile=b\x07"), named("b"));
        assert_eq!(req("\x1b]1337;SetProfile=a\x07\x1b]1337;SetProfile=\x07"), Some(Auto));
        assert_eq!(req("\x1b]1337;SetProfile=a\x07\x1b]1337;SetProfile=DEFAULT\x1b\\"), Some(Dflt));
        // The request slot is replaced, and `take()` empties it.
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "\x1b]1337;SetProfile=one\x07");
        assert_eq!(t.profile_request.take(), named("one"));
        assert_eq!(t.profile_request, None);
        feed(&mut t, "\x1b]1337;SetProfile=two\x07");
        feed(&mut t, "\x1b]1337;SetProfile=three\x07");
        assert_eq!(t.profile_request, named("three"));
        // A request does not itself change colors (the view applies it after the batch).
        let (bg, gen_) = (t.theme.background, t.colors_gen);
        assert_eq!(ask(&mut t, "\x1b]1337;SetProfile=x\x07\x1b]11;?\x07"), osc("11", bg));
        assert_eq!(t.colors_gen, gen_);
        // Text around the OSC is unaffected.
        let mut t = Term::new(20, 4, 100);
        feed(&mut t, "ab\x1b]1337;SetProfile=p\x07cd");
        assert_eq!(t.grid[0].cells.iter().take(4).map(|c| c.ch).collect::<String>(), "abcd");
        assert_eq!(t.profile_request, named("p"));
    }

    // ------------------------------------------------------------------ property / fuzz

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
        fn rgb(&mut self) -> u32 { (self.next() & 0xffffff) as u32 }
    }

    #[test]
    fn palette_layering_fuzz_osc4_osc104_apply_theme() {
        let std = crate::gpu::build_palette();
        for seed in 1..=6u64 {
            let mut r = Rng(seed * 0x1234_5678_9ABC);
            let mut t = Term::new(20, 4, 100);
            let mut theme = t.theme.clone();
            // Model: program-set entries, whether the table is allocated, and the current profile ANSI.
            let mut set: std::collections::BTreeMap<usize, u32> = Default::default();
            let mut allocated = false;
            for step in 0..400 {
                let idx = if r.below(3) == 0 { r.below(256) } else { r.below(20) };
                match r.below(7) {
                    0 | 1 => { // OSC 4 set
                        let c = r.rgb();
                        feed(&mut t, &format!("\x1b]4;{idx};#{c:06x}\x07"));
                        set.insert(idx, c);
                        allocated = true;
                    }
                    2 => { // OSC 104;idx
                        feed(&mut t, &format!("\x1b]104;{idx}\x07"));
                        set.remove(&idx);
                    }
                    3 if r.below(4) == 0 => { // bare OSC 104
                        feed(&mut t, "\x1b]104\x07");
                        set.clear();
                        allocated = false;
                    }
                    4 | 5 => { // new profile palette
                        for i in 0..16 { theme.ansi[i] = r.rgb(); }
                        t.apply_theme(theme.clone());
                    }
                    _ => { // OSC 4 query agrees with the model
                        let want = set.get(&idx).copied().unwrap_or(if idx < 16 { theme.ansi[idx] } else { std[idx] });
                        assert_eq!(ask(&mut t, &format!("\x1b]4;{idx};?\x07")), osc(&format!("4;{idx}"), want), "seed {seed} step {step}");
                    }
                }
                // --- Invariants after every step.
                assert_eq!(t.theme.ansi, theme.ansi, "seed {seed} step {step}");
                assert_eq!(t.base_palette[..16], theme.ansi, "seed {seed} step {step}");
                assert_eq!(t.base_palette[16..], std[16..], "seed {seed} step {step}");
                for i in 0..256 {
                    let bit = (t.pal_set[i >> 6] >> (i & 63)) & 1 == 1;
                    assert_eq!(bit, set.contains_key(&i), "pal_set bit {i}, seed {seed} step {step}");
                }
                assert_eq!(t.pal_override.is_some(), allocated, "table allocation, seed {seed} step {step}");
                if let Some(pal) = &t.pal_override {
                    for i in 0..256 {
                        let want = set.get(&i).copied().unwrap_or(if i < 16 { theme.ansi[i] } else { std[i] });
                        assert_eq!(pal[i], want, "entry {i}, seed {seed} step {step}");
                    }
                }
            }
        }
    }
}
