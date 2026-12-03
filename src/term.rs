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

#[derive(Clone, Copy, Default)]
struct Saved {
    row: usize,
    col: usize,
    attrs: u16,
    fg: Color,
    bg: Color,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum MouseMode {
    #[default]
    Off,
    Press,  // 1000
    Drag,   // 1002
    Motion, // 1003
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
}

impl Term {
    pub fn new(cols: usize, rows: usize, scrollback_max: usize) -> Term {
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
            reply: Vec::new(), at_prompt: false, prompt_start: 0, prompts: Vec::new(), integrated: false,
            pool: Vec::new(), pool_map: HashMap::new(),
            last_printed: None,
        };
        t.reset_tabs();
        t
    }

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
        for _ in 0..n {
            let mut c = self.cur_col + 1;
            while c < self.cols - 1 && !self.tabs[c] { c += 1; }
            self.cur_col = c.min(self.cols - 1);
        }
        self.wrap_pending = false;
    }

    /// Move to the previous tab stop `n` times; with none left, stop at column 0.
    fn tab_back(&mut self, n: usize) {
        for _ in 0..n {
            let mut c = self.cur_col.saturating_sub(1);
            while c > 0 && !self.tabs[c] { c -= 1; }
            self.cur_col = c;
        }
        self.wrap_pending = false;
    }

    fn reset_tabs(&mut self) {
        for (i, t) in self.tabs.iter_mut().enumerate() { *t = i % 8 == 0; }
    }

    pub fn cluster(&self, ext: u16) -> &[char] {
        if ext == 0 { &[] } else { &self.pool[ext as usize - 1] }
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
            // Alt screen apps redraw themselves on SIGWINCH; just crop/pad.
            for g in [&mut self.grid, &mut self.alt_grid] {
                g.truncate(rows);
                for r in g.iter_mut() { r.cells.resize(cols, Cell::BLANK); r.dirty = true; }
                while !g.is_empty() && g.len() < rows { g.push(Row::new(cols, Color::DEFAULT)); }
            }
            while self.grid.len() < rows { self.grid.push(Row::new(cols, Color::DEFAULT)); }
        }
        self.cols = cols;
        self.rows = rows;
        self.top = 0;
        self.bot = rows - 1;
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

    fn scroll_up(&mut self, n: usize) {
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
        let n = n.min(self.bot - self.top + 1);
        for _ in 0..n {
            let blank = self.blank_row();
            self.grid.remove(self.bot);
            self.grid.insert(self.top, blank);
        }
        for r in &mut self.grid[self.top..=self.bot] { r.dirty = true; }
    }

    fn linefeed(&mut self) {
        if self.cur_row == self.bot { self.scroll_up(1); } else if self.cur_row + 1 < self.rows { self.cur_row += 1; }
    }

    fn reverse_index(&mut self) {
        if self.cur_row == self.top { self.scroll_down(1); } else if self.cur_row > 0 { self.cur_row -= 1; }
    }

    fn erase_cells(&mut self, row: usize, from: usize, to: usize) {
        let bg = self.bg;
        let r = &mut self.grid[row];
        for c in &mut r.cells[from..to.min(self.cols)] { *c = Cell { bg, ..Cell::BLANK }; }
        if to >= self.cols { r.wrapped = false; }
        r.dirty = true;
    }

    fn put(&mut self, ch: char, width: usize) {
        if self.wrap_pending {
            if self.autowrap {
                self.grid[self.cur_row].dirty = true;
                self.grid[self.cur_row].wrapped = true;
                self.cur_col = 0;
                self.linefeed();
            }
            self.wrap_pending = false;
        }
        if self.cur_col + width > self.cols {
            // Wide char doesn't fit on the last column: wrap first.
            if !self.autowrap { return; }
            self.erase_cells(self.cur_row, self.cur_col, self.cols);
            let (r, c) = (self.cur_row, self.cur_col);
            for cell in &mut self.grid[r].cells[c..] { cell.attrs |= WRAP_PAD; }
            self.grid[r].wrapped = true;
            self.cur_col = 0;
            self.linefeed();
        }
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
        if col + width >= self.cols { self.cur_col = self.cols - 1; self.wrap_pending = true; }
        else { self.cur_col = col + width; }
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

    /// SARA AM (Thai U+0E33, Lao U+0EB3) is nikhahit + sara aa. As one glyph its ring hangs left of
    /// the cell and is clipped, so after a consonant draw it as the compatibility decomposition:
    /// the ring joins the consonant's cell (below any tone mark) and sara aa takes the next cell.
    fn split_sara_am(&mut self, c: char) -> bool {
        if self.cur_col == 0 || self.wrap_pending { return false; }
        let (cons, tones, ring, aa) = match c {
            '\u{0E33}' => ('\u{0E01}'..='\u{0E2E}', '\u{0E48}'..='\u{0E4B}', '\u{0E4D}', '\u{0E32}'),
            '\u{0EB3}' => ('\u{0E81}'..='\u{0EAE}', '\u{0EC8}'..='\u{0ECB}', '\u{0ECD}', '\u{0EB2}'),
            _ => return false,
        };
        let (row, col) = (self.cur_row, self.cur_col - 1);
        let cell = self.grid[row].cells[col];
        if !cons.contains(&cell.ch) || cell.attrs & (WIDE | WIDE_CONT) != 0 { return false; }
        let mut cluster: Vec<char> = self.cluster(cell.ext).to_vec();
        if cluster.len() >= 7 || cluster.contains(&ring) { return false; }
        let at = cluster.iter().position(|c| tones.contains(c)).unwrap_or(cluster.len());
        cluster.insert(at, ring);
        let ext = self.intern(cluster);
        self.grid[row].cells[col].ext = ext;
        self.grid[row].dirty = true;
        self.put(aa, 1);
        self.last_printed = Some(aa);
        true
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
        if (pair || emoji) && !wide && !self.wrap_pending && col + 1 == self.cur_col && col + 1 < self.cols {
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
            if col + 2 >= self.cols { self.cur_col = self.cols - 1; self.wrap_pending = true; }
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
                4 => match g.get(1) {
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
            if !private { continue; }
            match p {
                1 => self.app_cursor = on,
                6 => { self.origin = on; self.goto(0, 0); }
                7 => self.autowrap = on,
                25 => self.cursor_visible = on,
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
        Saved { row: self.cur_row, col: self.cur_col, attrs: self.attrs, fg: self.fg, bg: self.bg }
    }
    fn restore_cursor(&mut self, s: Saved) {
        self.cur_row = s.row.min(self.rows - 1);
        self.cur_col = s.col.min(self.cols - 1);
        self.attrs = s.attrs; self.fg = s.fg; self.bg = s.bg;
        self.wrap_pending = false;
    }

    fn switch_alt(&mut self, on: bool, save: bool) {
        if on == self.on_alt { return; }
        self.at_prompt = false;
        if on {
            if save { self.alt_saved = self.save_cursor(); }
            let blank: Vec<Row> = (0..self.rows).map(|_| Row::new(self.cols, Color::DEFAULT)).collect();
            self.alt_grid = std::mem::replace(&mut self.grid, blank);
        } else {
            self.grid = std::mem::take(&mut self.alt_grid); // frees alt memory when unused
            if save { let s = self.alt_saved; self.restore_cursor(s); }
        }
        self.on_alt = on;
        self.top = 0; self.bot = self.rows - 1;
        for r in &mut self.grid { r.dirty = true; }
    }

    fn goto(&mut self, row: usize, col: usize) {
        let (r0, r1) = if self.origin { (self.top, self.bot) } else { (0, self.rows - 1) };
        self.cur_row = (r0 + row).min(r1);
        self.cur_col = col.min(self.cols - 1);
        self.wrap_pending = false;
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

impl Perform for Term {
    fn print(&mut self, c: char) {
        if self.split_sara_am(c) || self.join_cluster(c) { return; }
        match c.width() {
            Some(0) | None => self.attach_combining(c),
            Some(w) => { self.put(c, w); self.last_printed = Some(c); }
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            0x08 => { self.cur_col = self.cur_col.saturating_sub(1); self.wrap_pending = false; }
            0x07 => self.bell = true,
            0x09 => self.tab_forward(1),
            0x0A..=0x0C => { self.linefeed(); self.wrap_pending = false; }
            0x0D => { self.cur_col = 0; self.wrap_pending = false; }
            _ => {}
        }
    }

    fn csi_dispatch(&mut self, params: &Params, inter: &[u8], _ignore: bool, action: char) {
        let private = inter.first() == Some(&b'?');
        if inter == b" " && action == 'q' {
            // DECSCUSR: 0 default, 1/2 block, 3/4 underline, 5/6 bar; odd = blinking.
            use crate::config::CursorShape::*;
            let ps = params.iter().next().and_then(|p| p.first()).copied().unwrap_or(0);
            self.cursor_override = match ps {
                0 => None,
                1..=6 => Some((match ps { 1 | 2 => Block, 3 | 4 => Underline, _ => Bar }, ps % 2 == 1)),
                _ => self.cursor_override,
            };
            return;
        }
        if inter == b"?$" && action == 'p' {
            // DECRQM: report whether a private mode is set (1), reset (2) or unknown (0).
            let ps = params.iter().next().and_then(|p| p.first()).copied().unwrap_or(0);
            let on = match ps {
                1 => Some(self.app_cursor), 6 => Some(self.origin), 7 => Some(self.autowrap),
                25 => Some(self.cursor_visible),
                47 | 1047 | 1049 => Some(self.on_alt),
                1000 => Some(self.mouse == MouseMode::Press), 1002 => Some(self.mouse == MouseMode::Drag),
                1003 => Some(self.mouse == MouseMode::Motion), 1004 => Some(self.focus_events),
                1006 => Some(self.mouse_sgr), 2004 => Some(self.bracketed_paste),
                2026 => Some(self.sync_since.is_some()),
                _ => None,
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
            'C' | 'a' => { self.cur_col = (self.cur_col + n1).min(self.cols - 1); self.wrap_pending = false; }
            'D' => { self.cur_col = self.cur_col.saturating_sub(n1); self.wrap_pending = false; }
            'E' => { self.cur_row = (self.cur_row + n1).min(self.rows - 1); self.cur_col = 0; self.wrap_pending = false; }
            'F' => { self.cur_row = self.cur_row.saturating_sub(n1); self.cur_col = 0; self.wrap_pending = false; }
            'G' | '`' => { self.cur_col = (n1 - 1).min(self.cols - 1); self.wrap_pending = false; }
            'H' | 'f' => self.goto(n1 - 1, arg(params, 1, 1) - 1),
            'I' => self.tab_forward(n1),
            'Z' => self.tab_back(n1),
            // TBC: 0 clears the stop at the cursor, 3 clears all of them.
            'g' => match arg(params, 0, 0) {
                0 => if self.cur_col < self.tabs.len() { self.tabs[self.cur_col] = false; },
                3 => self.tabs.iter_mut().for_each(|t| *t = false),
                _ => {}
            },
            'd' => { let c = self.cur_col; self.goto(n1 - 1, c); }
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
                match params.iter().next().and_then(|p| p.first()).copied().unwrap_or(0) {
                    0 => self.erase_cells(r, c, self.cols),
                    1 => self.erase_cells(r, 0, c + 1),
                    _ => self.erase_cells(r, 0, self.cols),
                }
            }
            'L' | 'M' if self.cur_row >= self.top && self.cur_row <= self.bot => {
                let (saved_top, n) = (self.top, n1.min(self.bot - self.cur_row + 1));
                self.top = self.cur_row;
                if action == 'L' { self.scroll_down(n) } else { self.scroll_up(n) }
                self.top = saved_top;
                self.cur_col = 0; self.wrap_pending = false;
            }
            '@' => {
                let (r, c, n) = (self.cur_row, self.cur_col, n1.min(self.cols - self.cur_col));
                let row = &mut self.grid[r];
                row.cells.truncate(self.cols - n);
                for _ in 0..n { row.cells.insert(c, Cell { bg: self.bg, ..Cell::BLANK }); }
                row.dirty = true;
            }
            'P' => {
                let (r, c, n) = (self.cur_row, self.cur_col, n1.min(self.cols - self.cur_col));
                let row = &mut self.grid[r];
                row.cells.drain(c..c + n);
                row.cells.resize(self.cols, Cell { bg: self.bg, ..Cell::BLANK });
                row.dirty = true;
            }
            'X' => { let (r, c) = (self.cur_row, self.cur_col); self.erase_cells(r, c, c + n1); }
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
            // Private forms (CSI ? u kitty-keyboard query, CSI ? s XTSAVE) are not save/restore cursor.
            's' if !private => self.saved = self.save_cursor(),
            'u' if !private => self.restore_cursor(self.saved),
            'n' => match arg(params, 0, 0) {
                5 => self.reply.extend_from_slice(b"\x1b[0n"),
                6 => {
                    let r = if self.origin { self.cur_row - self.top } else { self.cur_row };
                    self.reply.extend_from_slice(format!("\x1b[{};{}R", r + 1, self.cur_col + 1).as_bytes());
                }
                _ => {}
            },
            'c' if !private => self.reply.extend_from_slice(b"\x1b[?62;c"),
            'b' => if let Some(ch) = self.last_printed { for _ in 0..n1.min(4096) { self.print(ch); } },
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, inter: &[u8], _ignore: bool, byte: u8) {
        if !inter.is_empty() { return; }
        match byte {
            b'7' => self.saved = self.save_cursor(),
            b'8' => self.restore_cursor(self.saved),
            b'D' => self.linefeed(),
            b'E' => { self.cur_col = 0; self.linefeed(); }
            b'M' => self.reverse_index(),
            b'H' => { if self.cur_col < self.tabs.len() { self.tabs[self.cur_col] = true; } }
            b'c' => {
                let (c, r, sb) = (self.cols, self.rows, self.scrollback_max);
                let reply = std::mem::take(&mut self.reply);
                *self = Term::new(c, r, sb);
                self.reply = reply;
            }
            _ => {}
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell: bool) {
        match params.first().map(|p| &p[..]) {
            // Dynamic colors: 10 foreground, 11 background, 12 cursor. "?" answers with the current
            // color, anything else sets it. Several values may follow (10;?;?), one per color.
            Some(b"10" | b"11" | b"12") => {
                let base = if params[0] == b"10" { 10 } else if params[0] == b"11" { 11 } else { 12 };
                let cfg = crate::config::get();
                for (i, p) in params[1..].iter().enumerate() {
                    let which = base + i;
                    if which > 12 { break; }
                    if *p == b"?" {
                        let rgb = match which {
                            10 => self.dyn_fg.unwrap_or(cfg.foreground),
                            11 => self.dyn_bg.unwrap_or(cfg.background),
                            _ => self.dyn_cursor.or(cfg.cursor_color).unwrap_or(self.dyn_fg.unwrap_or(cfg.foreground)),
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
                        let rgb = self.pal_override.as_ref().map_or_else(|| crate::gpu::build_palette()[idx], |p| p[idx]);
                        self.reply_osc(&format!("4;{idx};{}", xterm_rgb(rgb)), bell);
                    } else if let Some(c) = parse_color(q) {
                        self.pal_override.get_or_insert_with(|| Box::new(crate::gpu::build_palette()))[idx] = c;
                        self.colors_changed();
                    }
                }
                return;
            }
            // Reset palette entries: 104 alone resets all, 104 ; n ; m resets those.
            Some(b"104") => {
                if params.len() <= 1 { self.pal_override = None; }
                else if let Some(p) = self.pal_override.as_mut() {
                    let base = crate::gpu::build_palette();
                    for i in &params[1..] {
                        if let Some(n) = std::str::from_utf8(i).ok().and_then(|v| v.parse::<usize>().ok()).filter(|&n| n < 256) { p[n] = base[n]; }
                    }
                }
                self.colors_changed();
                return;
            }
            Some(b"7") => {
                if let Some(path) = params.get(1).and_then(|u| parse_osc7(u)) { self.cwd = Some(path); }
                return;
            }
            _ => {}
        }
        if params.first() == Some(&&b"133"[..]) {
            // Semantic prompt marks: A = prompt start, B = input start, C = command output
            // start, D = command finished.
            self.integrated = true;
            match params.get(1).and_then(|p| p.first()) {
                Some(b'A') => {
                    self.at_prompt = !self.on_alt;
                    self.prompt_start = self.scrolled_total + self.cur_row as u64;
                    if !self.on_alt { self.record_prompt(self.prompt_start); }
                }
                Some(b'C' | b'D') => self.at_prompt = false,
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
    fn sara_am_splits_into_ring_and_sara_aa() {
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "น\u{0E49}\u{0E33}x");
        let c = &t.grid[0].cells;
        assert_eq!(t.cluster(c[0].ext), &['\u{0E4D}', '\u{0E49}']); // ring below the tone mark
        assert_eq!(c[1].ch, '\u{0E32}');
        assert_eq!(c[2].ch, 'x');
        // Not after a consonant: stays a single SARA AM cell.
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "a\u{0E33}");
        assert_eq!(t.grid[0].cells[1].ch, '\u{0E33}');
    }

    fn cells0(t: &Term, n: usize) -> Vec<String> {
        (0..n).map(|c| { let x = t.grid[0].cells[c];
            let mut s = String::from(x.ch); s.extend(t.cluster(x.ext));
            format!("{s}{}{}", if x.attrs & WIDE != 0 { "[W]" } else { "" }, if x.attrs & WIDE_CONT != 0 { "[c]" } else { "" }) }).collect()
    }

    #[test]
    fn lao_sara_am_splits_too() {
        let mut t = Term::new(10, 2, 0);
        feed(&mut t, "ກ\u{0EB3}x");
        assert_eq!(cells0(&t, 3), ["ກ\u{0ECD}", "\u{0EB2}", "x"]);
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
}

